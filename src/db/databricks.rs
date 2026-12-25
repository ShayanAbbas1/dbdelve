//! Databricks SQL Statement Execution over HTTPS. Each submission carries its
//! catalog and schema: the API does not provide a persistent SQL session.
mod edit;
mod graph;
use super::{
    CancelToken, Catalog, Column, ColumnDefinition, DbError, Fetch, QueryResult, Row, Structure,
    assemble_catalog, lost_reply, plain_error, stopped_waiting,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct DatabricksConfig {
    pub host: String,
    pub warehouse_id: String,
    pub token: String,
    pub catalog: String,
    pub schema: Option<String>,
    pub statement_timeout: u32,
}

impl std::fmt::Debug for DatabricksConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabricksConfig").finish_non_exhaustive()
    }
}

pub fn normalize_host(input: &str) -> String {
    let host = input.trim().trim_end_matches('/');
    host.strip_prefix("https://")
        .unwrap_or(host)
        .to_ascii_lowercase()
}

fn error(message: &str) -> DbError {
    plain_error(message.to_owned())
}
fn invalid() -> DbError {
    error("Databricks returned an incomplete or invalid SQL response.")
}
fn cancelled() -> DbError {
    error("Cancelled.")
}
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl DatabricksConfig {
    pub fn validate_target(&self) -> Result<(), DbError> {
        let host = normalize_host(&self.host);
        if !host.contains('.')
            || host.len() > 253
            || !host.split('.').all(|part| {
                valid_id(part) && part.len() <= 63 && !part.starts_with('-') && !part.ends_with('-')
            })
        {
            return Err(error(
                "Enter the Databricks workspace hostname without a path or port.",
            ));
        }
        if !valid_id(&self.warehouse_id) || self.catalog.trim().is_empty() {
            return Err(error("Enter a SQL warehouse ID and catalog."));
        }
        Ok(())
    }

    fn endpoint(&self) -> Result<String, DbError> {
        self.validate_target()?;
        let host = normalize_host(&self.host);
        if self.token.is_empty() || !self.token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(error("Enter a Databricks access token."));
        }
        Ok(format!("https://{host}/api/2.0/sql/statements"))
    }
    fn statement(&self, schema: Option<&str>, sql: &str) -> Value {
        let mut body = json!({"statement":sql,"warehouse_id":self.warehouse_id,
            "catalog":self.catalog,"format":"JSON_ARRAY","disposition":"INLINE","wait_timeout":"0s"});
        if let Some(schema) = schema {
            body["schema"] = json!(schema);
        }
        body
    }
}

#[derive(Clone)]
pub struct Connection {
    config: Arc<DatabricksConfig>,
    url: String,
    agent: ureq::Agent,
    schema: Arc<Mutex<Option<String>>>,
}

