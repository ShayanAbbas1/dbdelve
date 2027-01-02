//! Cloudflare D1 REST API client (`/raw` query execution and database discovery).

use super::{D1Config, error, looks_like_uuid, normalize_account_id};
use crate::db::{
    CancelToken, Catalog, Column, Databases, DbError, Engine, Fetch, IncomingKey, QueryResult, Row,
    Structure, lost_reply, plain_error, sqlite, stopped_waiting,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_LIST_PAGES: usize = 20;

fn invalid() -> DbError {
    error("Cloudflare D1 returned an incomplete or invalid response.")
}

fn cancelled() -> DbError {
    error("Cancelled.")
}

impl D1Config {
    fn base_url(&self) -> Result<String, DbError> {
        self.validate_target()?;
        if self.token.is_empty() || !self.token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(error("Enter a Cloudflare API token."));
        }
        let account_id = normalize_account_id(&self.account_id);
        Ok(format!(
            "https://api.cloudflare.com/client/v4/accounts/{account_id}/d1/database"
        ))
    }
}

#[derive(Clone)]
pub struct Connection {
    config: Arc<D1Config>,
    base_url: String,
    agent: ureq::Agent,
    database_id: String,
    database_name: String,
    known_databases: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Connection {
    fn client(config: &D1Config) -> Result<(String, ureq::Agent), DbError> {
        let url = config.base_url()?;
        #[cfg(test)]
        if let Some(port) = super::mock::port(config) {
            let account_id = normalize_account_id(&config.account_id);
            return Ok((
                format!("http://127.0.0.1:{port}/client/v4/accounts/{account_id}/d1/database"),
                ureq::Agent::config_builder()
                    .proxy(None)
                    .http_status_as_error(false)
                    .build()
                    .into(),
            ));
        }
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
            .timeout_global(Some(Duration::from_secs(DEFAULT_TIMEOUT_SECS)))
            .user_agent(crate::channel::user_agent())
            .build()
            .into();
        Ok((url, agent))
    }

    pub fn open(config: &D1Config) -> Result<Self, DbError> {
        let (base_url, agent) = Self::client(config)?;
        let requested = config.database.trim().to_owned();
        let mut connection = Self {
            config: Arc::new(config.clone()),
            base_url,
            agent,
            database_id: String::new(),
            database_name: requested.clone(),
            known_databases: Arc::new(Mutex::new(BTreeMap::new())),
        };
        if looks_like_uuid(&requested) {
            connection.database_id = requested;
        } else {
            let (uuid, name) = connection.resolve_database_name(&requested)?;
            connection.database_id = uuid;
            connection.database_name = name;
        }
        connection.query_with("SELECT 1", &CancelToken::default(), Fetch::default())?;
        Ok(connection)
    }

    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        let target = database.trim();
        if target.is_empty() {
            return Err(error("Enter a D1 database name or UUID."));
        }
        let (uuid, name) = if looks_like_uuid(target) {
            (target.to_owned(), target.to_owned())
        } else if let Some(uuid) = self
            .known_databases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(target)
            .cloned()
        {
            (uuid, target.to_owned())
        } else {
            self.resolve_database_name(target)?
        };
        let mut next = self.clone();
        next.database_id = uuid;
        next.database_name = name;
        Ok(next)
    }

    pub fn databases(&self) -> Result<Databases, DbError> {
        let listed = self.list_all_databases()?;
        let mut names = Vec::with_capacity(listed.len() + 1);
        let mut known = self
            .known_databases
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut has_current = false;
        let mut current = self.database_name.clone();
        for (name, uuid) in listed {
            if uuid.eq_ignore_ascii_case(&self.database_id) || name == self.database_name {
                has_current = true;
                current = name.clone();
            }
            known.insert(name.clone(), uuid);
            names.push(name);
        }
        if !has_current && !self.database_name.is_empty() {
            known.insert(self.database_name.clone(), self.database_id.clone());
            names.push(self.database_name.clone());
        }
        names.sort();
        names.dedup();
        Ok(Databases {
            names,
            current: (!current.is_empty()).then_some(current),
            left_out: 0,
        })
    }

    fn resolve_database_name(&self, name: &str) -> Result<(String, String), DbError> {
        let listed = self.list_all_databases()?;
        let mut known = self
            .known_databases
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut exact = None;
        let mut ci = None;
        for (db_name, uuid) in listed {
            if db_name == name {
                exact = Some((uuid.clone(), db_name.clone()));
            } else if ci.is_none() && db_name.eq_ignore_ascii_case(name) {
                ci = Some((uuid.clone(), db_name.clone()));
            }
            known.insert(db_name, uuid);
        }
        exact.or(ci).ok_or_else(|| {
            plain_error(format!(
                "Cloudflare D1 database '{name}' was not found in this account."
            ))
        })
    }

