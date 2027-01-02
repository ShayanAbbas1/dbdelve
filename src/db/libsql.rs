//! Hosted libSQL over the Hrana 3 HTTP pipeline. Only an explicit transaction
//! retains a stream between requests. The rotating baton belongs to one session.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

use super::{
    CANCELLED_UNSENT, CancelToken, Column, DbError, Engine, Fetch, QueryResult, RowBuilder,
    plain_error,
    sqlite::{Schema, render_real},
};

#[derive(Clone, PartialEq, Eq)]
pub struct LibsqlConfig {
    pub(crate) url: String,
    pub(crate) token: String,
    pub(super) statement_timeout: u32,
}

impl std::fmt::Debug for LibsqlConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibsqlConfig").finish_non_exhaustive()
    }
}

impl LibsqlConfig {
    pub fn new(input: &str, token: String, statement_timeout: u32) -> Result<Self, String> {
        let invalid = || crate::i18n::t("db.libsql.invalid_url").to_string();
        let (scheme, authority) = input.trim().split_once("://").ok_or_else(invalid)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        // Validate the original authority before URL parsing can normalise
        // away credentials, dot segments or control characters.
        if !matches!(scheme.to_ascii_lowercase().as_str(), "libsql" | "https")
            || authority.contains(['/', '\\', '@', '?', '#', '%'])
            || authority.ends_with(':')
            || authority
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid());
        }
        let url = url::Url::parse(&format!("https://{authority}")).map_err(|_| invalid())?;
        if url.host().is_none() || url.port() == Some(0) {
            return Err(invalid());
        }
        Ok(Self {
            url: format!("libsql://{}", url.authority()),
            token,
            statement_timeout,
        })
    }

    pub(crate) fn authority(&self) -> &str {
        &self.url["libsql://".len()..]
    }
}

#[derive(Clone)]
pub struct Connection {
    client: Arc<Client>,
    session: Arc<Mutex<Session>>,
}

struct Client {
    agent: ureq::Agent,
    endpoint: String,
    token: String,
}

#[derive(Default)]
struct Session {
    baton: Option<String>,
    lost: bool,
}

fn error(message: &str) -> DbError {
    plain_error(message.into())
}

fn invalid() -> DbError {
    error("Invalid libSQL response. Check the result before retrying a write.")
}

