//! Spanner Omni serves only gRPC. Use generated gRPC bindings for the
//! database admin and operations calls on every target.

use google_cloud_auth::credentials::{CacheableResource, Credentials};
use ring::rand::{SecureRandom, SystemRandom};
use spanner_admin::google::longrunning::{
    CancelOperationRequest, GetOperationRequest, operation, operations_client::OperationsClient,
};
use spanner_admin::google::spanner::admin::database::v1::{
    DatabaseDialect, GetDatabaseDdlRequest, ListDatabasesRequest, UpdateDatabaseDdlRequest,
    database_admin_client::DatabaseAdminClient,
};
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Request, Status};

use super::{
    CANCELLED, DbError, Duration, INTERNAL, QueryResult, Run, Statement, failure, plain_error,
    position, shift_position,
};

pub(super) struct Admin {
    channel: Channel,
    credentials: Credentials,
}

fn refused(status: Status) -> DbError {
    if status.message().is_empty() {
        failure(status)
    } else {
        plain_error(status.message().to_owned())
    }
}

impl Admin {
    pub fn new(endpoint: String, credentials: Credentials) -> Result<Self, DbError> {
        let mut endpoint = Endpoint::from_shared(endpoint)
            .map_err(failure)?
            .connect_timeout(Duration::from_secs(30))
            .timeout(INTERNAL);
        if endpoint.uri().scheme_str() == Some("https") {
            endpoint = endpoint
                .tls_config(ClientTlsConfig::new().with_native_roots())
                .map_err(failure)?;
        }
        Ok(Self {
            channel: endpoint.connect_lazy(),
            credentials,
        })
    }

    async fn request<T>(
        &self,
        field: &str,
        resource: &str,
        body: T,
    ) -> Result<Request<T>, DbError> {
        let CacheableResource::New { data, .. } = self
            .credentials
            .headers(Default::default())
            .await
            .map_err(failure)?
        else {
            return Err(plain_error(
                "Spanner credentials returned no headers.".into(),
            ));
        };
        let mut request = Request::new(body);
        *request.metadata_mut() = tonic::metadata::MetadataMap::from_headers(data);
        let resource =
            percent_encoding::utf8_percent_encode(resource, percent_encoding::NON_ALPHANUMERIC);
        request.metadata_mut().insert(
            "x-goog-request-params",
            format!("{field}={resource}").parse().map_err(failure)?,
        );
        Ok(request)
    }

    pub async fn databases(&self, parent: &str) -> Result<Vec<String>, DbError> {
        let mut client = DatabaseAdminClient::new(self.channel.clone());
        let mut names = Vec::new();
        let mut page_token = String::new();
        loop {
            let request = self
                .request(
                    "parent",
                    parent,
                    ListDatabasesRequest {
                        parent: parent.into(),
                        page_token,
                        ..Default::default()
                    },
                )
                .await?;
            let page = client
                .list_databases(request)
                .await
                .map_err(refused)?
                .into_inner();
            for db in page.databases {
                if db.database_dialect() != DatabaseDialect::Postgresql
                    && let Some(name) = db.name.rsplit('/').next()
                {
                    names.push(name.to_string());
                }
            }
            page_token = page.next_page_token;
            if page_token.is_empty() {
                return Ok(names);
            }
        }
    }

    pub async fn ddl(&self, database: &str) -> Result<Vec<String>, DbError> {
        let request = self
            .request(
                "database",
                database,
                GetDatabaseDdlRequest {
                    database: database.into(),
                },
            )
            .await?;
        let response = DatabaseAdminClient::new(self.channel.clone())
            .get_database_ddl(request)
            .await
            .map_err(refused)?;
        Ok(response.into_inner().statements)
    }

    pub async fn schema_change(
        &self,
        database: &str,
        origin: &str,
        statements: &[Statement<'_>],
        run: &Run,
    ) -> Result<QueryResult, DbError> {
        let failed = |mut error: DbError| {
            if let [Statement { sql, .. }] = statements {
                error.position = position(&error.message, sql);
                error = shift_position(error, origin, sql);
            }
            error
        };
        // Know the operation name even when Cancel races the submit response.
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| plain_error("Could not generate a Spanner operation ID.".into()))?;
        let operation_id = format!("dbdelve_{}", uuid::Uuid::from_bytes(bytes).simple());
        let mut name = format!("{database}/operations/{operation_id}");
        let request = self
            .request(
                "database",
                database,
                UpdateDatabaseDdlRequest {
                    database: database.into(),
                    operation_id,
                    statements: statements.iter().map(|s| s.sql.to_string()).collect(),
                    ..Default::default()
                },
            )
            .await?;
        let mut operations = OperationsClient::new(self.channel.clone());
        if run.cancel.is_cancelled() {
            return Err(plain_error(CANCELLED.into()));
        }
        let work = async {
            let mut operation = DatabaseAdminClient::new(self.channel.clone())
                .update_database_ddl(request)
                .await
                .map_err(|e| failed(refused(e)))?
                .into_inner();
            while !operation.done {
                name = operation.name;
                tokio::time::sleep(if cfg!(test) {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(500)
                })
                .await;
                let request = self
                    .request("name", &name, GetOperationRequest { name: name.clone() })
                    .await?;
                operation = operations
                    .get_operation(request)
                    .await
                    .map_err(|status| {
                        plain_error(format!(
                            "{} Schema change {name} may still be running.",
                            refused(status)
                        ))
                    })?
                    .into_inner();
            }
            match operation.result {
                Some(operation::Result::Error(error)) => Err(failed(plain_error(error.message))),
                _ => Ok(QueryResult::default()),
            }
        };
        tokio::select! {
            result = work => result,
            _ = run.cancel.cancelled() => {
                let request = self.request("name", &name, CancelOperationRequest { name: name.clone() }).await?;
                let _ = operations.cancel_operation(request).await;
                Err(plain_error(format!("{CANCELLED} Asked Spanner to stop the schema change.")))
            }
        }
    }
}
