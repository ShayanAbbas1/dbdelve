use super::*;
#[cfg(not(feature = "native-turso"))]
pub type Turso = FileSession;
#[derive(Clone)]
pub struct FileSession(Session);
impl FileSession {
    pub(in crate::db) fn ssh(
        engine: Engine,
        host: &str,
        path: &str,
        timeout: u32,
        read_only: bool,
    ) -> Result<Self, DbError> {
        let session = Session::ssh(engine, host, path, timeout, read_only)?;
        if engine == Engine::Turso {
            session.simple::<()>("require_typed_verified_edits", ()).map_err(|_| plain_error(
                "Cannot confirm Turso editing support. Check the SSH connection and install the matching dbdelve-file-worker.".into()
            ))?;
        }
        Ok(Self(session))
    }
    pub(in crate::db) fn apply_verified(
        &self,
        steps: &[VerifiedStep],
        proceed: &dyn Fn() -> bool,
    ) -> ApplyOutcome {
        let fetch = Fetch {
            held: Some(proceed),
            ..Fetch::default()
        };
        self.0
            .call("apply_verified", (steps,), None, Some(fetch))
            .unwrap_or_else(|error| {
                if error.lost_reply() {
                    ApplyOutcome::Unknown(error)
                } else {
                    ApplyOutcome::Failed {
                        stage: ApplyStage::Begin,
                        error,
                    }
                }
            })
    }
    #[cfg(test)]
    pub(in crate::db) fn disconnect_for_test(&self) {
        self.0.disconnect_for_test();
    }
    pub(in crate::db) fn is_lost(&self) -> bool {
        self.0.retired() || self.0.is_lost()
    }
    #[cfg(not(feature = "native-turso"))]
    pub fn open(path: &str, timeout: u32) -> Result<Self, DbError> {
        let session = Session::turso(path, timeout, false)?;
        // An older signed worker may still be active if an upgrade was skipped.
        session.simple::<()>("require_typed_verified_edits", ())?;
        Ok(Self(session))
    }
    #[cfg(not(feature = "native-turso"))]
    pub fn open_query_only(path: &str, timeout: u32) -> Result<Self, DbError> {
        Session::turso(path, timeout, true).map(Self)
    }
    pub fn alongside(&self) -> Result<Self, DbError> {
        self.0.branch("alongside", ()).map(Self)
    }
    pub fn with_startup(self, statements: Vec<String>) -> Result<Self, DbError> {
        self.0.branch("with_startup", (statements,)).map(Self)
    }
    pub fn cancel(&self) -> Result<(), DbError> {
        self.0.cancel(None)
    }
    pub fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        let mut fetch = fetch;
        fetch.skip_edit_target |= fetch.feed.is_some_and(|f| f.0.bound.is_some());
        self.0.query("query", (sql,), None, fetch)
    }
    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.0.call("catalog", (), None, None)
    }
    pub fn routines(&self) -> Result<Catalog, DbError> {
        self.0.call("routines", (), None, None)
    }
    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        self.0.call("references", (schema, relation), None, None)
    }
    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.0.call("structure", (schema, relation), None, None)
    }
    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        self.0.call("ddl", (schema, relation), None, None)
    }
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        self.0.call("schema_graph", (schemas,), None, None)
    }
}
#[cfg(not(feature = "native-redis"))]
#[derive(Clone)]
pub struct Redis(Session);
#[cfg(not(feature = "native-redis"))]
impl Redis {
    pub(in crate::db) fn is_lost(&self) -> bool {
        self.0.is_lost()
    }
    pub fn open(config: &ServerConfig) -> Result<Self, DbError> {
        redis::validate(config)?;
        Session::server("redis", config, redis::DEFAULT_PORT).map(Self)
    }
    pub fn alongside(&self) -> Result<Self, DbError> {
        self.0.branch("alongside", ()).map(Self)
    }
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        self.0.branch("on_database", (database,)).map(Self)
    }
    pub fn ping(&self) -> Result<(), DbError> {
        self.0.ping()
    }
    pub fn cancel(&self) -> Result<(), DbError> {
        self.0.cancel(None)
    }
    pub fn query(&self, text: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.0.query("query", (text,), None, fetch)
    }
    pub fn query_bound(&self, text: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.0.query("query_bound", (text,), None, fetch)
    }
    pub fn generated(&self, text: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.0.query("generated", (text,), None, fetch)
    }
    pub fn generated_bound(&self, text: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.0.query("generated_bound", (text,), None, fetch)
    }
    pub fn databases(&self) -> Result<crate::db::Databases, DbError> {
        self.0.call("databases", (), None, None)
    }
    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.0.call("catalog", (), None, None)
    }
    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.0.call("structure", (schema, relation), None, None)
    }
    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        self.0.call("ddl", (schema, relation), None, None)
    }
}
#[cfg(not(feature = "native-mongodb"))]
#[derive(Clone)]
pub struct MongoDb(Session);
#[cfg(not(feature = "native-mongodb"))]
impl MongoDb {
    pub(in crate::db) fn is_lost(&self) -> bool {
        self.0.is_lost()
    }
    pub fn open(config: &MongoConfig) -> Result<Self, DbError> {
        Session::open("mongodb", (config, Secrets::from_server(&config.server))).map(Self)
    }
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        self.0.branch("on_database", (database,)).map(Self)
    }
    pub fn query(
        &self,
        text: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.0.query("query", (text,), Some(cancel), fetch)
    }
    pub fn apply_verified(&self, steps: &[VerifiedStep], cancel: &CancelToken) -> ApplyOutcome {
        self.0
            .call("apply_verified", (steps,), Some(cancel), None)
            .unwrap_or_else(ApplyOutcome::Unknown)
    }
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        self.0.cancel(Some(cancel))
    }
    pub fn databases(&self) -> Result<crate::db::Databases, DbError> {
        self.0.call("databases", (), None, None)
    }
    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.0.call("catalog", (), None, None)
    }
    pub fn catalog_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.0.call("catalog_cancellable", (), Some(cancel), None)
    }
    pub fn routines(&self) -> Result<Catalog, DbError> {
        self.0.call("routines", (), None, None)
    }
    pub fn sizes(&self) -> Result<Sizes, DbError> {
        self.0.call("sizes", (), None, None)
    }
    pub fn sizes_cancellable(&self, cancel: &CancelToken) -> Result<Sizes, DbError> {
        self.0.call("sizes_cancellable", (), Some(cancel), None)
    }
    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.0.call("structure", (schema, relation), None, None)
    }
    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.0.call(
            "structure_cancellable",
            (schema, relation),
            Some(cancel),
            None,
        )
    }
    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        self.0.call("ddl", (schema, relation), None, None)
    }
}
#[cfg(not(feature = "native-snowflake"))]
#[derive(Clone)]
pub struct Snowflake {
    session: Session,
    // The UI records schema switches synchronously. Keep the current choice
    // here so no switch ever waits on a pipe or a busy driver.
    schema: Arc<Mutex<Option<String>>>,
}
#[cfg(not(feature = "native-snowflake"))]
impl Snowflake {
    pub(in crate::db) fn is_lost(&self) -> bool {
        self.session.is_lost()
    }
    pub fn open(config: &SnowflakeConfig) -> Result<Self, DbError> {
        Ok(Self {
            session: Session::open("snowflake", config)?,
            schema: Arc::new(Mutex::new(config.schema.clone())),
        })
    }
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        Ok(Self {
            session: self.session.branch("on_database", (database,))?,
            schema: Arc::default(),
        })
    }
    pub fn set_schema(&self, schema: Option<&str>) {
        *self.schema.lock().unwrap_or_else(PoisonError::into_inner) = schema.map(str::to_owned);
    }
    pub fn databases(&self) -> Result<Databases, DbError> {
        self.session.call("databases", (), None, None)
    }
    pub fn databases_cancellable(&self, cancel: &CancelToken) -> Result<Databases, DbError> {
        self.session
            .call("databases_cancellable", (), Some(cancel), None)
    }
    pub fn query_with(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let schema = self
            .schema
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.query_bound(schema.as_deref(), sql, cancel, fetch)
    }
    pub fn query_bound(
        &self,
        schema: Option<&str>,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.session
            .query("query_bound", (schema, sql), Some(cancel), fetch)
    }
    pub fn generated(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.session.query("generated", (sql,), Some(cancel), fetch)
    }
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        self.session.cancel(Some(cancel))
    }
    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.session.call("catalog", (), None, None)
    }
    pub fn catalog_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.session
            .call("catalog_cancellable", (), Some(cancel), None)
    }
    pub fn routines(&self) -> Result<Catalog, DbError> {
        self.session.call("routines", (), None, None)
    }
    pub fn routines_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.session
            .call("routines_cancellable", (), Some(cancel), None)
    }
    pub fn sequences(&self) -> Result<Catalog, DbError> {
        self.session.call("sequences", (), None, None)
    }
    pub fn sequences_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.session
            .call("sequences_cancellable", (), Some(cancel), None)
    }
    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.session
            .call("structure", (schema, relation), None, None)
    }
    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.session.call(
            "structure_cancellable",
            (schema, relation),
            Some(cancel),
            None,
        )
    }
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        self.session.call("schema_graph", (schemas,), None, None)
    }
    pub fn ddl(&self, schema: &str, relation: &str, kind: RelationKind) -> Result<String, DbError> {
        self.session
            .call("ddl", (schema, relation, kind), None, None)
    }
    pub fn ddl_cancellable(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
        cancel: &CancelToken,
    ) -> Result<String, DbError> {
        self.session.call(
            "ddl_cancellable",
            (schema, relation, kind),
            Some(cancel),
            None,
        )
    }
    pub fn sequence_ddl(&self, schema: &str, name: &str) -> Result<String, DbError> {
        self.session
            .call("sequence_ddl", (schema, name), None, None)
    }
}
#[cfg(not(feature = "native-clickhouse"))]
#[derive(Clone)]
pub struct ClickHouse(Session);
#[cfg(not(feature = "native-clickhouse"))]
impl ClickHouse {
    pub(in crate::db) fn is_lost(&self) -> bool {
        self.0.is_lost()
    }
    pub fn open(config: &ServerConfig) -> Result<Self, DbError> {
        Session::server("clickhouse", config, clickhouse::port(config)).map(Self)
    }
    pub fn query(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.0.query("query", (sql,), Some(cancel), fetch)
    }
    pub fn query_bound(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.0.query("query_bound", (sql,), Some(cancel), fetch)
    }
    pub fn generated(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.0.query("generated", (sql,), Some(cancel), fetch)
    }
    pub fn query_alongside(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
        read_only: bool,
    ) -> Result<QueryResult, DbError> {
        self.0
            .query("query_alongside", (sql, read_only), Some(cancel), fetch)
    }
    pub fn apart(&self) -> Result<Self, DbError> {
        self.0.branch("apart", ()).map(Self)
    }
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        self.0.branch("on_database", (database,)).map(Self)
    }
    pub fn catalog(&self, shown: &Shown) -> Result<Catalog, DbError> {
        self.0.call("catalog", (shown,), None, None)
    }
    pub fn catalog_cancellable(
        &self,
        shown: &Shown,
        cancel: &CancelToken,
    ) -> Result<Catalog, DbError> {
        self.0
            .call("catalog_cancellable", (shown,), Some(cancel), None)
    }
    pub fn databases(&self) -> Result<Databases, DbError> {
        self.0.call("databases", (), None, None)
    }
    pub fn databases_cancellable(&self, cancel: &CancelToken) -> Result<Databases, DbError> {
        self.0.call("databases_cancellable", (), Some(cancel), None)
    }
    pub fn catalog_databases(&self) -> Result<Databases, DbError> {
        self.0.call("catalog_databases", (), None, None)
    }
    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.0.call("structure", (schema, relation), None, None)
    }
    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.0.call(
            "structure_cancellable",
            (schema, relation),
            Some(cancel),
            None,
        )
    }
    pub fn ddl(&self, schema: &str, relation: &str, kind: RelationKind) -> Result<String, DbError> {
        self.0.call("ddl", (schema, relation, kind), None, None)
    }
    pub fn ddl_cancellable(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
        cancel: &CancelToken,
    ) -> Result<String, DbError> {
        self.0.call(
            "ddl_cancellable",
            (schema, relation, kind),
            Some(cancel),
            None,
        )
    }
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        self.0.cancel(Some(cancel))
    }
    pub fn set_read_only(&self, read_only: bool) -> Result<(), DbError> {
        self.0.call("set_read_only", (read_only,), None, None)
    }
}

include!("oracle_methods.rs");
include!("databricks_methods.rs");