impl Connection {
    pub(super) fn open(config: LibsqlConfig) -> Result<Self, DbError> {
        let roots = crate::tls::root_certificates(None)
            .map_err(plain_error)?
            .iter()
            .map(|der| ureq::tls::Certificate::from_der(der.as_ref()).to_owned())
            .collect::<Vec<_>>();
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::new_with_certs(&roots))
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(
                (config.statement_timeout != 0)
                    .then(|| Duration::from_secs(config.statement_timeout.into())),
            )
            .user_agent(crate::channel::user_agent())
            .build()
            .into();
        let connection = Self {
            client: Arc::new(Client {
                agent,
                endpoint: format!("https://{}/v3/pipeline", config.authority()),
                token: config.token,
            }),
            session: Arc::default(),
        };
        connection.read("SELECT 1", &CancelToken::default())?;
        Ok(connection)
    }

    pub(super) fn alongside(&self) -> Self {
        Self {
            client: self.client.clone(),
            session: Arc::default(),
        }
    }

    pub(super) fn is_lost(&self) -> bool {
        match self.session.try_lock() {
            Ok(session) => session.lost,
            Err(std::sync::TryLockError::WouldBlock) => false,
            Err(std::sync::TryLockError::Poisoned(_)) => true,
        }
    }

    fn read(&self, sql: &str, cancel: &CancelToken) -> Result<QueryResult, DbError> {
        self.query(
            sql,
            cancel,
            Fetch {
                reads_only: true,
                ..Fetch::default()
            },
        )
    }

    pub(super) fn schema(&self) -> Schema<impl Fn(&str) -> Result<QueryResult, DbError> + '_> {
        self.schema_with(CancelToken::default())
    }

    pub(super) fn schema_with(
        &self,
        cancel: CancelToken,
    ) -> Schema<impl Fn(&str) -> Result<QueryResult, DbError> + '_> {
        // libSQL supports SQLite's schema argument to pragma functions.
        Schema {
            run: move |sql: &str| self.read(sql, &cancel),
            engine: Engine::Sqlite,
        }
    }

    pub(super) fn query(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let lost =
            || error("The libSQL session was lost. Reconnect before running another statement.");
        let mut session = self.session.lock().map_err(|_| lost())?;
        if session.lost {
            return Err(lost());
        }
        let _held = fetch.hold()?;
        if cancel.is_asked() {
            return Err(error(CANCELLED_UNSENT));
        }
        let start = Instant::now();
        let was_open = session.baton.is_some();
        let close = !was_open && fetch.reads_only;
        let body = json!({
            "baton": session.baton,
            "requests": [
                {"type":"execute", "stmt":{"sql":sql, "args":[], "named_args":[], "want_rows":true}},
                {"type":if close { "close" } else { "get_autocommit" }}
            ]
        });
        // Never send a later write on a fresh stream after losing a transaction
        // or the reply to a statement which might have started one.
        session.lost = !close;
        let Reply {
            baton,
            results: [execution, state],
        } = self.client.post(&body)?;
        let state = state.ok()?;
        let transaction = match state.kind.as_str() {
            "close" if close => false,
            "get_autocommit" if !close => !state.is_autocommit.ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        session.baton = if transaction {
            Some(baton.filter(|s| !s.is_empty()).ok_or_else(invalid)?)
        } else {
            if let Some(baton) = baton {
                self.client.close(&baton);
            }
            None
        };
        if execution.kind == "error" {
            // An expired or rolled-back transaction cannot safely continue
            // as autocommit while the editor still shows manual commit.
            session.lost = was_open && !transaction;
            let message = execution.error.ok_or_else(invalid)?.message;
            let token = &self.client.token;
            return Err(plain_error(if token.is_empty() {
                message
            } else {
                message.replace(token, "[redacted]")
            }));
        }
        let response = execution.ok()?;
        if response.kind != "execute" {
            return Err(invalid());
        }
        let mut result = response.result.ok_or_else(invalid)?.render(fetch)?;
        session.lost = false;
        result.transaction_open = Some(transaction);
        result.elapsed = start.elapsed();
        Ok(result)
    }
}

impl Client {
    // No redirects or server-provided base_url can receive the bearer token.
    fn request(&self) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let request = self.agent.post(&self.endpoint);
        if self.token.is_empty() {
            request
        } else {
            request.header("Authorization", format!("Bearer {}", self.token))
        }
    }

    fn post(&self, body: &serde_json::Value) -> Result<Reply, DbError> {
        let mut response = self.request().send_json(body)
            .map_err(|_| error("No reply from libSQL over HTTPS. Check the connection, certificate and statement timeout. Verify any write before retrying."))?;
        if !response.status().is_success() {
            return Err(match response.status().as_u16() {
                401 | 403 => error("libSQL denied access. Check the database URL and auth token."),
                status => plain_error(format!(
                    "libSQL returned HTTP {status}. Verify any write before retrying."
                )),
            });
        }
        let bytes = response.body_mut().with_config().limit(32 * 1024 * 1024).read_to_vec()
            .map_err(|_| error("Could not read the libSQL response within the 32 MiB limit. Verify any write before retrying."))?;
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }

    fn close(&self, baton: &str) {
        // Autocommit already confirmed the outcome. A lost close reply
        // merely leaves the idle stream for the server to expire.
        let _ = self
            .request()
            .config()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .send_json(json!({"baton":baton,"requests":[{"type":"close"}]}));
    }
}

pub(super) fn cancel(cancel: &CancelToken) -> Result<(), DbError> {
    cancel.ask();
    Err(error(
        "libSQL cannot interrupt a statement already sent. Waiting for the server's reply.",
    ))
}