impl Connection {
    fn client(config: &DatabricksConfig) -> Result<(String, ureq::Agent), DbError> {
        let url = config.endpoint()?;
        #[cfg(test)]
        if let Some(port) = mock::port(config) {
            return Ok((
                format!("http://127.0.0.1:{port}/api/2.0/sql/statements"),
                ureq::Agent::config_builder().proxy(None).build().into(),
            ));
        }
        // Use the same system trust store as the other verified database
        // connections, including locally installed enterprise authorities.
        let certificates = crate::tls::root_certificates(None)
            .map_err(|err| plain_error(format!("Could not configure TLS: {err}")))?
            .iter()
            .map(|der| ureq::tls::Certificate::from_der(der.as_ref()).to_owned())
            .collect::<Vec<_>>();
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::new_with_certs(&certificates))
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(crate::channel::user_agent())
            .build()
            .into();
        Ok((url, agent))
    }

    pub fn open(config: &DatabricksConfig) -> Result<Self, DbError> {
        let (url, agent) = Self::client(config)?;
        let connection = Self {
            url,
            config: Arc::new(config.clone()),
            agent,
            schema: Arc::new(Mutex::new(config.schema.clone())),
        };
        connection.query_with("SELECT 1", &CancelToken::default(), Fetch::default())?;
        Ok(connection)
    }

    pub fn set_schema(&self, schema: Option<&str>) {
        *self.schema.lock().unwrap_or_else(PoisonError::into_inner) = schema.map(str::to_owned);
    }

    // Only construct URLs under the configured origin. Never forward the
    // bearer token to a server-supplied chunk link or a redirect.
    fn request(
        &self,
        path: &str,
        body: Option<&Value>,
        deadline: Option<Instant>,
    ) -> Result<Value, DbError> {
        let timeout = || plain_error(stopped_waiting(self.config.statement_timeout));
        let remaining = deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(60))
            .min(Duration::from_secs(60));
        if remaining.is_zero() {
            return Err(timeout());
        }
        let failure = |detail| {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timeout()
            } else {
                lost_reply(detail)
            }
        };
        let url = format!("{}{path}", self.url);
        let auth = format!("Bearer {}", self.config.token);
        let response = match body {
            Some(body) => self
                .agent
                .post(&url)
                .config()
                .timeout_global(Some(remaining))
                .build()
                .header("Authorization", &auth)
                .send_json(body),
            None => self
                .agent
                .get(&url)
                .config()
                .timeout_global(Some(remaining))
                .build()
                .header("Authorization", &auth)
                .call(),
        };
        let mut response = response.map_err(|_| failure("Databricks SQL did not respond."))?;
        let status = response.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => error(
                    "Databricks denied access. Check the token and SQL warehouse permissions.",
                ),
                404 => error(
                    "Databricks could not find the warehouse or statement. Check the workspace and warehouse ID.",
                ),
                _ if path.is_empty() && (status.is_server_error() || status.as_u16() == 408) => {
                    lost_reply("The warehouse did not confirm statement submission.")
                }
                _ => plain_error(format!("Databricks SQL returned HTTP {status}.")),
            });
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(32 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| failure("Could not read the Databricks SQL reply."))?;
        if bytes.is_empty() && path.ends_with("/cancel") {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|_| {
            if path.is_empty() {
                lost_reply("Unreadable Databricks statement receipt.")
            } else {
                invalid()
            }
        })
    }

    fn stop(&self, id: &str) -> Result<(), DbError> {
        if !valid_id(id) {
            return Err(invalid());
        }
        self.request(
            &format!("/{id}/cancel"),
            Some(&json!({})),
            Some(Instant::now() + Duration::from_secs(2)),
        )
        .map(|_| ())
    }

    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        let handles = cancel
            .0
            .lock()
            .map(|mut state| {
                state.asked = true;
                state.handles.clone()
            })
            .unwrap_or_default();
        handles
            .iter()
            .map(|id| self.stop(id))
            .fold(Ok(()), Result::and)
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
        self.read(schema, sql, cancel, fetch)
    }
    pub fn generated(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        if sql.starts_with("INSERT INTO ") {
            return self.submit(self.config.statement(None, sql), cancel, fetch, true);
        }
        if sql.trim_start().starts_with("SELECT") {
            return self.read(None, sql, cancel, fetch);
        }
        self.writes(sql, cancel)
    }

    fn submit(
        &self,
        body: Value,
        cancel: &CancelToken,
        fetch: Fetch,
        acknowledgement: bool,
    ) -> Result<QueryResult, DbError> {
        let _held = fetch.hold()?;
        if cancel.is_asked() {
            return Err(cancelled());
        }
        let start = Instant::now();
        let seconds = self.config.statement_timeout;
        let deadline = (seconds != 0).then(|| start + Duration::from_secs(seconds.into()));
        let mut reply = self.request("", Some(&body), deadline)?;
        let id = reply["statement_id"]
            .as_str()
            .filter(|s| valid_id(s))
            .ok_or_else(|| lost_reply("No Databricks statement ID was returned."))?
            .to_owned();
        let already_cancelled = {
            let mut state = cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.handles.push(id.clone());
            state.asked
        };
        let result = (|| {
            // Cancel is best effort. A racing write may already have
            // succeeded, so only the warehouse can confirm cancellation.
            let mut cancelling = None;
            loop {
                match reply["status"]["state"].as_str() {
                    Some("SUCCEEDED") => break,
                    Some("PENDING" | "RUNNING") => {}
                    Some("CANCELED") => return Err(cancelled()),
                    Some("FAILED") => {
                        let reason = reply["status"]["error"]["message"]
                            .as_str()
                            .unwrap_or("Statement failed.");
                        return Err(plain_error(
                            reason.replace(&self.config.token, "[redacted]"),
                        ));
                    }
                    Some("CLOSED") => {
                        return Err(lost_reply(
                            "Databricks closed the statement before the result was read.",
                        ));
                    }
                    _ => {
                        // The statement may still be running. A successful
                        // cancel request does not confirm its outcome.
                        let _ = self.stop(&id);
                        return Err(lost_reply(
                            "Databricks did not report a valid statement state.",
                        ));
                    }
                }
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    let _ = self.stop(&id);
                    return Err(plain_error(stopped_waiting(seconds)));
                }
                if cancel.is_asked() {
                    if cancelling.is_none() && already_cancelled {
                        let _ = self.stop(&id);
                    }
                    if cancelling.get_or_insert_with(Instant::now).elapsed()
                        >= Duration::from_secs(30)
                    {
                        return Err(lost_reply("Databricks did not confirm cancellation."));
                    }
                }
                let delay = Duration::from_millis(350);
                std::thread::sleep(deadline.map_or(delay, |d| {
                    delay.min(d.saturating_duration_since(Instant::now()))
                }));
                reply = self
                    .request(&format!("/{id}"), None, deadline)
                    .map_err(|err| {
                        let _ = self.stop(&id);
                        if err.stopped_waiting() {
                            err
                        } else {
                            lost_reply("Could not confirm the Databricks statement outcome.")
                        }
                    })?;
            }
            // An import needs only SUCCEEDED. A grid batch also requires
            // a count of one before it may advance to the next row.
            if acknowledgement {
                return Ok(QueryResult {
                    rows_affected: affected(&reply),
                    elapsed: start.elapsed(),
                    ..QueryResult::default()
                });
            }
            let mut result = decode(reply, fetch, cancel, |index| {
                self.request(&format!("/{id}/result/chunks/{index}"), None, deadline).map_err(|_| error("The statement succeeded. Could not fetch the remaining Databricks results."))
            })?;
            result.elapsed = start.elapsed();
            Ok(result)
        })();
        cancel
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handles
            .retain(|h| h != &id);
        result
    }

    pub fn catalog_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        // The system information schema spans catalogs. Restrict both sides
        // of the join and keep visible schemas even without visible tables.
        let sql = "SELECT s.schema_name AS schema_name, t.table_name AS relation_name, \
            CASE WHEN t.table_type = 'VIEW' THEN 'view' WHEN t.table_type = 'MATERIALIZED_VIEW' \
            THEN 'materialized_view' ELSE 'table' END AS relation_kind \
            FROM information_schema.schemata s LEFT JOIN information_schema.tables t \
            ON t.table_catalog = s.catalog_name AND t.table_schema = s.schema_name \
            WHERE s.catalog_name = current_catalog() ORDER BY s.schema_name, t.table_name";
        let mut tables = self.generated(sql, cancel, Fetch::default())?;
        let empty = tables
            .rows
            .iter()
            .filter(|row| row.get(1).is_none())
            .map(|row| {
                Ok(super::Schema {
                    name: row.get(0).ok_or_else(invalid)?.into(),
                    relations: Vec::new(),
                    routines: Vec::new(),
                    sequences: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, DbError>>()?;
        tables.rows.retain(|row| row.get(1).is_some());
        let mut catalog = assemble_catalog(tables, QueryResult::default())?;
        catalog.schemas.extend(empty);
        catalog.schemas.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(catalog)
    }

    /// Unity Catalog reserves COLUMN_DEFAULT but reports NULL. Only Import
    /// Rows needs an extra metadata request. Older warehouses without JSON
    /// DESCRIBE must keep treating unmapped NOT NULL columns as required.
    pub fn import_structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        let cancel = CancelToken::default();
        let mut structure = self.structure_cancellable(schema, relation, &cancel)?;
        if !structure
            .columns
            .iter()
            .any(|c| !c.nullable && c.default.is_none())
        {
            return Ok(structure);
        }
        let mut body = self.config.statement(
            None,
            "DESCRIBE TABLE EXTENDED IDENTIFIER(:table_name) AS JSON",
        );
        let name = super::Engine::Databricks.qualified(schema, relation);
        body["parameters"] = json!([{"name":"table_name","value":name}]);
        let Ok(description) = self.submit(body, &cancel, Fetch::default(), false) else {
            return Ok(structure);
        };
        if let [row] = description.rows.as_slice()
            && let Some(text) = row.get(0)
            && let Ok(table) = serde_json::from_str::<Value>(text)
            && let Some(columns) = table["columns"].as_array()
        {
            for column in &mut structure.columns {
                let Some(field) = columns.iter().find(|field| field["name"] == column.name) else {
                    continue;
                };
                if let Some(default) = field["default"].as_str().map(str::trim)
                    && !default.is_empty()
                    && !default.eq_ignore_ascii_case("null")
                {
                    column.default = Some(default.to_owned());
                }
            }
        }
        Ok(structure)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        let mut body = self.config.statement(
            None,
            "SELECT column_name, full_data_type, is_nullable, column_default, comment \
            FROM information_schema.columns WHERE table_catalog = current_catalog() AND table_schema = :schema_name AND table_name = :table_name ORDER BY ordinal_position",
        );
        body["parameters"] =
            json!([{"name":"schema_name","value":schema},{"name":"table_name","value":relation}]);
        let columns = self
            .submit(body, cancel, Fetch::default(), false)?
            .rows
            .iter()
            .map(|row| {
                Ok(ColumnDefinition {
                    name: row.get(0).ok_or_else(invalid)?.into(),
                    data_type: row.get(1).ok_or_else(invalid)?.into(),
                    nullable: row.get(2) == Some("YES"),
                    default: row.get(3).map(str::to_owned),
                    comment: row.get(4).map(str::to_owned),
                    choices: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, DbError>>()?;
        Ok(Structure {
            columns,
            ..Structure::default()
        })
    }
}

fn affected(reply: &Value) -> Option<u64> {
    let manifest = &reply["manifest"];
    if manifest["truncated"] == true || manifest["total_row_count"] != 1 {
        return None;
    }
    let columns = manifest["schema"]["columns"].as_array()?;
    let [row] = reply["result"]["data_array"].as_array()?.as_slice() else {
        return None;
    };
    let cells = row
        .as_array()
        .filter(|cells| cells.len() == columns.len())?;
    let mut counts = columns
        .iter()
        .zip(cells)
        .filter(|(c, _)| c["name"] == "num_affected_rows");
    let (_, count) = counts.next()?;
    if counts.next().is_some() {
        return None;
    }
    count.as_str()?.parse().ok()
}

// INLINE results are bounded by the warehouse. A server-truncated result
// cannot safely serve a catalog or a full export.
fn decode(
    mut reply: Value,
    fetch: Fetch,
    cancel: &CancelToken,
    mut next: impl FnMut(usize) -> Result<Value, DbError>,
) -> Result<QueryResult, DbError> {
    let manifest = &reply["manifest"];
    if manifest["truncated"] == true {
        return Err(error(
            "Databricks truncated the inline result. Select fewer rows or columns.",
        ));
    }
    let total = manifest["total_row_count"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(invalid)?;
    let schema = &manifest["schema"];
    // An empty repeated field can be omitted for a DDL response.
    let fields = match &schema["columns"] {
        Value::Array(columns) => columns.as_slice(),
        Value::Null if total == 0 && schema["column_count"] == 0 => &[],
        _ => return Err(invalid()),
    };
    if schema["column_count"]
        .as_u64()
        .is_some_and(|n| n != fields.len() as u64)
        || (total > 0 && fields.is_empty())
    {
        return Err(invalid());
    }
    let columns = fields
        .iter()
        .map(|c| {
            Ok(Column {
                name: c["name"].as_str().ok_or_else(invalid)?.to_owned(),
                data_type: c["type_text"]
                    .as_str()
                    .or_else(|| c["type_name"].as_str())
                    .map(str::to_owned),
            })
        })
        .collect::<Result<Vec<_>, DbError>>()?;
    if let Some(feed) = fetch.feed {
        feed.begin(columns.clone());
    }
    let mut result = QueryResult {
        columns,
        ..QueryResult::default()
    };
    let keep = fetch.limit.unwrap_or(total).min(total);
    let mut chunk = reply["result"].take();
    let mut count = 0;
    let mut index = 0;
    while count < keep {
        if chunk["row_offset"].as_u64() != Some(count as u64)
            || chunk["chunk_index"].as_u64() != Some(index as u64)
        {
            return Err(invalid());
        }
        let rows = chunk["data_array"]
            .as_array()
            .filter(|r| !r.is_empty() && r.len() <= total - count)
            .ok_or_else(invalid)?;
        for cells in rows.iter().take(keep - count) {
            let cells = cells
                .as_array()
                .filter(|c| c.len() == result.columns.len())
                .ok_or_else(invalid)?;
            if cells.iter().any(|v| !v.is_null() && !v.is_string()) {
                return Err(invalid());
            }
            let row = Row::new(cells.iter().map(Value::as_str))?;
            result.bytes += row.text_len();
            if let Some(feed) = fetch.feed {
                feed.push(row);
            } else {
                result.rows.push(row);
            }
            count += 1;
        }
        if count < keep {
            index += 1;
            if chunk["next_chunk_index"].as_u64() != Some(index as u64) {
                return Err(invalid());
            }
            if cancel.is_asked() {
                return Err(error(
                    "The statement succeeded. Fetching further results was cancelled.",
                ));
            }
            chunk = next(index)?;
        }
    }
    if keep < total {
        result.capped_from = Some(total);
    }
    if let Some(feed) = fetch.feed
        && fetch.limit == Some(count)
    {
        feed.fill();
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) mod mock;

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> DatabricksConfig {
        DatabricksConfig {
            host: "https://Example.cloud.databricks.com/".into(),
            warehouse_id: "0123456789abcdef".into(),
            catalog: "main".into(),
            token: "synthetic-token".into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_warehouse_offers_table_imports_and_diagrams_but_no_schema_export() {
        let target = crate::db::Target::built_in(crate::db::Engine::Databricks);
        assert!(target.takes_imports(crate::db::RelationKind::Table));
        assert!(!target.takes_inserts(crate::db::RelationKind::Table));
        assert!(!target.takes_inserts(crate::db::RelationKind::View));
        assert!(target.reviews_query_apply() && target.edits_query_rows());
        assert!(!target.keeps_edits() && !target.row_edits());
        assert!(!target.takes_imports(crate::db::RelationKind::MaterializedView));
        assert!(!target.takes_imports(crate::db::RelationKind::View));
        assert!(target.exports_schema().is_none());
        assert!(target.draws_diagrams());
    }

    #[test]
    fn a_workspace_is_an_https_origin_and_the_token_is_not_profile_text() {
        let mut account = config();
        assert_eq!(
            account.endpoint().unwrap(),
            "https://example.cloud.databricks.com/api/2.0/sql/statements"
        );
        assert!(!format!("{account:?}").contains(&account.token));
        for bad in [
            "http://example.com",
            "user:secret@example.com",
            "example.com/path",
            "example.org?token=x",
            "example.org:8443",
            "https://example.org\n.evil",
        ] {
            account.host = bad.into();
            assert!(account.validate_target().is_err());
        }
    }

    #[test]
    fn tab_scope_rides_alongside_the_unmodified_statement() {
        let account = config();
        let sql = "SELECT 'Mixed Case' AS `Name`; -- keep this\n";
        let body = account.statement(Some("reports"), sql);
        assert_eq!(body["statement"], sql);
        assert_eq!(body["catalog"], "main");
        assert_eq!(body["schema"], "reports");
        assert_eq!(body["warehouse_id"], account.warehouse_id);
        assert!(body.get("row_limit").is_none());
        assert!(!body.to_string().contains(&account.token));
        assert!(account.statement(None, sql).get("schema").is_none());
    }

    fn first_page() -> Value {
        json!({"manifest":{"total_row_count":3,"schema":{"columns":[{"name":"n","type_text":"STRING"}]}},
            "result":{"chunk_index":0,"row_offset":0,"data_array":[[null],[""]],"next_chunk_index":1}})
    }

    #[test]
    fn inline_chunks_preserve_nulls_and_only_fetch_the_rows_needed() {
        let cancel = CancelToken::default();
        let rows = decode(first_page(), Fetch::default(), &cancel, |i| {
            assert_eq!(i, 1);
            Ok(json!({"chunk_index":1,"row_offset":2,"data_array":[["四"]]}))
        })
        .unwrap();
        assert_eq!(rows.rows[0].get(0), None);
        assert_eq!(rows.rows[1].get(0), Some(""));
        assert_eq!(rows.rows[2].get(0), Some("四"));
        assert_eq!(rows.bytes, 3);
        let capped = decode(
            first_page(),
            Fetch {
                limit: Some(2),
                ..Fetch::default()
            },
            &cancel,
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(capped.rows.len(), 2);
        assert_eq!(capped.capped_from, Some(3));
    }

    #[test]
    fn successful_ddl_can_have_no_result_columns() {
        let reply = json!({"manifest":{"total_row_count":0,"schema":{"column_count":0}}});
        let result = decode(
            reply,
            Fetch::default(),
            &CancelToken::default(),
            |_| unreachable!(),
        )
        .unwrap();
        assert!(result.columns.is_empty() && result.rows.is_empty());
    }

    #[test]
    fn incomplete_results_cannot_pass_for_a_full_export() {
        let cancel = CancelToken::default();
        let mut truncated = first_page();
        truncated["manifest"]["truncated"] = json!(true);
        assert!(decode(truncated, Fetch::default(), &cancel, |_| unreachable!()).is_err());
        for chunk in [
            json!({"chunk_index":1,"row_offset":0,"data_array":[["duplicate"]]}),
            json!({"chunk_index":1,"row_offset":2,"data_array":[[1]]}),
            json!({"chunk_index":1,"row_offset":2,"data_array":[[]]}),
        ] {
            assert!(
                decode(first_page(), Fetch::default(), &cancel, |_| Ok(
                    chunk.clone()
                ))
                .is_err()
            );
        }
        cancel.ask();
        assert!(decode(first_page(), Fetch::default(), &cancel, |_| unreachable!()).is_err());
    }
    #[test]
    fn an_expired_deadline_stops_chunk_requests_before_connecting() {
        let connection = Connection {
            url: "https://invalid.example".into(),
            agent: ureq::Agent::new_with_defaults(),
            config: Arc::new(config()),
            schema: Arc::new(Mutex::new(None)),
        };
        assert!(
            connection
                .request("/abc/result/chunks/1", None, Some(Instant::now()))
                .unwrap_err()
                .stopped_waiting()
        );
    }

    fn connected(mock: &mock::Warehouse) -> Connection {
        Connection::open(&DatabricksConfig {
            host: mock.host(),
            ..config()
        })
        .unwrap()
    }

    #[test]
    fn databricks_import_allows_only_confirmed_defaults_to_be_omitted() {
        use crate::db::Engine;
        use crate::import_rows::{Format, Options, Plan, TargetColumn, prepare};

        let mock = mock::Warehouse::start();
        let connection = crate::db::Connection::Databricks(connected(&mock));
        let engine = Engine::Databricks;
        let structure = connection.import_structure("main", "events").unwrap();
        let columns = TargetColumn::from_structure(&structure, engine);
        assert!(!columns[0].has_default);
        assert!(columns[1].has_default);
        let csv = b"id\n42\n";
        let options = Options::detected(Format::Csv, csv);
        let checked = prepare(csv, &options, &columns, None, engine)
            .unwrap()
            .checked;
        assert!(checked.problems.is_empty());
        let plan = Plan::new(
            engine,
            "main".into(),
            "events".into(),
            checked,
            &options,
            false,
        );
        assert_eq!(
            plan.statement(0).unwrap(),
            "INSERT INTO `main`.`events` (`id`) VALUES ('42')"
        );
        let missing = prepare(b"label\nx\n", &options, &columns, None, engine).unwrap();
        assert!(
            missing
                .checked
                .problems
                .iter()
                .any(|p| p.message.contains("`id`"))
        );

        // A warehouse without DESCRIBE AS JSON supplies no evidence that
        // the server would fill a missing required column.
        let fallback = connection.import_structure("main", "people").unwrap();
        assert!(!TargetColumn::from_structure(&fallback, engine)[0].has_default);
    }

    #[test]
    fn databricks_import_reviews_and_gates_each_independent_chunk() {
        use crate::db::{Engine, Target};
        use crate::import_rows::{
            Format, Options, Outcome, Plan, Run, Step, TargetColumn, prepare, send,
        };
        use crate::sql::Mode;

        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let engine = Engine::Databricks;
        let target = Target::built_in(engine);
        let cancel = CancelToken::default();
        let structure = connection
            .structure_cancellable("main", "people", &cancel)
            .unwrap();
        let columns = TargetColumn::from_structure(&structure, engine);
        let csv = b"id,name\n3,O'Neil\\a\n4,\n5,lost\n6,never\n";
        let options = Options::detected(Format::Csv, csv);
        let checked = prepare(csv, &options, &columns, None, engine)
            .unwrap()
            .checked;
        assert_eq!(checked.problems, []);
        let mut plan = Plan::new(
            engine,
            "main".into(),
            "people".into(),
            checked,
            &options,
            engine.skips_duplicates(),
        );
        assert!(plan.begin.is_none());
        assert!(!plan.skip);
        plan.chunks = vec![0..2, 2..3, 3..4];
        let first = plan.sql(Step::Chunk(0)).unwrap();
        assert_eq!(plan.preview_sql().unwrap(), format!("{first};"));
        connection.set_schema(Some("empty"));
        let own = crate::db::Connection::Databricks(connection)
            .apart()
            .unwrap();
        let submit = |sql: &str, mode| send(&own, target, sql, mode, &[], &cancel);
        assert!(submit(&first, Mode::ReadOnly).is_err());
        assert!(submit(&format!("{first}; DROP TABLE t"), Mode::Full).is_err());

        let mut run = Run::new(vec![2, 1, 1], false);
        assert_eq!(run.next(), Some(Step::Chunk(0)));
        let accepted = submit(&first, Mode::ReadWrite).unwrap();
        assert_eq!(accepted, Some(2));
        run.landed(Step::Chunk(0), Ok(accepted));
        let second = run.next().unwrap();
        let sql = plan.sql(second).unwrap();
        run.landed(second, submit(&sql, Mode::ReadWrite));
        assert_eq!(run.next(), None);
        let outcome = run.outcome().unwrap();
        assert!(matches!(
            outcome,
            Outcome::Unconfirmed {
                committed: 2,
                chunk: 1,
                ..
            }
        ));
        assert!(outcome.summary(&plan).contains("may also have committed"));
    }

    #[test]
    fn a_missing_statement_id_or_state_leaves_the_outcome_unknown() {
        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let cancel = CancelToken::default();
        for sql in [
            "UPDATE missing_id SET n = 2",
            "UPDATE missing_status SET n = 2",
        ] {
            let err = connection
                .query_with(sql, &cancel, Fetch::default())
                .unwrap_err();
            assert!(err.lost_reply());
            assert!(cancel.0.lock().unwrap().handles.is_empty());
            assert_eq!(mock.cancel.is_asked(), sql.contains("missing_status"));
        }
    }

    #[test]
    fn a_cancelled_databricks_read_leaves_the_connection_usable() {
        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let error = connection
            .query_with(
                "SELECT count(*) FROM information_schema.columns",
                &mock.cancel,
                Fetch::default(),
            )
            .unwrap_err();
        assert_eq!(error.message, "Cancelled.");
        assert!(mock.cancel.0.lock().unwrap().handles.is_empty());
        let result = connection
            .query_with("SELECT 1", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("1"));
    }

    #[test]
    fn a_cancel_before_the_handle_arrives_cannot_undo_a_finished_write() {
        let mock = mock::Warehouse::start();
        let result = connected(&mock)
            .query_with("UPDATE t SET n = 2", &mock.cancel, Fetch::default())
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("1"));
        assert!(mock.cancel.0.lock().unwrap().handles.is_empty());
    }

    #[test]
    fn databricks_warehouse_browse_and_fetch_across_pages() {
        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let cancel = CancelToken::default();
        let catalog = connection.catalog_cancellable(&cancel).unwrap();
        assert_eq!(catalog.schemas[0].name, "empty");
        assert!(catalog.schemas[0].relations.is_empty());
        assert_eq!(
            catalog.schemas[1].relations[1].kind,
            crate::db::RelationKind::View
        );
        let structure = connection
            .structure_cancellable("main", "people", &cancel)
            .unwrap();
        assert_eq!(structure.columns[0].data_type, "BIGINT");
        assert!(structure.columns[1].nullable);
        connection.set_schema(Some("empty"));
        let schema = connection
            .query_with("SELECT current_schema()", &cancel, Fetch::default())
            .unwrap();
        assert_eq!(schema.rows[0].get(0), Some("empty"));
        let rows = connection
            .generated("SELECT * FROM `main`.`people`", &cancel, Fetch::default())
            .unwrap();
        assert_eq!(rows.rows[0].get(1), Some("Ada"));
        assert_eq!(rows.rows[1].get(1), None);
    }

    #[test]
    fn databricks_diagram_pairs_composite_columns_and_scopes_cancel() {
        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let closed = CancelToken::default();
        connection.cancel(&closed).unwrap();
        assert!(connection.schema_graph(&["main".into()], &closed).is_err());
        let graph = connection
            .schema_graph(&["main".into(), "other'".into()], &CancelToken::default())
            .unwrap();
        assert_eq!(graph.tables.len(), 2);
        assert!(graph.tables[1].columns[0].primary);
        assert!(!graph.tables[1].columns[0].unique);
        assert!(graph.tables[0].columns[1].foreign);
        assert_eq!(graph.keys.len(), 1);
        assert_eq!(graph.keys[0].columns, [1, 0]);
        assert_eq!(
            graph.keys[0].referenced,
            crate::db::KeyTarget::Table {
                table: 1,
                columns: vec![1, 0]
            }
        );
    }

    #[test]
    fn databricks_edits_only_whole_rows_in_the_bound_catalog() {
        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let cancel = CancelToken::default();
        let select = |sql| {
            connection
                .query_bound(Some("main"), sql, &cancel, Fetch::default())
                .unwrap()
        };
        for sql in [
            "SELECT * FROM people",
            "SELECT id,name FROM main.people",
            "SELECT * FROM main.main.people",
        ] {
            let result = select(sql);
            let edit = result.edit.expect(sql);
            assert_eq!(edit.schema, "main");
            assert_eq!(edit.keys, [0, 1]);
            assert_eq!(
                edit.row_match,
                crate::db::RowMatch::EveryColumn { fixed: vec![] }
            );
        }
        for sql in [
            "SELECT id FROM people",
            "SELECT * FROM other.main.people",
            "SELECT * FROM main.people p JOIN main.people q ON p.id=q.id",
            "SELECT name AS id, id AS name FROM people",
            "SELECT DISTINCT * FROM people",
        ] {
            let result = select(sql);
            assert!(
                result.edit.is_none() && result.read_only_reason.is_some(),
                "{sql}"
            );
        }
        let result = connection
            .query_bound(
                Some("main"),
                "SELECT * FROM people",
                &cancel,
                Fetch {
                    skip_edit_target: true,
                    ..Fetch::default()
                },
            )
            .unwrap();
        assert!(result.edit.is_none() && result.read_only_reason.is_none());
    }

    #[test]
    fn databricks_writes_stop_after_a_stale_or_unconfirmed_change() {
        use crate::{db::Engine, result_grid::NewValue, sql};
        let mock = mock::Warehouse::start();
        let connection = connected(&mock);
        let engine = Engine::Databricks;
        let run = |sql: &str| connection.generated(sql, &CancelToken::default(), Fetch::default());
        let update = sql::update_row(
            engine,
            "main",
            "people",
            &[("name", NewValue::Value("Grace".into()))],
            &[("id", "1"), ("name", "Ada")],
            &[],
        )
        .unwrap();
        let batch = format!("{update};\n{update};");
        let failure = run(&batch).unwrap_err();
        assert!(failure.message.contains("Statement 2 of 2"), "{failure:?}");
        assert!(failure.message.contains("No row changed"));
        let delete =
            sql::delete_row_matching(engine, "main", "people", &[("id", "lost")], &["name"], &[])
                .unwrap();
        assert!(sql::delete_matches_key_on(engine, &delete, &["name", "id"]));
        let missing = run(&delete.replace("'lost'", "'missing'")).unwrap_err();
        assert!(missing.message.contains("before retrying"));
        let failure = run(&delete).unwrap_err();
        assert!(failure.lost_reply() && failure.message.contains("before retrying"));
    }

    fn test_schema() -> String {
        let schema = std::env::var("DATABRICKS_TEST_SCHEMA").expect("Set DATABRICKS_TEST_SCHEMA");
        assert!(
            schema.starts_with("dbdelve_qa_")
                && schema
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        );
        schema
    }

    struct DropTable<'a>(&'a Connection, String);
    impl Drop for DropTable<'_> {
        fn drop(&mut self) {
            let _ = self.0.query_with(
                &format!("DROP TABLE {}", self.1),
                &CancelToken::default(),
                Fetch::default(),
            );
        }
    }

    #[test]
    #[ignore = "needs a disposable Unity Catalog schema and a writable SQL warehouse"]
    fn live_databricks_grid() {
        use crate::{db::Engine, result_grid::NewValue, sql};
        let schema = test_schema();
        let connection = live_connection();
        let cancel = CancelToken::default();
        let query = |sql: &str| {
            connection
                .query_with(sql, &cancel, Fetch::default())
                .unwrap()
        };
        let send = |sql: &str| connection.generated(sql, &cancel, Fetch::default());
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let table = format!("grid_{nonce}");
        let name = format!("{schema}.{table}");
        query(&format!(
            "CREATE TABLE {name} (id BIGINT, name STRING) USING DELTA"
        ));
        let _drop = DropTable(&connection, name.clone());
        let engine = Engine::Databricks;
        query(&format!(
            "INSERT INTO {name} VALUES (1, 'Ada'), (2, NULL), (2, NULL)"
        ));
        let read = format!("SELECT * FROM {name} ORDER BY id");
        let rows = query(&read);
        assert!(rows.edit.is_some(), "{:?}", rows.read_only_reason);
        let update = sql::update_row(
            engine,
            &schema,
            &table,
            &[("name", NewValue::Value(r"O'Neil\a".into()))],
            &[("id", "1"), ("name", "Ada")],
            &[],
        )
        .unwrap();
        assert_eq!(send(&update).unwrap().rows_affected, Some(1));
        assert!(
            send(&update)
                .unwrap_err()
                .message
                .contains("No row changed")
        );
        let duplicate =
            sql::delete_row_matching(engine, &schema, &table, &[("id", "2")], &["name"], &[])
                .unwrap();
        assert!(
            send(&duplicate)
                .unwrap_err()
                .message
                .contains("No row changed")
        );
        let rows = query(&read);
        assert_eq!(rows.rows.len(), 3);
        assert_eq!(rows.rows[0].get(1), Some(r"O'Neil\a"));
        let delete = sql::delete_row(
            engine,
            &schema,
            &table,
            &[("id", "1"), ("name", r"O'Neil\a")],
            &[],
        )
        .unwrap();
        assert_eq!(send(&delete).unwrap().rows_affected, Some(1));
        assert_eq!(query(&read).rows.len(), 2);
    }

    #[test]
    #[ignore = "needs a disposable Unity Catalog schema and a writable SQL warehouse"]
    fn live_databricks_import_and_diagram() {
        use crate::db::{Engine, Target};
        use crate::import_rows::{Format, Options, Plan, Step, TargetColumn, prepare, send};
        use crate::sql::Mode;
        let schema = test_schema();
        let connection = live_connection();
        let cancel = CancelToken::default();
        let query = |sql: &str| {
            connection
                .query_with(sql, &cancel, Fetch::default())
                .unwrap()
        };
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let people = format!("people_{nonce}");
        let orders = format!("orders_{nonce}");
        let parent = format!("{schema}.{people}");
        let child = format!("{schema}.{orders}");
        query(&format!(
            "CREATE TABLE {parent} (id BIGINT NOT NULL PRIMARY KEY, name STRING) USING DELTA"
        ));
        let _parent = DropTable(&connection, parent.clone());
        query(&format!(
            "CREATE TABLE {child} (buyer BIGINT, FOREIGN KEY (buyer) REFERENCES {parent}(id)) USING DELTA"
        ));
        let _child = DropTable(&connection, child);
        let engine = Engine::Databricks;
        let structure = connection
            .structure_cancellable(&schema, &people, &cancel)
            .unwrap();
        let columns = TargetColumn::from_structure(&structure, engine);
        let csv = b"id,name\n3,O'Neil\\a\n4,\n";
        let options = Options::detected(Format::Csv, csv);
        let checked = prepare(csv, &options, &columns, None, engine)
            .unwrap()
            .checked;
        assert!(checked.problems.is_empty());
        let plan = Plan::new(
            engine,
            schema.clone(),
            people.clone(),
            checked,
            &options,
            false,
        );
        let sql = plan.sql(Step::Chunk(0)).unwrap();
        let own = crate::db::Connection::Databricks(connection.clone())
            .apart()
            .unwrap();
        send(
            &own,
            Target::built_in(engine),
            &sql,
            Mode::ReadWrite,
            &[],
            &cancel,
        )
        .unwrap();
        let result = query(&format!("SELECT id,name FROM {parent} ORDER BY id"));
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0].get(1), Some(r"O'Neil\a"));
        assert_eq!(result.rows[1].get(1), None);
        let graph = own.schema_graph(&[schema]).unwrap();
        assert!(graph.keys.iter().any(|key| {
            graph.tables[key.table as usize].name.as_ref() == orders &&
            matches!(&key.referenced, crate::db::KeyTarget::Table{table,..} if graph.tables[*table as usize].name.as_ref() == people)
        }));
    }

    fn live_connection() -> Connection {
        let required = |key| {
            std::env::var(key)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| panic!("Set {key} for the live warehouse test"))
        };
        let config = DatabricksConfig {
            host: required("DATABRICKS_HOST"),
            token: required("DATABRICKS_TOKEN"),
            warehouse_id: required("DATABRICKS_WAREHOUSE_ID"),
            catalog: required("DATABRICKS_CATALOG"),
            statement_timeout: 120,
            ..Default::default()
        };
        assert!(mock::port(&config).is_none(), "Live tests require HTTPS");
        Connection::open(&config).expect("warehouse connection")
    }

    #[test]
    #[ignore = "requires an authorized Databricks SQL warehouse"]
    fn live_databricks_catalog_columns_and_schema() {
        let connection = live_connection();
        let cancel = CancelToken::default();
        let catalog = connection.catalog_cancellable(&cancel).unwrap();
        let schema = catalog
            .schemas
            .iter()
            .find(|s| s.name == "information_schema")
            .expect("catalog information schema");
        assert!(schema.relations.iter().any(|r| r.name == "tables"));
        let structure = connection
            .structure_cancellable(&schema.name, "tables", &cancel)
            .unwrap();
        assert!(
            structure
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case("table_catalog"))
        );
        connection.set_schema(Some(&schema.name));
        let result = connection
            .query_with(
                "SELECT current_catalog(), current_schema(), CAST(NULL AS STRING)",
                &cancel,
                Fetch::default(),
            )
            .unwrap();
        assert!(
            result.rows[0]
                .get(0)
                .unwrap()
                .eq_ignore_ascii_case(&connection.config.catalog)
        );
        assert_eq!(result.rows[0].get(1), Some(schema.name.as_str()));
        assert_eq!(result.rows[0].get(2), None);
        let rows = connection
            .query_with(
                "SELECT table_name FROM tables WHERE table_catalog = current_catalog() LIMIT 1",
                &cancel,
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(rows.rows.len(), 1);
    }

    #[test]
    #[ignore = "requires an authorized Databricks SQL warehouse"]
    fn live_databricks_cancel_and_reuse() {
        let connection = live_connection();
        let reply = connection
            .request(
                "",
                Some(&connection.config.statement(None, "SELECT 1")),
                None,
            )
            .unwrap();
        let id = reply["statement_id"].as_str().unwrap();
        connection.stop(id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let state = connection
                .request(&format!("/{id}"), None, Some(deadline))
                .unwrap();
            match state["status"]["state"].as_str() {
                // A fast read can legitimately finish before the cancel arrives.
                Some("CANCELED" | "SUCCEEDED") => break,
                Some("PENDING" | "RUNNING") => std::thread::sleep(Duration::from_millis(350)),
                _ => panic!("unexpected state after cancellation"),
            }
        }
        let result = connection
            .query_with("SELECT 2", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("2"));
    }
}