    fn list_all_databases(&self) -> Result<Vec<(String, String)>, DbError> {
        let mut out = Vec::new();
        for page in 1..=MAX_LIST_PAGES {
            let reply = self.request(&format!("?per_page=100&page={page}"), None, None)?;
            let items = reply["result"].as_array().ok_or_else(invalid)?;
            for item in items {
                let Some(uuid) = item["uuid"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let name = item["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(uuid);
                out.push((name.to_owned(), uuid.to_owned()));
            }
            let total = reply["result_info"]["total_count"].as_u64();
            let count = reply["result_info"]["count"]
                .as_u64()
                .unwrap_or(items.len() as u64);
            if items.is_empty()
                || count == 0
                || total.is_some_and(|t| out.len() as u64 >= t)
                || total.is_none()
            {
                break;
            }
        }
        Ok(out)
    }

    // Only construct URLs under the configured Cloudflare API origin.
    // Never forward the bearer token to a redirect or external host.
    fn request(
        &self,
        path: &str,
        body: Option<&Value>,
        deadline: Option<Instant>,
    ) -> Result<Value, DbError> {
        let timeout = || plain_error(stopped_waiting(self.config.statement_timeout));
        let remaining = deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
            .min(Duration::from_secs(DEFAULT_TIMEOUT_SECS));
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
        let url = format!("{}{path}", self.base_url);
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
        let mut response = response.map_err(|_| failure("Cloudflare D1 did not respond."))?;
        let status = response.status();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES as u64)
            .read_to_vec()
            .map_err(|_| failure("Could not read the Cloudflare D1 reply."))?;
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        if !status.is_success() {
            if let Some(message) = parsed
                .as_ref()
                .and_then(|v| api_error(v, &self.config.token))
            {
                return Err(plain_error(message));
            }
            return Err(match status.as_u16() {
                401 | 403 => {
                    error("Cloudflare denied access. Check the API token and D1 permissions.")
                }
                404 => error(
                    "Cloudflare D1 could not find the account or database. Check the Account ID and Database.",
                ),
                429 => error("Cloudflare D1 rate limited the request. Try again shortly."),
                _ if status.is_server_error() || status.as_u16() == 408 => {
                    lost_reply("Cloudflare D1 did not confirm the request.")
                }
                _ => plain_error(format!("Cloudflare D1 returned HTTP {status}.")),
            });
        }
        let reply = parsed.ok_or_else(invalid)?;
        if reply["success"] == false {
            if let Some(message) = api_error(&reply, &self.config.token) {
                return Err(plain_error(message));
            }
            return Err(invalid());
        }
        Ok(reply)
    }

    pub fn query_with(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        if cancel.is_asked() {
            return Err(cancelled());
        }
        let start = Instant::now();
        let seconds = self.config.statement_timeout;
        let deadline = (seconds != 0).then(|| start + Duration::from_secs(seconds.into()));
        let body = json!({ "sql": sql });
        let reply = self.request(&format!("/{}/raw", self.database_id), Some(&body), deadline)?;
        if cancel.is_asked() {
            return Err(cancelled());
        }
        let sets = reply["result"].as_array().ok_or_else(invalid)?;
        if sets.is_empty() {
            return Ok(QueryResult {
                elapsed: start.elapsed(),
                ..QueryResult::default()
            });
        }
        let mut decoded = Vec::with_capacity(sets.len());
        for (idx, set) in sets.iter().enumerate() {
            let set_fetch = if idx + 1 == sets.len() {
                fetch
            } else {
                Fetch {
                    limit: fetch.limit,
                    feed: None,
                    ..Fetch::default()
                }
            };
            decoded.push(decode_set(set, set_fetch, &self.config.token)?);
        }
        let mut primary = decoded.pop().unwrap_or_default();
        primary.elapsed = start.elapsed();
        Ok(primary)
    }

    pub fn generated(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.query_with(sql, cancel, fetch)
    }

    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        cancel.ask();
        Ok(())
    }

    fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        self.query_with(sql, &CancelToken::default(), Fetch::default())
    }

    fn schema(&self) -> sqlite::Schema<impl Fn(&str) -> Result<QueryResult, DbError> + '_> {
        sqlite::Schema {
            run: |sql: &str| self.internal_query(sql),
            engine: Engine::D1,
        }
    }

    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.schema().catalog()
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.schema().structure(schema, relation)
    }

    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        self.schema().references(schema, relation)
    }

    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        self.schema().ddl(schema, relation)
    }
}