#[derive(Deserialize)]
struct Reply {
    baton: Option<String>,
    results: [Outcome; 2],
}

// Deserialize directly from JSON. An internally tagged enum would buffer
// its fields and lose RawValue's access to the original row slices.
#[derive(Deserialize)]
struct Outcome {
    #[serde(rename = "type")]
    kind: String,
    response: Option<Response>,
    error: Option<Failure>,
}

impl Outcome {
    fn ok(self) -> Result<Response, DbError> {
        if self.kind != "ok" || self.error.is_some() {
            return Err(invalid());
        }
        self.response.ok_or_else(invalid)
    }
}

#[derive(Deserialize)]
struct Failure {
    message: String,
}

#[derive(Deserialize)]
struct Response {
    #[serde(rename = "type")]
    kind: String,
    result: Option<Statement>,
    is_autocommit: Option<bool>,
}

#[derive(Deserialize)]
struct Statement {
    cols: Vec<Description>,
    rows: Vec<Box<RawValue>>,
    affected_row_count: u64,
}

#[derive(Deserialize)]
struct Description {
    name: Option<String>,
    decltype: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Cell {
    Null,
    Integer { value: String },
    Float { value: f64 },
    Text { value: String },
    Blob { base64: String },
}

impl Cell {
    fn render(self) -> Result<(&'static str, Option<String>), DbError> {
        Ok(match self {
            Self::Null => ("null", None),
            Self::Integer { value } => (
                "integer",
                Some(value.parse::<i64>().map_err(|_| invalid())?.to_string()),
            ),
            Self::Text { value } => ("text", Some(value)),
            Self::Float { value } => ("real", Some(render_real(value))),
            Self::Blob { base64 } => {
                let bytes = STANDARD_NO_PAD
                    .decode(&base64)
                    .or_else(|_| STANDARD.decode(base64))
                    .map_err(|_| invalid())?;
                ("blob", Some(format!("x'{}'", hex::encode_upper(bytes))))
            }
        })
    }
}

impl Statement {
    fn render(self, fetch: Fetch) -> Result<QueryResult, DbError> {
        let mut result = QueryResult {
            rows_affected: self.cols.is_empty().then_some(self.affected_row_count),
            columns: self
                .cols
                .into_iter()
                .map(|col| Column {
                    name: col.name.unwrap_or_default(),
                    data_type: col.decltype.filter(|name| !name.is_empty()),
                })
                .collect(),
            ..QueryResult::default()
        };
        if let Some(feed) = fetch.feed {
            feed.begin(result.columns.clone());
        }
        let typed = fetch.keeps_storage_classes();
        let mut builder = RowBuilder::default();
        let total = self.rows.len();
        for (index, raw) in self.rows.into_iter().enumerate() {
            if fetch.full(index, result.bytes, result.columns.len()) {
                result.capped_from = Some(total);
                break;
            }
            let values: Vec<Cell> = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
            if values.len() != result.columns.len() {
                return Err(invalid());
            }
            let mut types = Vec::new();
            for value in values {
                let (kind, cell) = value.render()?;
                if typed {
                    types.push(kind);
                }
                builder.push(cell.as_deref());
            }
            let row = builder.finish()?;
            if typed {
                result.cell_types.push(types);
            }
            result.bytes += row.text_len();
            if let Some(feed) = fetch.feed {
                feed.push(row);
            } else {
                result.rows.push(row);
            }
        }
        if let Some(feed) = fetch.feed
            && fetch.limit.is_some_and(|limit| total >= limit)
        {
            feed.fill();
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ConnectionConfig, Target, TokenScope};

    #[test]
    fn libsql_uses_a_scoped_token_and_never_opens_a_file() {
        let mut config = ConnectionConfig::from_url("libsql://DB.example.org:8443/").unwrap();
        assert_eq!(config.target(), Target::libsql());
        assert_eq!(config.target().driver_id(), None);
        assert!(!config.target().takes_startup_script());
        assert!(!config.target().edits_rows());
        assert!(!config.agent_reads_are_held());
        assert!(config.file().is_none());
        assert_eq!(config.endpoint(), "libsql://db.example.org:8443");
        assert_eq!(
            config.token_scope(),
            Some(TokenScope::Libsql(config.endpoint()))
        );
        *config.password_mut().unwrap() = "synthetic-token".into();
        assert!(!format!("{config:?}").contains("synthetic-token"));
        assert!(!config.listed_endpoint().contains("synthetic-token"));
        assert_eq!(config.with_statement_timeout(16).statement_timeout(), 16);
        assert!(matches!(
            ConnectionConfig::from_url("turso:///tmp/local.db"),
            Ok(ConnectionConfig::Turso { .. })
        ));
    }

    #[test]
    fn libsql_rejects_unencrypted_urls_and_embedded_credentials() {
        assert_eq!(
            LibsqlConfig::new("https://DB.example:443/", String::new(), 0)
                .unwrap()
                .url,
            "libsql://db.example"
        );
        for url in [
            "http://db.example",
            "libsql://",
            "libsql://db.example?authToken=secret",
            "libsql://db.example#secret",
            "libsql://user:secret@db.example",
            "libsql://db.example/path",
            "libsql://db.example/..",
            "libsql://db.example\\other",
            "libsql://db.example:0",
            "libsql://db.exam\nple",
        ] {
            let refusal = LibsqlConfig::new(url, String::new(), 0).unwrap_err();
            assert!(!refusal.contains("secret"));
        }
    }

    #[test]
    fn libsql_keeps_typed_values_and_counts_rows_past_the_limit() {
        let body = json!({
            "baton":null,
            "results":[
                {"type":"ok","response":{"type":"execute","result":{
                    "cols":[{"name":"n","decltype":"INTEGER"},{"name":"text"},{"name":"blob"},{"name":"real"},{"name":"nothing"}],
                    "rows":[
                        [{"type":"integer","value":"9223372036854775807"},{"type":"text","value":"🦀"},{"type":"blob","base64":"/w"},{"type":"float","value":1.5},{"type":"null"}],
                        [{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"},{"type":"null"}]
                    ],
                    "affected_row_count":0
                }}},
                {"type":"ok","response":{"type":"close"}}
            ]
        });
        let reply: Reply = serde_json::from_str(&body.to_string()).unwrap();
        let [execution, _] = reply.results;
        let result = execution
            .ok()
            .unwrap()
            .result
            .unwrap()
            .render(Fetch {
                limit: Some(1),
                ..Fetch::default()
            })
            .unwrap();
        assert_eq!(result.columns[0].data_type.as_deref(), Some("INTEGER"));
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.capped_from, Some(2));
        assert_eq!(
            result.cell_types,
            [["integer", "text", "blob", "real", "null"]]
        );
        let row = &result.rows[0];
        assert_eq!(row.get(0), Some("9223372036854775807"));
        assert_eq!(row.get(1), Some("🦀"));
        assert_eq!(row.get(2), Some("x'FF'"));
        assert_eq!(row.get(3), Some("1.5"));
        assert_eq!(row.get(4), None);
    }

    #[test]
    fn libsql_keeps_storage_classes_for_streamed_foreign_keys() {
        let body = json!({
            "cols":[{"name":"key"}],
            "rows":[
                [{"type":"integer","value":"7"}],
                [{"type":"text","value":"7"}],
                [{"type":"float","value":7.0}],
                [{"type":"blob","base64":"Nw=="}],
                [{"type":"text","value":"x'37'"}]
            ],
            "affected_row_count":0
        })
        .to_string();
        let render = |feed: &crate::db::Feed| {
            serde_json::from_str::<Statement>(&body)
                .unwrap()
                .render(Fetch {
                    feed: Some(feed),
                    ..Fetch::default()
                })
                .unwrap()
        };
        let feed = crate::db::Feed::default();
        let result = render(&feed);
        assert_eq!(
            result.cell_types,
            [["integer"], ["text"], ["real"], ["blob"], ["text"]]
        );
        let rows = feed.take().rows;
        assert_eq!(
            rows.iter()
                .map(|row| row.get(0).unwrap())
                .collect::<Vec<_>>(),
            ["7", "7", "7.0", "x'37'", "x'37'"]
        );
        assert!(render(&crate::db::Feed::bounded(6)).cell_types.is_empty());
    }

    #[test]
    fn libsql_rotates_the_transaction_baton_and_refuses_to_fall_back_to_autocommit() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let connection = Connection {
            client: Arc::new(Client {
                agent: ureq::Agent::config_builder()
                    .proxy(None)
                    .timeout_global(Some(Duration::from_secs(5)))
                    .build()
                    .into(),
                endpoint: format!("http://{}/v3/pipeline", listener.local_addr().unwrap()),
                token: "test-token".into(),
            }),
            session: Arc::default(),
        };
        let statement = "SELECT 42; -- preserve this comment";
        let server = std::thread::spawn(move || {
            for (sql, expected, next) in [
                ("BEGIN", None, Some("one")),
                (statement, Some("one"), Some("two")),
                ("COMMIT", Some("two"), None),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let headers: Vec<_> = reader
                    .by_ref()
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .map(|line| line.to_ascii_lowercase())
                    .collect();
                assert!(headers[0].starts_with("post /v3/pipeline "));
                assert!(
                    headers
                        .iter()
                        .any(|line| line == "authorization: bearer test-token")
                );
                let len = headers
                    .iter()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap();
                let mut bytes = vec![0; len.parse().unwrap()];
                reader.read_exact(&mut bytes).unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["baton"].as_str(), expected);
                assert_eq!(body["requests"][0]["stmt"]["sql"], sql);
                assert_eq!(body["requests"][1]["type"], "get_autocommit");
                let Some(next) = next else {
                    // Lose the COMMIT reply.
                    return;
                };
                let reply = json!({
                    "baton":next, "base_url":"https://elsewhere.invalid/",
                    "results":[
                        {"type":"ok","response":{"type":"execute","result":{"cols":[],"rows":[],"affected_row_count":0}}},
                        {"type":"ok","response":{"type":"get_autocommit","is_autocommit":false}}
                    ]
                }).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
        });
        let run = |sql| connection.query(sql, &CancelToken::default(), Fetch::default());
        assert_eq!(run("BEGIN").unwrap().transaction_open, Some(true));
        assert_eq!(
            connection
                .read(statement, &CancelToken::default())
                .unwrap()
                .transaction_open,
            Some(true)
        );
        assert!(run("COMMIT").is_err());
        server.join().unwrap();
        assert!(connection.is_lost());
        assert!(run("SELECT 1").unwrap_err().message.contains("Reconnect"));
        assert!(!connection.alongside().is_lost());
    }

    #[test]
    #[ignore = "needs DBDELVE_LIBSQL_URL and DBDELVE_LIBSQL_TOKEN"]
    fn live_libsql_catalog_and_query() {
        let config = LibsqlConfig::new(
            &std::env::var("DBDELVE_LIBSQL_URL").unwrap(),
            std::env::var("DBDELVE_LIBSQL_TOKEN").unwrap(),
            15,
        )
        .unwrap();
        let connection = Connection::open(config).unwrap();
        let result = connection
            .read("SELECT 42 AS answer", &CancelToken::default())
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("42"));
        let catalog = connection.schema().catalog().unwrap();
        if let Some((schema, table)) = catalog.schemas.iter().find_map(|schema| {
            schema
                .relations
                .first()
                .map(|table| (&schema.name, &table.name))
        }) {
            assert!(
                !connection
                    .schema()
                    .structure(schema, table)
                    .unwrap()
                    .columns
                    .is_empty()
            );
        }
    }
}