fn api_error(reply: &Value, token: &str) -> Option<String> {
    let errors = reply["errors"].as_array()?;
    let parts: Vec<String> = errors
        .iter()
        .filter_map(|e| {
            let msg = e["message"].as_str()?.trim();
            if msg.is_empty() {
                return None;
            }
            let safe = msg.replace(token, "[redacted]");
            match e["code"].as_i64() {
                Some(code) => Some(format!("{safe} (code {code})")),
                None => Some(safe),
            }
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn decode_set(set: &Value, fetch: Fetch, token: &str) -> Result<QueryResult, DbError> {
    if set["success"] == false {
        if let Some(msg) = set["error"].as_str() {
            return Err(plain_error(msg.replace(token, "[redacted]")));
        }
        return Err(invalid());
    }
    let results = &set["results"];
    let raw_columns = results["columns"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let raw_rows = results["rows"].as_array().map(Vec::as_slice).unwrap_or(&[]);

    let columns: Vec<Column> = raw_columns
        .iter()
        .map(|c| {
            Ok(Column {
                name: c.as_str().ok_or_else(invalid)?.to_owned(),
                data_type: None,
            })
        })
        .collect::<Result<Vec<_>, DbError>>()?;

    if let Some(feed) = fetch.feed {
        feed.begin(columns.clone());
    }

    let total = raw_rows.len();
    let keep = fetch.limit.unwrap_or(total).min(total);
    let mut result = QueryResult {
        columns,
        ..QueryResult::default()
    };

    for cells in raw_rows.iter().take(keep) {
        let cells = cells
            .as_array()
            .filter(|c| c.len() == result.columns.len())
            .ok_or_else(invalid)?;
        let rendered: Vec<Option<String>> = cells.iter().map(render_cell).collect();
        let row = Row::new(rendered.iter().map(Option::as_deref))?;
        result.bytes += row.text_len();
        if let Some(feed) = fetch.feed {
            feed.push(row);
        } else {
            result.rows.push(row);
        }
    }

    if keep < total {
        result.capped_from = Some(total);
    }
    if let Some(feed) = fetch.feed
        && fetch.limit == Some(keep)
    {
        feed.fill();
    }

    if result.columns.is_empty()
        && let Some(changes) = set["meta"]["changes"].as_u64()
    {
        result.rows_affected = Some(changes);
    }

    Ok(result)
}

fn render_cell(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { "1" } else { "0" }.to_owned()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            // D1's /raw endpoint returns SQLite BLOB values as JSON arrays of byte integers.
            if let Some(bytes) = items
                .iter()
                .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect::<Option<Vec<u8>>>()
            {
                let mut hex = String::with_capacity(bytes.len() * 2 + 3);
                hex.push_str("x'");
                for b in bytes {
                    use std::fmt::Write;
                    let _ = write!(&mut hex, "{b:02X}");
                }
                hex.push('\'');
                Some(hex)
            } else {
                Some(value.to_string())
            }
        }
        Value::Object(_) => Some(value.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::d1::mock::MockD1;

    fn config_for(mock: &MockD1, database: &str) -> D1Config {
        D1Config {
            account_id: mock.account_id(),
            database: database.into(),
            token: "synthetic-d1-token".into(),
            statement_timeout: 15,
        }
    }

    #[test]
    fn opens_by_name_lists_databases_and_switches() {
        let mock = MockD1::start();
        let conn = Connection::open(&config_for(&mock, "app-db")).unwrap();
        let dbs = conn.databases().unwrap();
        assert_eq!(dbs.names, vec!["analytics-db", "app-db"]);
        assert_eq!(dbs.current.as_deref(), Some("app-db"));

        let other = conn.on_database("analytics-db").unwrap();
        let res = other
            .query_with(
                "SELECT 'analytics'",
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].get(0), Some("analytics"));
    }

    #[test]
    fn catalog_hides_internal_tables_and_reads_structure_and_ddl() {
        let mock = MockD1::start();
        let conn =
            Connection::open(&config_for(&mock, "11111111-2222-3333-4444-555555555555")).unwrap();
        let catalog = conn.catalog().unwrap();
        assert_eq!(catalog.schemas.len(), 1);
        assert_eq!(catalog.schemas[0].name, "main");
        let names: Vec<_> = catalog.schemas[0]
            .relations
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["users"]);

        let structure = conn.structure("main", "users").unwrap();
        assert_eq!(structure.columns.len(), 2);
        assert_eq!(structure.columns[0].name, "id");
        assert_eq!(structure.columns[1].name, "email");

        let ddl = conn.ddl("main", "users").unwrap();
        assert!(ddl.contains("CREATE TABLE users"));
    }

    #[test]
    fn caps_rows_renders_blobs_and_respects_cancel() {
        let mock = MockD1::start();
        let conn =
            Connection::open(&config_for(&mock, "11111111-2222-3333-4444-555555555555")).unwrap();

        let capped = conn
            .query_with(
                "SELECT id, raw_blob, note FROM sample",
                &CancelToken::default(),
                Fetch {
                    limit: Some(1),
                    ..Fetch::default()
                },
            )
            .unwrap();
        assert_eq!(capped.rows.len(), 1);
        assert_eq!(capped.capped_from, Some(2));
        assert_eq!(capped.rows[0].get(0), Some("1"));
        assert_eq!(capped.rows[0].get(1), Some("x'4869'"));
        assert_eq!(capped.rows[0].get(2), None);

        let cancelled = CancelToken::default();
        cancelled.ask();
        let err = conn
            .query_with("SELECT 1", &cancelled, Fetch::default())
            .unwrap_err();
        assert_eq!(err.message, "Cancelled.");
    }

    #[test]
    #[ignore = "requires CLOUDFLARE_ACCOUNT_ID, CLOUDFLARE_D1_DATABASE and CLOUDFLARE_API_TOKEN"]
    fn live_d1_catalog_columns_and_query() {
        let config = D1Config {
            account_id: std::env::var("CLOUDFLARE_ACCOUNT_ID").expect("CLOUDFLARE_ACCOUNT_ID"),
            database: std::env::var("CLOUDFLARE_D1_DATABASE").expect("CLOUDFLARE_D1_DATABASE"),
            token: std::env::var("CLOUDFLARE_API_TOKEN").expect("CLOUDFLARE_API_TOKEN"),
            statement_timeout: 30,
        };
        let conn = Connection::open(&config).expect("open live D1 connection");
        let dbs = conn.databases().expect("list D1 databases");
        assert!(!dbs.names.is_empty());

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let table = format!("dbdelve_d1_test_{nonce}");
        let cancel = CancelToken::default();
        conn.query_with(
            &format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, label TEXT, payload BLOB)"),
            &cancel,
            Fetch::default(),
        )
        .expect("create disposable test table");

        let check = (|| -> Result<(), DbError> {
            conn.query_with(
                &format!("INSERT INTO {table} (id, label, payload) VALUES (1, 'ok', X'4869'), (2, NULL, NULL)"),
                &cancel,
                Fetch::default(),
            )?;

            let catalog = conn.catalog()?;
            assert!(
                catalog
                    .schemas
                    .iter()
                    .any(|s| s.relations.iter().any(|r| r.name == table)),
                "expected {table} in D1 catalog"
            );
            assert!(
                !catalog.schemas.iter().any(|s| s
                    .relations
                    .iter()
                    .any(|r| r.name.starts_with("_cf_") || r.name.starts_with("sqlite_"))),
                "internal D1/SQLite tables must stay hidden"
            );

            let structure = conn.structure("main", &table)?;
            assert_eq!(structure.columns.len(), 3);
            assert_eq!(structure.columns[0].name, "id");
            assert_eq!(structure.columns[1].name, "label");
            assert_eq!(structure.columns[2].name, "payload");

            let ddl = conn.ddl("main", &table)?;
            assert!(ddl.contains(&table));

            let rows = conn.query_with(
                &format!("SELECT id, label, payload FROM {table} ORDER BY id"),
                &cancel,
                Fetch::default(),
            )?;
            assert_eq!(rows.rows.len(), 2);
            assert_eq!(rows.rows[0].get(0), Some("1"));
            assert_eq!(rows.rows[0].get(1), Some("ok"));
            assert_eq!(rows.rows[0].get(2), Some("x'4869'"));
            assert_eq!(rows.rows[1].get(0), Some("2"));
            assert_eq!(rows.rows[1].get(1), None);
            assert_eq!(rows.rows[1].get(2), None);
            Ok(())
        })();

        let _ = conn.query_with(
            &format!("DROP TABLE IF EXISTS {table}"),
            &cancel,
            Fetch::default(),
        );
        check.expect("live D1 assertions");
    }
}
