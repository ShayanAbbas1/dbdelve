//! GoogleSQL on Spanner. The SDK owns sessions, stream assembly and transaction
//! retries. Only rendered values and DBDelve's own errors leave this module.

mod admin;
mod auth;

use std::collections::HashMap;
use std::error::Error as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use google_cloud_auth::credentials::anonymous;
use google_cloud_gax::error::rpc::Code;
use google_cloud_gax::retry_policy::NeverRetry;
use google_cloud_spanner::client::{DatabaseClient, Spanner};
use google_cloud_spanner::error::BatchUpdateError;
use google_cloud_spanner::model::{Type, TypeCode};
use google_cloud_spanner::result::ResultSet;
use google_cloud_spanner::transaction::{BasicTransactionRetryPolicy, BeginTransactionOption};
use google_cloud_spanner::value::Value;
use google_cloud_spanner::{Error, Result as SpannerResult};
use sqlparser::dialect::BigQueryDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use super::{
    CancelToken, Catalog, Column, Databases, DbError, EditTarget, Engine, Fetch, ForeignKey, Index,
    IndexKind, NamedDefinition, QueryResult, Row, Stopped, Structure, assemble_catalog,
    assemble_foreign_keys, assemble_structure, optional_cell, plain_error, required_cell,
    terminated,
};
use crate::sql::{Projected, located_prefix, table_read};

/// What a Cancel's error says, which is how `is_cancel` knows it.
pub(super) const CANCELLED: &str = "Cancelled.";

/// What it takes to reach one Spanner database.
///
/// Which credential signs the requests is said by which field is filled: an
/// emulator takes none, a key file signs as its service account, and with
/// neither the platform's application default credentials are used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpannerConfig {
    pub project: String,
    pub instance: String,
    pub database: String,
    /// Absolute path to a service account's JSON key, or blank for
    /// application default credentials. A path and not a secret, so it lives
    /// in the profile and the Keychain holds nothing for this engine.
    pub private_key: String,
    /// Only an explicit `grpc://host:port` opts into plaintext without credentials.
    pub emulator: String,
    /// Seconds to wait for the next row, or 0 for no bound.
    pub statement_timeout: u32,
}

impl SpannerConfig {
    /// What was being talked to, for an error or a title to name.
    pub fn endpoint(&self) -> String {
        let path = format!("{}/{}/{}", self.project, self.instance, self.database);
        match self.emulator.trim() {
            "" => path,
            emulator => format!("{path} on {emulator}"),
        }
    }

    pub(super) fn identify(&self, found: &mut super::Identifying) {
        found.name(&self.endpoint());
        found.name(self.project.trim());
        found.name(self.instance.trim());
        found.name(self.database.trim());
        found.path(self.private_key.trim());
        let endpoint = self.emulator.trim();
        found.name(endpoint);
        if endpoint.is_empty() && self.private_key.trim().is_empty() {
            if let Some(path) = auth::adc_path() {
                found.name(&path.to_string_lossy());
            }
        } else if let Ok(server) = endpoint
            .trim_start_matches("grpc://")
            .trim_end_matches('/')
            .parse::<tonic::codegen::http::uri::Authority>()
        {
            found.name(server.host().trim_matches(['[', ']']));
            if let Some(port) = server.port() {
                found.name(port.as_str());
            }
        }
    }

    /// `projects/{p}/instances/{i}`, what the databases are listed under.
    fn instance_path(&self) -> String {
        format!(
            "projects/{}/instances/{}",
            self.project.trim(),
            self.instance.trim()
        )
    }

    fn database_path(&self) -> String {
        format!(
            "{}/databases/{}",
            self.instance_path(),
            self.database.trim()
        )
    }
}

/// A literal for a value bound for a column of `data_type`, where GoogleSQL
/// will not convert a string: it converts a string literal to `DATE` and
/// `TIMESTAMP` and nothing else, so `id = '1'` is refused for an `INT64`.
/// A number goes out bare for the numeric types and `true`/`false` for
/// `BOOL`, and only when the value is exactly such a literal; anything else
/// falls back to a quoted string and the server's own refusal.
pub(super) fn typed_literal(value: &str, data_type: &str) -> Option<String> {
    let name = data_type
        .split('(')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    let decimal = digits(whole) && fraction.is_none_or(digits);
    let exact = match name.as_str() {
        "INT64" => digits(unsigned) && value.parse::<i64>().is_ok(),
        "NUMERIC" => decimal,
        "FLOAT64" | "FLOAT32" => {
            let mantissa = unsigned.split(['e', 'E']).next().unwrap_or_default();
            // `1.` would parse, and the gate's bare number has digits after a point.
            mantissa
                .split_once('.')
                .map_or(digits(mantissa), |(whole, fraction)| {
                    digits(whole) && digits(fraction)
                })
                && value.parse::<f64>().is_ok_and(f64::is_finite)
        }
        "BOOL" => value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false"),
        _ => false,
    };
    // The pinned SQL grammar only accepts lowercase `e` in float exponents.
    exact.then(|| value.to_ascii_lowercase())
}

/// Only for exported values. The edit gate does not accept function calls.
pub(super) fn fetched_literal(value: &str, data_type: &str) -> Option<String> {
    let quoted = || Engine::Spanner.quote_literal(value);
    match data_type {
        "BYTES" => Some(format!("FROM_BASE64({})", quoted())),
        "JSON" => Some(format!("JSON {}", quoted())),
        "FLOAT32" | "FLOAT64" if matches!(value, "NaN" | "Infinity" | "-Infinity") => {
            Some(format!("CAST({} AS {data_type})", quoted()))
        }
        _ => {
            let element = data_type.strip_prefix("ARRAY<")?.strip_suffix('>')?;
            // Only a scalar type name may go into SQL verbatim.
            if !element
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return None;
            }
            // Keep NUMERIC digits intact instead of parsing them through f64.
            let items: Vec<&serde_json::value::RawValue> = serde_json::from_str(value).ok()?;
            let mut literals = Vec::with_capacity(items.len());
            for item in items {
                let raw = item.get();
                literals.push(match raw {
                    "null" => "NULL".into(),
                    _ if raw.starts_with('"') => {
                        let text: String = serde_json::from_str(raw).ok()?;
                        fetched_literal(&text, element)
                            .unwrap_or_else(|| Engine::Spanner.quote_literal(&text))
                    }
                    _ => typed_literal(raw, element)?,
                });
            }
            Some(format!("{data_type}[{}]", literals.join(", ")))
        }
    }
}

const SERVICE: &str = "https://spanner.googleapis.com";
const INTERNAL: Duration = Duration::from_secs(120);

/// How many times a write the server aborted is run again, whole.
const ABORTED_TRIES: u32 = 5;

/// Which of Spanner's APIs carries a statement, by its first keyword after
/// comments and a leading `@{…}` hint, as Google's own clients choose.
///
/// Transport, not a gate: a write sent as a read is refused by the read-only
/// transaction it lands in, and nothing that opens with a write keyword is a
/// read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Read,
    Write,
    Ddl,
}

struct Statement<'a> {
    sql: &'a str,
    route: Route,
    returning: bool,
}

fn keyword(token: &Token) -> Keyword {
    match token {
        Token::Word(w) => w.keyword,
        _ => Keyword::NoKeyword,
    }
}

/// The DDL endpoint rejects a trailing semicolon. Slice at the actual
/// separators so comments and error positions stay with the submitted SQL.
fn statements(sql: &str) -> Vec<Statement<'_>> {
    use Keyword::{ALTER, ANALYZE, CREATE, DELETE, DROP, GRANT, INSERT, RENAME, REVOKE, UPDATE};

    let (mut tokens, whole) = located_prefix(&BigQueryDialect {}, sql);
    tokens.push((Token::EOF, sql.len()..sql.len()));
    let mut statements = Vec::new();
    let mut start = 0;
    for piece in tokens.split_inclusive(|(t, _)| *t == Token::SemiColon) {
        let ((end, span), part) = piece.split_last().unwrap();
        let text = sql[start..span.start].trim_end();
        let text = if start == 0 { text } else { text.trim_start() };
        start = span.end;

        let mut words = part
            .iter()
            .map(|(t, _)| t)
            .filter(|t| !matches!(t, Token::Whitespace(_)));
        let mut first = words.next();
        // Never infer a write from the prefix of a statement that failed to tokenize.
        if !whole && *end == Token::EOF {
            first = None;
        } else if first.is_none() {
            continue;
        } else if first == Some(&Token::AtSign)
            || matches!(first, Some(Token::Word(w)) if w.value.starts_with("@{"))
        {
            words.find(|t| **t == Token::RBrace);
            first = words.next();
        }
        let route = match first.map(keyword) {
            Some(INSERT | UPDATE | DELETE) => Route::Write,
            Some(CREATE | ALTER | DROP | GRANT | REVOKE | RENAME | ANALYZE) => Route::Ddl,
            _ => Route::Read,
        };
        let returning = route == Route::Write && words.any(|t| keyword(t) == Keyword::RETURN);
        statements.push(Statement {
            sql: text,
            route,
            returning,
        });
    }
    statements
}

pub(super) fn changes_schema(sql: &str) -> bool {
    statements(sql).iter().any(|s| s.route == Route::Ddl)
}

/// Moves an error's byte offset from `statement` back into `origin`, of which
/// `statement` is a subslice.
fn shift_position(mut error: DbError, origin: &str, statement: &str) -> DbError {
    if let Some(at) = &mut error.position {
        *at += statement.as_ptr() as usize - origin.as_ptr() as usize;
    }
    error
}

const UNKNOWN_COMMIT: &str = "The write may or may not have been saved.";
/// The byte offset a message's `[at line:column]` names in `sql`.
fn position(message: &str, sql: &str) -> Option<usize> {
    let at = message.rfind("[at ")?;
    let (line, column) = message[at + 4..].split_once(']')?.0.split_once(':')?;
    offset(sql, line.parse().ok()?, column.parse().ok()?)
}

/// The byte offset in `sql` of a line and a column of chars, both from 1.
fn offset(sql: &str, line: u64, column: u64) -> Option<usize> {
    let (line, column) = (usize::try_from(line).ok()?, usize::try_from(column).ok()?);
    let start = sql
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum::<usize>();
    let offset = sql[start..]
        .char_indices()
        .nth(column.checked_sub(1)?)
        .map_or(sql.len() - start, |(offset, _)| offset);
    Some(start + offset)
}

fn failure(error: impl std::fmt::Display) -> DbError {
    plain_error(error.to_string())
}

fn sdk_error(error: &Error, sql: Option<&str>) -> DbError {
    let message = if let Some(status) = error.status()
        && !status.message.is_empty()
    {
        status.message.clone()
    } else if let Some(local) = error
        .source()
        .and_then(|source| source.downcast_ref::<DbError>())
    {
        local.message.clone()
    } else {
        error.to_string()
    };
    DbError {
        position: sql.and_then(|sql| position(&message, sql)),
        message,
    }
}

fn commit_error(error: &Error) -> DbError {
    let mut result = sdk_error(error, None);
    if matches!(
        error.status().map(|s| s.code),
        None | Some(
            Code::Unknown
                | Code::DeadlineExceeded
                | Code::Cancelled
                | Code::Internal
                | Code::Unavailable
        )
    ) {
        // Keep the warning even when the agent clips a long server message.
        result.message = format!("{UNKNOWN_COMMIT} {}", result.message);
        if error.is_io() {
            return super::lost_reply(&result.message);
        }
    }
    result
}

fn type_name(kind: &Type) -> String {
    match kind.code {
        TypeCode::Array => format!(
            "ARRAY<{}>",
            kind.array_element_type
                .as_deref()
                .map(type_name)
                .unwrap_or_default()
        ),
        TypeCode::Struct => {
            let fields = kind
                .struct_type
                .iter()
                .flat_map(|s| &s.fields)
                .map(|field| {
                    let name = field.r#type.as_deref().map(type_name).unwrap_or_default();
                    if field.name.is_empty() {
                        name
                    } else {
                        format!("{} {name}", field.name)
                    }
                })
                .collect::<Vec<_>>();
            format!("STRUCT<{}>", fields.join(", "))
        }
        _ => kind.code.name().unwrap_or_default().to_string(),
    }
}

// INT64 and NUMERIC come across as strings. Keep their digits even inside
// an array or struct, where other strings must be JSON quoted.
fn render(value: &Value, kind: &Type, nested: bool) -> String {
    if let Some(text) = value.as_str() {
        return if nested && !matches!(kind.code, TypeCode::Int64 | TypeCode::Numeric) {
            serde_json::Value::from(text).to_string()
        } else {
            text.to_string()
        };
    }
    if let Some(items) = value.as_list() {
        if let Some(s) = &kind.struct_type {
            let pairs = items
                .iter()
                .zip(&s.fields)
                .enumerate()
                .map(|(i, (item, field))| {
                    let name = if field.name.is_empty() {
                        format!("_{}", i + 1)
                    } else {
                        field.name.clone()
                    };
                    format!(
                        "{}: {}",
                        serde_json::Value::from(name),
                        render(item, field.r#type.as_deref().unwrap_or(kind), true)
                    )
                })
                .collect::<Vec<_>>();
            return format!("{{{}}}", pairs.join(", "));
        }
        let element = kind.array_element_type.as_deref().unwrap_or(kind);
        let values = items
            .iter()
            .map(|item| render(item, element, true))
            .collect::<Vec<_>>();
        return format!("[{}]", values.join(", "));
    }
    if let Some(f) = value.as_f64() {
        return if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
            (f as i64).to_string()
        } else {
            serde_json::Value::from(f).to_string()
        };
    }
    value
        .as_bool()
        .map_or_else(|| "null".into(), |b| b.to_string())
}

struct Run {
    cancel: CancellationToken,
    timeout: Option<Duration>,
}

impl Run {
    fn new(cancel: &CancelToken, seconds: u32) -> Self {
        let mut token = cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
        let cancel = token.spanner.get_or_insert_default().clone();
        if token.asked {
            cancel.cancel();
        }
        Self {
            cancel,
            timeout: (seconds != 0).then(|| Duration::from_secs(seconds.into())),
        }
    }

    async fn wait<T>(&self, work: impl Future<Output = T>) -> SpannerResult<T> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Error::deser(plain_error(CANCELLED.into()))),
            result = async {
                match self.timeout {
                    Some(limit) => tokio::time::timeout(limit, work).await.map_err(|_| Error::timeout(plain_error(format!(
                        "Spanner sent nothing for {} seconds; the statement was stopped.", limit.as_secs()
                    )))),
                    None => Ok(work.await),
                }
            } => result,
        }
    }

    async fn write(
        &self,
        db: &DatabaseClient,
        origin: &str,
        statements: &[Statement<'_>],
        fetch: Fetch<'_>,
    ) -> Result<QueryResult, DbError> {
        // Batch DML returns counts only. Statements returning rows need a
        // streaming query in the same transaction, even in a batch.
        let batch = statements.len() > 1 && !statements.iter().any(|s| s.returning);
        let mut current = None;
        let mut committing = false;
        let outcome = db
            .read_write_transaction()
            // Omni returns different transaction metadata on subsequent
            // DML streams. Start explicitly so the SDK pins the original ID.
            .set_begin_transaction_option(if !batch && statements.len() > 1 {
                BeginTransactionOption::ExplicitBegin
            } else {
                BeginTransactionOption::InlineBegin
            })
            .with_retry_policy(BasicTransactionRetryPolicy::new().with_max_attempts(ABORTED_TRIES))
            .with_commit_retry_policy(NeverRetry)
            .with_commit_attempt_timeout(INTERNAL)
            .with_rollback_attempt_timeout(INTERNAL)
            .build()
            .run(async |tx| {
                committing = false;
                current = None;
                let mut result = QueryResult::default();
                if batch {
                    let counts = self
                        .wait(tx.execute_batch_update(
                            statements.iter().map(|s| s.sql).collect::<Vec<_>>(),
                        ))
                        .await??;
                    if counts.len() != statements.len() {
                        return Err(Error::deser(plain_error(
                            "Spanner ran only part of the batch.".into(),
                        )));
                    }
                    result.rows_affected = counts.into_iter().map(|n| u64::try_from(n).ok()).sum();
                } else {
                    let mut total = 0;
                    for (i, statement) in statements.iter().enumerate() {
                        current = Some(i);
                        let started = Instant::now();
                        let stream = self.wait(tx.execute_query(statement.sql)).await??;
                        // An aborted attempt can run again. Publish its rows only after commit.
                        let limit = if i + 1 == statements.len() {
                            fetch.limit
                        } else {
                            Some(0)
                        };
                        result = self
                            .rows(
                                stream,
                                started,
                                Fetch {
                                    limit,
                                    ..Fetch::default()
                                },
                            )
                            .await?;
                        total += result.rows_affected.unwrap_or_default();
                    }
                    result.rows_affected = Some(total);
                }
                // From here on keep waiting for the commit, even on Cancel.
                if self.cancel.is_cancelled() {
                    return Err(Error::deser(plain_error(CANCELLED.into())));
                }
                committing = true;
                Ok(result)
            })
            .await
            .map_err(|error| {
                if committing {
                    return commit_error(&error);
                }
                let index = BatchUpdateError::extract(&error)
                    .map(|e| e.update_counts.len())
                    .or(current);
                let Some(i) = index.filter(|&i| i < statements.len()) else {
                    return sdk_error(&error, None);
                };
                let sql = statements[i].sql;
                let mut error = shift_position(sdk_error(&error, Some(sql)), origin, sql);
                if statements.len() > 1 && error.message != CANCELLED {
                    error.message = format!(
                        "Statement {} of {} failed, and none of the batch was applied: {}",
                        i + 1,
                        statements.len(),
                        error.message
                    );
                }
                error
            })?;
        if outcome.commit_timestamp().is_none() {
            return Err(plain_error(format!(
                "Spanner's commit answer carried no commit timestamp. {UNKNOWN_COMMIT}"
            )));
        }
        let mut result = outcome.into_inner();
        result.elapsed = Duration::ZERO;
        if let Some(feed) = fetch.feed {
            feed.begin(result.columns.clone());
            for row in result.rows.drain(..) {
                feed.push(row);
            }
            if result.capped_from.is_some() {
                feed.fill();
            }
        }
        Ok(result)
    }

    async fn rows(
        &self,
        mut stream: ResultSet,
        started: Instant,
        fetch: Fetch<'_>,
    ) -> SpannerResult<QueryResult> {
        let metadata = stream.metadata();
        let kinds: Vec<Type> = metadata
            .column_types()
            .iter()
            .cloned()
            .map(Into::into)
            .collect();
        let columns = metadata
            .column_names()
            .iter()
            .zip(&kinds)
            .map(|(name, kind)| Column {
                name: name.clone(),
                data_type: Some(type_name(kind)),
            })
            .collect();
        let mut result = QueryResult {
            columns,
            ..QueryResult::default()
        };
        if let Some(feed) = fetch.feed {
            feed.begin(result.columns.clone());
        }
        let mut returned = 0;
        let mut filled = None;
        while let Some(row) = self.wait(stream.next()).await? {
            let row = row?;
            returned += 1;
            if fetch.limit.is_some_and(|limit| returned > limit) {
                if fetch.reads_only {
                    result.stopped = Some(Stopped::AtLimit);
                    break;
                }
                result.capped_from = Some(returned);
                continue;
            }
            let row = Row::new(
                row.raw_values()
                    .iter()
                    .zip(&kinds)
                    .map(|(value, kind)| (!value.is_null()).then(|| render(value, kind, false))),
            )
            .map_err(Error::deser)?;
            if fetch.limit == Some(returned) {
                filled = Some(started.elapsed());
                if let Some(feed) = fetch.feed {
                    feed.fill();
                }
            }
            result.bytes += row.text_len();
            match fetch.feed {
                Some(feed) => feed.push(row),
                None => result.rows.push(row),
            }
        }
        if result.stopped.is_some() || result.capped_from.is_some() {
            result.elapsed = filled.unwrap_or_else(|| started.elapsed());
        }
        result.rows_affected = stream.update_count().and_then(|n| n.try_into().ok());
        Ok(result)
    }
}

fn emulator_base(raw: &str) -> Result<Option<String>, DbError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let Some(authority) = raw.strip_prefix("grpc://").map(|s| s.trim_end_matches('/')) else {
        return Err(plain_error("Use grpc://host:port with the emulator's gRPC port. REST endpoints are no longer supported. Leave Endpoint blank for Google Cloud.".into()));
    };
    let valid = authority
        .parse::<tonic::codegen::http::uri::Authority>()
        .is_ok_and(|a| {
            !a.host().is_empty()
                && !a.as_str().contains('@')
                && a.port_u16().is_some_and(|p| p != 0)
        });
    if !valid {
        return Err(plain_error(
            "The Spanner endpoint must be grpc://host:port.".into(),
        ));
    }
    Ok(Some(format!("http://{authority}")))
}

#[derive(Clone)]
pub struct Connection {
    config: Arc<SpannerConfig>,
    client: Arc<Spanner>,
    db: Arc<DatabaseClient>,
    admin: Arc<admin::Admin>,
    read_only: Arc<AtomicBool>,
    writes: Arc<tokio::sync::Mutex<()>>,
    runtime: Arc<Runtime>,
}

impl Connection {
    pub fn open(config: &SpannerConfig) -> Result<Self, DbError> {
        for (label, value) in [
            ("project", &config.project),
            ("instance", &config.instance),
            ("database", &config.database),
        ] {
            if value.trim().is_empty() {
                return Err(plain_error(format!("A Spanner profile needs a {label}.")));
            }
        }

        let _ = rustls::crypto::ring::default_provider().install_default();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("dbdelve-spanner")
            .build()
            .map_err(failure)?;
        let (client, db, admin) = runtime.block_on(async {
            let (endpoint, credentials) = match emulator_base(&config.emulator)? {
                None => (SERVICE.to_string(), auth::credential(&config.private_key)?),
                Some(endpoint) => (endpoint, anonymous::Builder::new().build()),
            };
            let client = Spanner::builder()
                .with_endpoint(&endpoint)
                .with_credentials(credentials.clone())
                .build()
                .await
                .map_err(failure)?;
            let db = client
                .database_client(config.database_path())
                .build()
                .await
                .map_err(failure)?;
            let admin = admin::Admin::new(endpoint, credentials)?;
            Ok::<_, DbError>((client, db, admin))
        })?;
        let connection = Self {
            config: Arc::new(config.clone()),
            client: Arc::new(client),
            db: Arc::new(db),
            admin: Arc::new(admin),
            runtime: Arc::new(runtime),
            read_only: Arc::default(),
            writes: Arc::default(),
        };
        // Connecting is the connection test: the credential, the database
        // and the session, in one read that also says which dialect it is.
        let dialect = connection.internal_query(DIALECT_SQL, None)?;
        if dialect.rows.first().and_then(|row| row.get(0)) == Some("POSTGRESQL") {
            return Err(plain_error(format!(
                "{} is a PostgreSQL-dialect database, which DBDelve does not speak to yet: it \
                 reads GoogleSQL databases only.",
                connection.config.database
            )));
        }
        Ok(connection)
    }

    pub(super) fn on_database(&self, database: &str) -> Result<Self, DbError> {
        let config = SpannerConfig {
            database: database.to_string(),
            ..(*self.config).clone()
        };
        let db = self
            .runtime
            .block_on(self.client.database_client(config.database_path()).build())
            .map_err(failure)?;
        Ok(Self {
            config: Arc::new(config),
            db: Arc::new(db),
            writes: Arc::default(),
            ..self.apart()
        })
    }

    /// A handle with its own Read-only hold, so an export's `set_read_only`
    /// never flips the live connection.
    pub(super) fn apart(&self) -> Self {
        Self {
            read_only: Arc::new(AtomicBool::new(self.read_only.load(Ordering::SeqCst))),
            ..self.clone()
        }
    }

    pub fn set_read_only(&self, read_only: bool) -> Result<(), DbError> {
        self.read_only.store(read_only, Ordering::SeqCst);
        Ok(())
    }

    /// Stop the requests running under `cancel`: a read ends where it is, a
    /// write is rolled back before its commit, and a schema change is asked
    /// to cancel.
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        let mut token = cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
        token.asked = true;
        if let Some(cancel) = &token.spanner {
            cancel.cancel();
        }
        Ok(())
    }

    /// Run a submission as typed, each statement by the API its first
    /// keyword picks, keeping what `fetch` asks for of the last's rows.
    pub fn query(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let _held = fetch.hold()?;
        let run = Run::new(cancel, self.config.statement_timeout);
        self.runtime.block_on(self.submit(sql, &run, fetch))
    }

    // An agent can withdraw a metadata read even during an admin RPC or
    // between pages. Dropping the future stops just that request.
    fn metadata<T>(
        &self,
        cancel: Option<&CancelToken>,
        request: impl Future<Output = Result<T, DbError>>,
    ) -> Result<T, DbError> {
        let Some(cancel) = cancel else {
            return self.runtime.block_on(request);
        };
        let run = Run::new(cancel, self.config.statement_timeout);
        self.runtime
            .block_on(run.wait(request))
            .map_err(|e| sdk_error(&e, None))?
    }

    fn internal_query(
        &self,
        sql: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<QueryResult, DbError> {
        let run = Run {
            cancel: CancellationToken::new(),
            timeout: Some(INTERNAL),
        };
        self.metadata(cancel, self.read(sql, &run, Fetch::default()))
    }

    async fn submit(&self, sql: &str, run: &Run, fetch: Fetch<'_>) -> Result<QueryResult, DbError> {
        let started = Instant::now();
        let statements = statements(sql);
        let Some(first) = statements.first() else {
            return Ok(QueryResult::default());
        };
        // Held on the server: every statement goes in a read-only
        // transaction, which takes no DML, and the DDL endpoint, which no
        // transaction holds, is not reached at all.
        let read_only = self.read_only.load(Ordering::SeqCst);
        if read_only {
            if statements.iter().any(|s| s.route == Route::Ddl) {
                return Err(plain_error(
                    "Read-only keeps this connection to reads, and a schema change is not \
                     one: Spanner runs it outside any transaction a read could hold."
                        .into(),
                ));
            }
        } else if statements.iter().any(|s| s.route != first.route) {
            return Err(plain_error(
                "Spanner runs reads, writes and schema changes through different calls, so a \
                 submission mixing them is refused. Run each kind on its own."
                    .into(),
            ));
        }
        let mut result = match first.route {
            Route::Write if !read_only => {
                let _guard = run
                    .wait(self.writes.lock())
                    .await
                    .map_err(|e| sdk_error(&e, None))?;
                run.write(&self.db, sql, &statements, fetch).await?
            }
            Route::Ddl if !read_only => {
                self.admin
                    .schema_change(&self.config.database_path(), sql, &statements, run)
                    .await?
            }
            _ => {
                let (last, earlier) = statements.split_last().expect("one at least");
                let discard = Fetch {
                    limit: Some(0),
                    ..Fetch::default()
                };
                for statement in earlier {
                    self.read(statement.sql, run, discard)
                        .await
                        .map_err(|error| shift_position(error, sql, statement.sql))?;
                }
                let mut result = self
                    .read(last.sql, run, fetch)
                    .await
                    .map_err(|error| shift_position(error, sql, last.sql))?;
                if earlier.is_empty() && !result.columns.is_empty() {
                    (result.edit, result.read_only_reason) =
                        self.edit_target(last.sql, &result.columns, run).await;
                }
                result
            }
        };
        if result.elapsed.is_zero() {
            result.elapsed = started.elapsed();
        }
        Ok(result)
    }

    async fn read(&self, sql: &str, run: &Run, fetch: Fetch<'_>) -> Result<QueryResult, DbError> {
        let read = self.db.single_use().build();
        async {
            let started = Instant::now();
            let stream = run.wait(read.execute_query(sql)).await??;
            run.rows(stream, started, fetch).await
        }
        .await
        .map_err(|error| sdk_error(&error, Some(sql)))
    }

    pub fn catalog(&self, cancel: Option<&CancelToken>) -> Result<Catalog, DbError> {
        assemble_catalog(
            self.internal_query(RELATIONS_SQL, cancel)?,
            QueryResult::default(),
        )
    }

    pub fn databases(&self, cancel: Option<&CancelToken>) -> Result<Databases, DbError> {
        let names = self.metadata(cancel, self.admin.databases(&self.config.instance_path()))?;
        Ok(Databases {
            names,
            current: Some(self.config.database.trim().to_string()),
            left_out: 0,
        })
    }

    pub fn structure(
        &self,
        schema: &str,
        relation: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Structure, DbError> {
        let query = |template| {
            self.internal_query(
                &super::structure_sql(Engine::Spanner, template, schema, relation),
                cancel,
            )
        };
        let columns = query(COLUMNS_SQL)?;
        let indexes = query(INDEX_COLUMNS_SQL)?;
        let foreign = query(FOREIGN_KEYS_SQL)?;
        let mut structure =
            assemble_structure(columns, QueryResult::default(), QueryResult::default())?;
        structure.foreign_keys = assemble_foreign_keys(&foreign)?;

        let name = |name: &str| Engine::Spanner.quote_identifier_if_needed(name);
        // Both queries order by object and then by column position. The first
        // field is the object name, including for composite keys.
        for parts in indexes.rows.chunk_by(|a, b| a.get(0) == b.get(0)) {
            let field = |key| required_cell(&indexes, &parts[0], key);
            let index = field("index_name")?;
            let kind = match (field("index_type")?, field("is_unique")?) {
                ("PRIMARY_KEY", _) => IndexKind::Primary,
                (_, "true") => IndexKind::Unique,
                _ => IndexKind::Plain,
            };
            // STORING columns have no key position.
            let columns: Vec<String> = parts
                .iter()
                .filter(|row| optional_cell(&indexes, row, "ordinal_position").is_some())
                .map(|row| required_cell(&indexes, row, "column_name").map(str::to_owned))
                .collect::<Result<_, _>>()?;
            let definition = match kind {
                // Unquoted so `Structure::row_key` matches exact catalog column names.
                IndexKind::Primary => format!("PRIMARY KEY ({})", columns.join(", ")),
                _ => format!(
                    "CREATE {}INDEX {} ON {} ({})",
                    if kind == IndexKind::Unique {
                        "UNIQUE "
                    } else {
                        ""
                    },
                    name(index),
                    Engine::Spanner.qualified(schema, relation),
                    columns
                        .iter()
                        .map(|column| name(column))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            if kind == IndexKind::Primary {
                structure.constraints.push(NamedDefinition {
                    name: index.to_owned(),
                    definition: definition.clone(),
                });
            }
            structure.indexes.push(Index {
                name: index.to_owned(),
                kind,
                columns,
                predicate: None,
                definition,
            });
        }
        let mut remaining = structure.foreign_keys.as_slice();
        for parts in foreign.rows.chunk_by(|a, b| a.get(0) == b.get(0)) {
            let (columns, rest) = remaining.split_at(parts.len());
            remaining = rest;
            let list = |pick: fn(&ForeignKey) -> &str| {
                columns
                    .iter()
                    .map(|key| name(pick(key)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            structure.constraints.push(NamedDefinition {
                name: required_cell(&foreign, &parts[0], "constraint_name")?.to_owned(),
                definition: format!(
                    "FOREIGN KEY ({}) REFERENCES {} ({})",
                    list(|key| &key.column),
                    Engine::Spanner
                        .qualified(&columns[0].referenced_schema, &columns[0].referenced_table),
                    list(|key| &key.referenced_column)
                ),
            });
        }
        Ok(structure)
    }

    /// Whether a read's rows can be written back, or why not. A result names
    /// no source table, so the statement has to read one table's own rows
    /// (`sql::table_read`), found in the catalog the way Spanner resolves a
    /// name, case-blind. Every primary key column must be writable.
    async fn edit_target(
        &self,
        sql: &str,
        columns: &[Column],
        run: &Run,
    ) -> (Option<EditTarget>, Option<String>) {
        let Some(read) = table_read(Engine::Spanner, sql) else {
            return (None, None);
        };
        let (schema, table) = match read.table.as_slice() {
            [table] => ("", table.as_str()),
            [schema, table] => (schema.as_str(), table.as_str()),
            _ => return (None, None),
        };
        let literal = |value: &str| Engine::Spanner.quote_literal(value);
        let query = format!(
            "SELECT t.TABLE_SCHEMA, t.TABLE_NAME, c.COLUMN_NAME, c.SPANNER_TYPE, \
             c.IS_GENERATED, k.ORDINAL_POSITION, c.IS_HIDDEN \
             FROM INFORMATION_SCHEMA.TABLES AS t \
             JOIN INFORMATION_SCHEMA.COLUMNS AS c \
               ON c.TABLE_SCHEMA = t.TABLE_SCHEMA AND c.TABLE_NAME = t.TABLE_NAME \
             LEFT JOIN INFORMATION_SCHEMA.INDEX_COLUMNS AS k \
               ON k.TABLE_SCHEMA = c.TABLE_SCHEMA AND k.TABLE_NAME = c.TABLE_NAME \
              AND k.COLUMN_NAME = c.COLUMN_NAME AND k.INDEX_TYPE = 'PRIMARY_KEY' \
              AND k.ORDINAL_POSITION IS NOT NULL \
             WHERE t.TABLE_TYPE = 'BASE TABLE' \
               AND LOWER(t.TABLE_SCHEMA) = LOWER({}) \
               AND LOWER(t.TABLE_NAME) = LOWER({}) \
             ORDER BY c.ORDINAL_POSITION",
            literal(schema),
            literal(table)
        );
        let Ok(described) = self.read(&query, run, Fetch::default()).await else {
            return (None, None);
        };
        Self::target(read.columns, columns, described)
    }

    fn target(
        projection: Vec<Projected>,
        columns: &[Column],
        described: QueryResult,
    ) -> (Option<EditTarget>, Option<String>) {
        let Some(first) = described.rows.first() else {
            return (None, None);
        };
        let (Some(schema), Some(table)) = (first.get(0), first.get(1)) else {
            return (None, None);
        };
        let (schema, table) = (schema.to_string(), table.to_string());
        if described
            .rows
            .iter()
            .any(|row| row.get(0) != Some(schema.as_str()) || row.get(1) != Some(table.as_str()))
        {
            return (None, None);
        }
        let rows = &described.rows;
        let name = |i: usize| rows[i].get(2).unwrap_or_default();
        let kind = |i: usize| rows[i].get(3).unwrap_or_default();
        let is_generated = |i: usize| rows[i].get(4) == Some("ALWAYS");
        let mut by_name = None;
        let mut origins = Vec::with_capacity(columns.len());
        for projected in projection {
            match projected {
                Projected::Every => origins.extend(
                    (0..rows.len())
                        .filter(|&i| {
                            !rows[i]
                                .get(6)
                                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
                        })
                        .map(Some),
                ),
                Projected::Column(written) => {
                    let index = by_name.get_or_insert_with(|| {
                        (0..rows.len())
                            .map(|i| (name(i).to_ascii_lowercase(), i))
                            .collect::<HashMap<_, _>>()
                    });
                    origins.push(index.get(&written.to_ascii_lowercase()).copied());
                }
                Projected::Computed => origins.push(None),
            }
        }
        if origins.len() != columns.len() {
            return (
                None,
                Some("The result columns do not match the table projection.".into()),
            );
        }
        let mut positions = vec![None; rows.len()];
        for (at, origin) in origins.iter().enumerate() {
            if let Some(i) = origin
                && positions[*i].replace(at).is_some()
            {
                return (None, None);
            }
        }
        let mut key: Vec<(i64, usize)> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| Some((row.get(5)?.parse().ok()?, i)))
            .collect();
        key.sort_by_key(|&(position, _)| position);
        if key.is_empty() {
            return (
                None,
                Some("The rows cannot be written back: this table has no key columns.".into()),
            );
        }
        let Some(keys) = key
            .iter()
            .map(|&(_, i)| positions[i])
            .collect::<Option<Vec<usize>>>()
        else {
            return (
                None,
                Some(format!(
                    "The rows cannot be written back: they are named by {}, which this \
                     statement does not read.",
                    key.iter()
                        .map(|&(_, i)| name(i))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            );
        };
        let unwritable: Vec<String> = key
            .iter()
            .filter(|&&(_, i)| !writable(kind(i)))
            .map(|&(_, i)| format!("{} ({})", name(i), kind(i)))
            .collect();
        if !unwritable.is_empty() {
            return (
                None,
                Some(format!(
                    "The rows cannot be written back: their key, {}, has no literal DBDelve \
                     writes.",
                    unwritable.join(", ")
                )),
            );
        }
        // The grid names a row only through `columns`, which holds what can be
        // set, so a key the server computes would leave every row unnamed.
        // shortcut: such a table stays read-only; editing it needs `EditTarget`
        // to carry key names apart from settable columns.
        let generated: Vec<&str> = key
            .iter()
            .filter(|&&(_, i)| is_generated(i))
            .map(|&(_, i)| name(i))
            .collect();
        if !generated.is_empty() {
            return (
                None,
                Some(format!(
                    "The rows cannot be written back: their key, {}, is generated, and \
                     DBDelve does not yet edit a row named by a generated column.",
                    generated.join(", ")
                )),
            );
        }
        // Generated columns are not written back; unwritable types such as
        // JSON, ARRAY and BYTES keep their column names for INSERT export and
        // are kept read-only in the grid by `Hooks::writes_back`.
        let columns = origins
            .into_iter()
            .map(|origin| {
                origin
                    .filter(|&i| !is_generated(i))
                    .map(|i| name(i).to_string())
            })
            .collect();
        (
            Some(EditTarget {
                schema,
                table,
                columns,
                keys,
                ..EditTarget::default()
            }),
            None,
        )
    }

    /// The relation's statements out of the database's own DDL, as the
    /// server keeps them: its `CREATE`, its indexes and any `ALTER`.
    pub fn ddl(
        &self,
        schema: &str,
        relation: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<String, DbError> {
        let statements = self.metadata(cancel, self.admin.ddl(&self.config.database_path()))?;
        relation_ddl(&statements, schema, relation)
    }
}

fn relation_ddl(statements: &[String], schema: &str, relation: &str) -> Result<String, DbError> {
    let name = match schema {
        "" => relation.to_string(),
        schema => format!("{schema}.{relation}"),
    };
    let statements: Vec<String> = statements
        .iter()
        .map(String::as_str)
        .filter(|statement| concerns(statement).is_some_and(|of| of.eq_ignore_ascii_case(&name)))
        .map(terminated)
        .collect();
    match statements.is_empty() {
        true => Err(plain_error(format!("{name} has no definition to show."))),
        false => Ok(statements.join("\n\n")),
    }
}

/// The relation a DDL statement creates, indexes or alters, its parts
/// joined with `.` and unquoted: `CREATE TABLE s.t (…)`, `CREATE UNIQUE
/// INDEX i ON t (…)`, `ALTER TABLE t …`, `CREATE OR REPLACE VIEW v …`.
fn concerns(statement: &str) -> Option<String> {
    let tokens = Tokenizer::new(&BigQueryDialect {}, statement)
        .tokenize()
        .ok()?;
    let mut tokens = tokens
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .peekable();
    let first = keyword(&tokens.next()?);
    let mut index = false;
    while let Some(token) = tokens.next() {
        let word = keyword(&token);
        let named = match (first, word) {
            (Keyword::CREATE | Keyword::ALTER, Keyword::TABLE | Keyword::VIEW) => !index,
            (Keyword::CREATE, Keyword::ON) => index,
            _ => false,
        };
        index |= word == Keyword::INDEX;
        if !named {
            continue;
        }
        let mut parts = Vec::new();
        while let Some(Token::Word(part)) = tokens.peek() {
            if matches!(part.keyword, Keyword::IF | Keyword::NOT | Keyword::EXISTS) {
                tokens.next();
                continue;
            }
            parts.push(part.value.clone());
            tokens.next();
            if tokens.next_if_eq(&Token::Period).is_none() {
                break;
            }
        }
        return Some(parts.join("."));
    }
    None
}

/// Whether an edit can write a value of `kind`: quoted, or bare where
/// `typed_literal` spells one and the gate admits it (`bare_literals`).
pub(super) fn writable(kind: &str) -> bool {
    let kind = kind.to_ascii_uppercase();
    ["STRING", "DATE", "TIMESTAMP"].iter().any(|name| {
        kind == *name
            || kind
                .strip_prefix(name)
                .is_some_and(|suffix| suffix.starts_with('('))
    }) || matches!(
        kind.as_str(),
        "INT64" | "NUMERIC" | "FLOAT64" | "FLOAT32" | "BOOL"
    )
}

/// Read first at connect: in either dialect, since unquoted names fold to
/// the view's in both.
const DIALECT_SQL: &str = "SELECT OPTION_VALUE FROM INFORMATION_SCHEMA.DATABASE_OPTIONS \
                           WHERE OPTION_NAME = 'database_dialect'";

/// The default schema's name is `''`, and its relations are written bare.
const RELATIONS_SQL: &str = "
SELECT
    TABLE_SCHEMA AS schema_name,
    TABLE_NAME AS relation_name,
    CASE TABLE_TYPE WHEN 'VIEW' THEN 'view' ELSE 'table' END AS relation_kind
FROM INFORMATION_SCHEMA.TABLES
WHERE TABLE_SCHEMA NOT IN ('INFORMATION_SCHEMA', 'SPANNER_SYS')
ORDER BY TABLE_SCHEMA, TABLE_NAME";

/// A generated and an identity column say so outside `COLUMN_DEFAULT`, so
/// they are spelled into the default's place the way the spec's markers
/// read them.
const COLUMNS_SQL: &str = "
SELECT
    COLUMN_NAME AS column_name,
    SPANNER_TYPE AS data_type,
    LOWER(IS_NULLABLE) AS nullable,
    CASE
        WHEN IS_GENERATED = 'ALWAYS' THEN
            CONCAT('AS (', GENERATION_EXPRESSION, ')', IF(IS_STORED = 'YES', ' STORED', ''))
        WHEN IS_IDENTITY = 'YES' THEN 'GENERATED BY DEFAULT AS IDENTITY'
        ELSE COALESCE(COLUMN_DEFAULT, '')
    END AS column_default
FROM INFORMATION_SCHEMA.COLUMNS
WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {relation}
ORDER BY ORDINAL_POSITION";

/// One row per column of each index, gathered in Rust: Spanner's
/// `STRING_AGG` takes no `ORDER BY`. A `STORING` column has a NULL position
/// and sorts first.
const INDEX_COLUMNS_SQL: &str = "
SELECT
    c.INDEX_NAME AS index_name,
    c.INDEX_TYPE AS index_type,
    CAST(i.IS_UNIQUE AS STRING) AS is_unique,
    c.COLUMN_NAME AS column_name,
    c.ORDINAL_POSITION AS ordinal_position
FROM INFORMATION_SCHEMA.INDEX_COLUMNS AS c
JOIN INFORMATION_SCHEMA.INDEXES AS i
  ON i.TABLE_SCHEMA = c.TABLE_SCHEMA AND i.TABLE_NAME = c.TABLE_NAME
 AND i.INDEX_NAME = c.INDEX_NAME
WHERE c.TABLE_SCHEMA = {schema} AND c.TABLE_NAME = {relation}
ORDER BY c.INDEX_TYPE DESC, c.INDEX_NAME, c.ORDINAL_POSITION";

const FOREIGN_KEYS_SQL: &str = "
SELECT
    k.CONSTRAINT_NAME AS constraint_name,
    k.COLUMN_NAME AS column_name,
    u.TABLE_SCHEMA AS referenced_schema,
    u.TABLE_NAME AS referenced_table,
    u.COLUMN_NAME AS referenced_column
FROM INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS AS r
JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE AS k
  ON k.CONSTRAINT_SCHEMA = r.CONSTRAINT_SCHEMA AND k.CONSTRAINT_NAME = r.CONSTRAINT_NAME
JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE AS u
  ON u.CONSTRAINT_SCHEMA = r.UNIQUE_CONSTRAINT_SCHEMA
 AND u.CONSTRAINT_NAME = r.UNIQUE_CONSTRAINT_NAME
 AND u.ORDINAL_POSITION = k.POSITION_IN_UNIQUE_CONSTRAINT
WHERE k.TABLE_SCHEMA = {schema} AND k.TABLE_NAME = {relation}
ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_goes_out_bare_only_for_a_numeric_type_and_only_when_it_is_one() {
        assert_eq!(typed_literal("42", "INT64").as_deref(), Some("42"));
        assert_eq!(typed_literal("-7", "INT64").as_deref(), Some("-7"));
        assert_eq!(typed_literal("1.5", "NUMERIC").as_deref(), Some("1.5"));
        assert_eq!(typed_literal("-1e-3", "FLOAT64").as_deref(), Some("-1e-3"));
        assert_eq!(typed_literal("1E5", "FLOAT64").as_deref(), Some("1e5"));
        assert_eq!(
            typed_literal("-2.5E-3", "FLOAT32").as_deref(),
            Some("-2.5e-3")
        );
        assert_eq!(typed_literal("2.5", "FLOAT32").as_deref(), Some("2.5"));
        assert_eq!(typed_literal("true", "BOOL").as_deref(), Some("true"));
        assert_eq!(typed_literal("TRUE", "BOOL").as_deref(), Some("true"));
        assert_eq!(typed_literal("FALSE", "BOOL").as_deref(), Some("false"));
        assert_eq!(typed_literal("FaLsE", "BOOL").as_deref(), Some("false"));
        // Past what INT64 holds, an expression, a sign the grammar reads as
        // an operator, and what no bare literal spells: quoted, and refused.
        for (value, data_type) in [
            ("9223372036854775808", "INT64"),
            ("1+1", "INT64"),
            ("+1", "INT64"),
            ("1.5", "INT64"),
            ("1e3", "NUMERIC"),
            ("NaN", "FLOAT64"),
            ("inf", "FLOAT64"),
            (".5", "FLOAT64"),
            ("true OR false", "BOOL"),
            ("42", "STRING(MAX)"),
            ("2026-11-15", "DATE"),
        ] {
            assert_eq!(
                typed_literal(value, data_type),
                None,
                "{value} as {data_type}"
            );
        }
    }

    #[test]
    fn only_an_explicit_grpc_endpoint_selects_plaintext() {
        assert_eq!(emulator_base(" ").unwrap(), None);
        for addr in [
            "host:9020",
            "http://host:9020",
            "https://host:9010",
            "grpcs://host:9010",
            "grpc://host",
            "grpc://user@host:1",
            "grpc://host:1/path",
            "grpc://:9010",
        ] {
            assert!(emulator_base(addr).is_err(), "{addr}");
        }
        assert_eq!(
            emulator_base(" grpc://[::1]:9010/ ").unwrap().as_deref(),
            Some("http://[::1]:9010")
        );
    }

    #[test]
    fn a_missing_commit_answer_is_not_an_abort() {
        use google_cloud_gax::error::rpc::Status;
        let error = |code| Error::service(Status::default().set_code(code).set_message("ABORTED"));
        assert!(
            commit_error(&error(Code::Unavailable))
                .message
                .contains(UNKNOWN_COMMIT)
        );
        let lost = commit_error(&Error::io("connection closed"));
        assert!(lost.message.contains(UNKNOWN_COMMIT));
        assert!(lost.lost_reply());
        assert!(!commit_error(&error(Code::Aborted)).lost_reply());
        assert!(
            !commit_error(&error(Code::Aborted))
                .message
                .contains(UNKNOWN_COMMIT)
        );
    }

    #[tokio::test]
    async fn a_batch_retries_a_confirmed_abort_but_never_an_ambiguous_commit() {
        use google_cloud_gax::{error::rpc::Status, options::RequestOptions, response::Response};
        use google_cloud_spanner::{model, stub};
        use std::sync::atomic::AtomicUsize;

        #[derive(Debug, Default)]
        struct Server {
            batches: AtomicUsize,
            commits: AtomicUsize,
        }

        impl stub::Spanner for Server {
            async fn create_session(
                &self,
                req: model::CreateSessionRequest,
                _: RequestOptions,
            ) -> SpannerResult<Response<model::Session>> {
                Ok(Response::from(
                    model::Session::default().set_name(format!("{}/sessions/s", req.database)),
                ))
            }

            async fn execute_batch_dml(
                &self,
                req: model::ExecuteBatchDmlRequest,
                _: RequestOptions,
            ) -> SpannerResult<Response<model::ExecuteBatchDmlResponse>> {
                let id = self.batches.fetch_add(1, Ordering::SeqCst);
                let tx = model::Transaction::default().set_id(id.to_string());
                let rows = model::ResultSet::default()
                    .set_stats(model::ResultSetStats::default().set_row_count_exact(1));
                assert_eq!(req.statements.len(), 2);
                Ok(Response::from(
                    model::ExecuteBatchDmlResponse::default().set_result_sets([
                        rows.clone()
                            .set_metadata(model::ResultSetMetadata::default().set_transaction(tx)),
                        rows,
                    ]),
                ))
            }

            async fn commit(
                &self,
                _: model::CommitRequest,
                _: RequestOptions,
            ) -> SpannerResult<Response<model::CommitResponse>> {
                let code = match self.commits.fetch_add(1, Ordering::SeqCst) {
                    0 => Code::Aborted,
                    _ => Code::Unavailable,
                };
                Err(Error::service(
                    Status::default().set_code(code).set_message("ABORTED"),
                ))
            }
        }

        let server = Arc::new(Server::default());
        let db = Spanner::from_stub::<Server>(server.clone())
            .database_client("projects/p/instances/i/databases/d")
            .build()
            .await
            .unwrap();
        let sql = "UPDATE t SET x = 1 WHERE id = 1; UPDATE t SET x = 2 WHERE id = 2";
        let run = Run::new(&CancelToken::default(), 0);
        let error = run
            .write(&db, sql, &statements(sql), Fetch::default())
            .await
            .unwrap_err();
        assert!(error.message.contains(UNKNOWN_COMMIT), "{error}");
        assert_eq!(server.batches.load(Ordering::SeqCst), 2);
        assert_eq!(server.commits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancel_and_timeout_interrupt_waits() {
        let run = Run {
            cancel: CancellationToken::new(),
            timeout: Some(Duration::ZERO),
        };
        let err = run.wait(std::future::pending::<()>()).await.unwrap_err();
        assert!(
            sdk_error(&err, None)
                .message
                .contains("Spanner sent nothing")
        );
        run.cancel.cancel();
        let err = run.wait(std::future::ready(())).await.unwrap_err();
        assert_eq!(sdk_error(&err, None).message, CANCELLED);
    }

    #[test]
    fn a_statement_goes_to_the_api_its_first_keyword_names() {
        for (sql, expected) in [
            ("SELECT 1", Route::Read),
            ("FROM t |> SELECT a", Route::Read),
            ("WITH x AS (SELECT 1) SELECT * FROM x", Route::Read),
            ("-- c\n/* d */ insert into t (a) values (1)", Route::Write),
            (
                "@{PDML_MAX_PARALLELISM=1} UPDATE t SET a = 1 WHERE true",
                Route::Write,
            ),
            ("DELETE FROM t WHERE true", Route::Write),
            ("create table t (a INT64) primary key (a)", Route::Ddl),
            ("ALTER TABLE t ADD COLUMN b INT64", Route::Ddl),
            ("DROP TABLE t", Route::Ddl),
            ("GRANT SELECT ON TABLE t TO ROLE r", Route::Ddl),
            ("ANALYZE", Route::Ddl),
            ("REVOKE SELECT ON TABLE t FROM ROLE r", Route::Ddl),
            ("RENAME TABLE t TO u", Route::Ddl),
            ("SELECT 'unclosed", Route::Read),
        ] {
            assert_eq!(statements(sql)[0].route, expected, "{sql}");
        }
    }

    #[test]
    fn returning_dml_is_detected_only_in_the_statement_that_requests_rows() {
        let sql = "UPDATE t SET note = 'é; RETURN' /* RETURN */ WHERE id = 1; \
                   @{OPTIMIZER_VERSION=7} DELETE FROM t WHERE id = 2 THEN /* ; */ ReTuRn id; \
                   INSERT INTO t (`return`) VALUES (3); UPDATE t SET note = 'unfinished";
        let parts = statements(sql);
        assert_eq!(
            parts
                .iter()
                .map(|s| (s.route, s.returning))
                .collect::<Vec<_>>(),
            [
                (Route::Write, false),
                (Route::Write, true),
                (Route::Write, false),
                (Route::Read, false),
            ]
        );
        assert_eq!(parts[3].sql, "UPDATE t SET note = 'unfinished");
        assert_eq!(
            shift_position(
                DbError {
                    message: String::new(),
                    position: Some(0)
                },
                sql,
                parts[1].sql
            )
            .position,
            sql.find("@{")
        );
    }

    #[test]
    fn copy_ddl_takes_the_relations_own_statements_from_the_database() {
        assert_eq!(
            concerns("CREATE TABLE IF NOT EXISTS s.`if` (id INT64) PRIMARY KEY(id)").as_deref(),
            Some("s.if")
        );
        let statements = [
            "CREATE TABLE singers (\n  id INT64 NOT NULL,\n) PRIMARY KEY(id)",
            "CREATE TABLE albums (\n  id INT64 NOT NULL,\n) PRIMARY KEY(id)",
            "CREATE UNIQUE INDEX albums_by_title ON albums(title) STORING (note)",
            "CREATE INDEX singers_by_name ON singers(name)",
            "ALTER TABLE albums ADD CONSTRAINT fk FOREIGN KEY (id) REFERENCES singers (id)",
            "CREATE VIEW singer_names SQL SECURITY INVOKER AS SELECT s.id FROM singers AS s",
            "CREATE TABLE s.albums (id INT64) PRIMARY KEY (id)",
        ]
        .map(String::from);
        let ddl = |schema: &str, name: &str| relation_ddl(&statements, schema, name);
        assert_eq!(
            ddl("", "albums").expect("ddl"),
            "CREATE TABLE albums (\n  id INT64 NOT NULL,\n) PRIMARY KEY(id);\n\n\
             CREATE UNIQUE INDEX albums_by_title ON albums(title) STORING (note);\n\n\
             ALTER TABLE albums ADD CONSTRAINT fk FOREIGN KEY (id) REFERENCES singers (id);"
        );
        assert!(
            ddl("", "singer_names")
                .expect("ddl")
                .starts_with("CREATE VIEW")
        );
        assert!(
            ddl("s", "albums")
                .expect("ddl")
                .starts_with("CREATE TABLE s.albums")
        );
    }

    fn described(
        sql: &str,
        columns: &[(&str, &str)],
        keys: &[&str],
        generated: &str,
        hidden: &str,
        width: usize,
    ) -> QueryResult {
        let rows = columns
            .iter()
            .map(|(name, kind)| {
                let key = keys
                    .iter()
                    .position(|key| key == name)
                    .map(|i| (i + 1).to_string());
                Row::new([
                    Some(""),
                    Some("labels"),
                    Some(*name),
                    Some(*kind),
                    Some(if *name == generated {
                        "ALWAYS"
                    } else {
                        "NEVER"
                    }),
                    key.as_deref(),
                    Some(if *name == hidden { "TRUE" } else { "FALSE" }),
                ])
                .unwrap()
            })
            .collect();
        let projection = table_read(Engine::Spanner, sql).unwrap().columns;
        let columns = columns
            .iter()
            .filter(|(name, _)| *name != hidden)
            .take(width)
            .map(|(name, kind)| Column {
                name: name.to_string(),
                data_type: Some(kind.to_string()),
            })
            .collect::<Vec<_>>();
        let (edit, read_only_reason) = Connection::target(
            projection,
            &columns,
            QueryResult {
                rows,
                ..QueryResult::default()
            },
        );
        QueryResult {
            edit,
            read_only_reason,
            columns,
            ..QueryResult::default()
        }
    }

    #[test]
    fn a_reordered_projection_keeps_catalog_names_and_key_order() {
        let edit = described(
            "SELECT RANK, Name FROM labels",
            &[("name", "STRING(64)"), ("rank", "INT64")],
            &["name", "rank"],
            "",
            "",
            2,
        )
        .edit
        .unwrap();
        assert_eq!(edit.keys, [1, 0]);
        assert_eq!(edit.columns, [Some("rank".into()), Some("name".into())]);
    }

    #[test]
    fn rows_are_editable_only_by_a_key_dbdelve_can_write() {
        let columns = [
            ("name", "STRING(64)"),
            ("hidden", "STRING"),
            ("rank", "INT64"),
            ("tag", "BYTES(16)"),
        ];
        let result = |keys: &[&str], generated, hidden| {
            described("SELECT * FROM LABELS", &columns, keys, generated, hidden, 3)
        };
        let labels = result(&["name"], "", "hidden");
        let target = labels.edit.expect("keyed by a string");
        assert_eq!(
            (target.schema.as_str(), target.table.as_str()),
            ("", "labels")
        );
        assert_eq!(target.keys, [0]);
        let export = crate::export::InsertTarget::read_from(&target, &labels.columns);
        assert_eq!(export.columns.unwrap()[2].1.as_deref(), Some("tag"));
        // BYTES keeps its column name for INSERT export and is blocked from
        // grid editing via `writes_back` / `binary_types`.
        assert_eq!(
            target.columns,
            [Some("name".into()), Some("rank".into()), Some("tag".into())]
        );
        assert!(!Engine::Spanner.writes_back(["BYTES"]));
        assert!(!Engine::Spanner.writes_back(["JSON"]));
        assert!(!Engine::Spanner.writes_back(["ARRAY<STRING>"]));
        assert!(Engine::Spanner.writes_back(["INT64"]));
        for (kind, value, expected) in [
            ("BYTES", "YWJj", "FROM_BASE64('YWJj')"),
            ("JSON", r#"{"a":1}"#, r#"JSON '{"a":1}'"#),
            ("FLOAT64", "NaN", "CAST('NaN' AS FLOAT64)"),
            (
                "ARRAY<STRING>",
                r#"["a'b", null]"#,
                r"ARRAY<STRING>['a\x27b', NULL]",
            ),
            ("ARRAY<INT64>", "[]", "ARRAY<INT64>[]"),
            (
                "ARRAY<NUMERIC>",
                "[123456789012345678.123456789]",
                "ARRAY<NUMERIC>[123456789012345678.123456789]",
            ),
        ] {
            assert_eq!(fetched_literal(value, kind).as_deref(), Some(expected));
        }

        assert!(
            result(&["name"], "", "")
                .read_only_reason
                .unwrap()
                .contains("projection")
        );

        let numbered = result(&["rank", "name"], "", "hidden")
            .edit
            .expect("keyed by a composite key");
        assert_eq!(numbered.keys, [1, 0]);

        let computed = result(&["rank"], "rank", "hidden");
        assert!(computed.edit.is_none());
        assert!(
            computed
                .read_only_reason
                .as_deref()
                .is_some_and(|why| why.contains("rank, is generated")),
            "{:?}",
            computed.read_only_reason
        );

        let tagged = result(&["tag"], "", "hidden");
        assert!(tagged.edit.is_none());
        assert!(
            tagged
                .read_only_reason
                .as_deref()
                .is_some_and(|why| why.contains("tag (BYTES(16))")),
            "{:?}",
            tagged.read_only_reason
        );

        let singleton = result(&[], "", "hidden");
        assert!(singleton.edit.is_none());
        assert_eq!(
            singleton.read_only_reason.as_deref(),
            Some("The rows cannot be written back: this table has no key columns.")
        );
    }

    #[test]
    fn a_position_is_read_from_the_message_as_line_and_column() {
        assert_eq!(position("x [at 1:8]", "SELECT nope"), Some(7));
        assert_eq!(position("x [at 2:1]", "SELECT\n é"), Some(7));
        assert_eq!(position("no position", "SELECT"), None);
    }
}

#[cfg(test)]
mod gate {
    use crate::db::Engine;
    use crate::sql::{delete_row, insert_row, is_generated_write_on};

    fn types(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, kind)| (name.to_string(), kind.to_string()))
            .collect()
    }

    /// The design's escape for a quote passes the write gate unloosened, in
    /// both arms that read a literal's shape.
    #[test]
    fn a_quote_written_as_x27_passes_the_write_gate() {
        let key = types(&[("name", "STRING(MAX)")]);
        let delete = delete_row(Engine::Spanner, "", "singers", &[("name", "it's")], &key)
            .expect("a string key names a row");
        assert_eq!(delete, r"DELETE FROM `singers` WHERE `name` = 'it\x27s'");
        assert!(is_generated_write_on(Engine::Spanner, &delete));
        let insert = insert_row(
            Engine::Spanner,
            "",
            "singers",
            &[("name", Some("it's"))],
            &key,
        )
        .expect("a string is quoted");
        assert!(is_generated_write_on(Engine::Spanner, &insert));
    }

    /// A bare number or `TRUE` names, inserts and sets a value on Spanner
    /// alone; anything that is not one plain literal is still refused.
    #[test]
    fn a_bare_literal_is_admitted_on_spanner_and_nothing_more() {
        let key = types(&[("id", "INT64"), ("name", "STRING(MAX)"), ("ok", "BOOL")]);
        let delete =
            delete_row(Engine::Spanner, "", "singers", &[("id", "-1")], &key).expect("written");
        assert_eq!(delete, "DELETE FROM `singers` WHERE `id` = -1");
        assert!(is_generated_write_on(Engine::Spanner, &delete));
        let insert = insert_row(
            Engine::Spanner,
            "",
            "singers",
            &[("id", Some("1")), ("name", Some("x")), ("ok", Some("true"))],
            &key,
        )
        .expect("written");
        assert!(is_generated_write_on(Engine::Spanner, &insert), "{insert}");
        for update in [
            "UPDATE `singers` SET `score` = 1.5 WHERE `id` = 1",
            "UPDATE `singers` SET `score` = -2.5e-3, `ok` = FALSE WHERE `id` = -7",
        ] {
            assert!(is_generated_write_on(Engine::Spanner, update), "{update}");
            assert!(!is_generated_write_on(Engine::MySql, update), "{update}");
        }
        for refused in [
            "UPDATE `singers` SET `score` = `score` + 1 WHERE `id` = 1",
            "UPDATE `singers` SET `score` = `id` WHERE `id` = 1",
            "UPDATE `singers` SET `score` = CAST('1' AS INT64) WHERE `id` = 1",
            "UPDATE `singers` SET `score` = 1. WHERE `id` = 1",
            "DELETE FROM `singers` WHERE `id` = 1 + 1",
        ] {
            assert!(
                !is_generated_write_on(Engine::Spanner, refused),
                "{refused}"
            );
        }
    }

    /// A filter compares a column with a value spelled as its type reads
    /// one, in the default schema, which has no name, and the preview it
    /// lands in passes the select gate.
    #[test]
    fn a_filter_spells_its_value_by_type_and_names_the_default_schema_bare() {
        use crate::explorer::preview_sql;
        use crate::filter::{Operator, filter_predicate};
        use crate::sql::{is_generated_select, paged};

        for (data_type, value, predicate) in [
            ("INT64", "42", "`id` = 42"),
            ("NUMERIC", "1.5", "`id` = 1.5"),
            ("BOOL", "true", "`id` = true"),
            ("DATE", "2026-11-15", "`id` = '2026-11-15'"),
            ("STRING(MAX)", "it's", r"`id` = 'it\x27s'"),
            // Not a number: quoted, and refused by the server in its words.
            ("INT64", "abc", "`id` = 'abc'"),
        ] {
            let filter = filter_predicate(
                Engine::Spanner,
                "id",
                Some(data_type),
                Operator::Equals,
                value,
            )
            .expect("an equality is offered");
            assert_eq!(filter, predicate);
            let preview = preview_sql(Engine::Spanner, "", "singers", &filter, Some(100), 0);
            assert!(
                preview.starts_with("SELECT * FROM `singers` WHERE"),
                "{preview}"
            );
            assert!(is_generated_select(Engine::Spanner, &preview), "{preview}");
        }

        for (data_type, value, expected) in [
            ("INT64", "42", "REGEXP_CONTAINS(CAST(`id` AS STRING), '42')"),
            (
                "NUMERIC",
                "1.5",
                "REGEXP_CONTAINS(CAST(`id` AS STRING), '1.5')",
            ),
            (
                "FLOAT64",
                "1.5",
                "REGEXP_CONTAINS(CAST(`id` AS STRING), '1.5')",
            ),
            (
                "BOOL",
                "true",
                "REGEXP_CONTAINS(CAST(`id` AS STRING), 'true')",
            ),
        ] {
            let filter = filter_predicate(
                Engine::Spanner,
                "id",
                Some(data_type),
                Operator::Regex,
                value,
            )
            .expect("regex is offered");
            assert_eq!(filter, expected);
            let preview = preview_sql(Engine::Spanner, "", "singers", &filter, Some(100), 0);
            assert!(is_generated_select(Engine::Spanner, &preview), "{preview}");
        }

        let page = preview_sql(Engine::Spanner, "", "singers", "", Some(100), 200);
        let keyed = paged(Engine::Spanner, &page, &["id".to_string()]).expect("paged");
        assert_eq!(
            keyed,
            "SELECT * FROM `singers` ORDER BY `id` LIMIT 100 OFFSET 200"
        );
        assert!(is_generated_select(Engine::Spanner, &keyed));
    }

    /// Uppercase `E` in a float literal is normalized to `e` so tree-sitter's
    /// grammar admits it through both the write gate and the select gate.
    #[test]
    fn uppercase_float_exponents_pass_the_write_and_select_gates() {
        use crate::explorer::preview_sql;
        use crate::filter::{Operator, filter_predicate};
        use crate::result_grid::NewValue;
        use crate::sql::{is_generated_select, update_row};

        let columns = types(&[("id", "INT64"), ("score", "FLOAT64"), ("ratio", "FLOAT32")]);
        for (column, data_type, raw, normalized) in [
            ("score", "FLOAT64", "1E5", "1e5"),
            ("ratio", "FLOAT32", "-2.5E-3", "-2.5e-3"),
            ("score", "FLOAT64", "1e+300", "1e+300"),
            ("score", "FLOAT64", "1E+5", "1e+5"),
        ] {
            let update = update_row(
                Engine::Spanner,
                "",
                "singers",
                &[(column, NewValue::Value(raw.into()))],
                &[("id", "1")],
                &columns,
            )
            .expect("update");
            assert_eq!(
                update,
                format!("UPDATE `singers` SET `{column}` = {normalized} WHERE `id` = 1")
            );
            assert!(is_generated_write_on(Engine::Spanner, &update), "{update}");

            let predicate = filter_predicate(
                Engine::Spanner,
                column,
                Some(data_type),
                Operator::Equals,
                raw,
            )
            .expect("predicate");
            assert_eq!(predicate, format!("`{column}` = {normalized}"));
            let preview = preview_sql(Engine::Spanner, "", "singers", &predicate, Some(100), 0);
            assert!(is_generated_select(Engine::Spanner, &preview), "{preview}");
        }
    }
}

#[cfg(test)]
mod dialect {
    use crate::db::Engine;
    use crate::sql::{Buffer, Destructive, Mode, classify};

    fn split(sql: &str) -> Vec<&str> {
        Buffer::for_engine(Engine::Spanner, sql)
            .statements()
            .iter()
            .map(|range| &sql[range.clone()])
            .collect()
    }

    fn sent(sql: &str) -> Vec<&str> {
        super::statements(sql).iter().map(|s| s.sql).collect()
    }

    /// What each request carries: a statement's own comments, never a `;`,
    /// including one inside a comment, and the first as typed from its start.
    #[test]
    fn a_submission_is_sent_with_its_comments_and_without_its_separators() {
        assert_eq!(
            sent("/* ticket 42 */ SELECT 1 -- why"),
            ["/* ticket 42 */ SELECT 1 -- why"]
        );
        assert_eq!(
            sent(
                "  -- a\nUPDATE t SET a = 1 /* x */; /* b; c */ ;\n# d\nDELETE FROM t WHERE k = 1; -- done"
            ),
            [
                "  -- a\nUPDATE t SET a = 1 /* x */",
                "# d\nDELETE FROM t WHERE k = 1"
            ]
        );
        // Leading semicolons are stripped so a selection catching the prior
        // line's terminator still routes by its statement's keyword.
        assert_eq!(
            sent(";\nUPDATE t SET a = 1 WHERE id = 1"),
            ["UPDATE t SET a = 1 WHERE id = 1"]
        );
        assert_eq!(
            sent("; ; /* note */\nCREATE TABLE a (id INT64) PRIMARY KEY (id);"),
            ["/* note */\nCREATE TABLE a (id INT64) PRIMARY KEY (id)"]
        );
        assert_eq!(
            sent("/* ; inside comment */ UPDATE t SET a = 1"),
            ["/* ; inside comment */ UPDATE t SET a = 1"]
        );
    }

    #[test]
    fn a_buffer_is_cut_where_googlesql_ends_a_statement() {
        for (sql, statements) in [
            (
                "FROM singers |> WHERE id > 1 |> SELECT name",
                &["FROM singers |> WHERE id > 1 |> SELECT name"][..],
            ),
            (
                "SELECT 1; FROM singers |> SELECT name; SELECT 2",
                &["SELECT 1", "FROM singers |> SELECT name", "SELECT 2"],
            ),
            (
                "SELECT * FROM singers |> WHERE id > 1; SELECT 2",
                &["SELECT * FROM singers |> WHERE id > 1", "SELECT 2"],
            ),
            (
                "INSERT INTO singers (id) VALUES (5) THEN RETURN id; SELECT 2",
                &[
                    "INSERT INTO singers (id) VALUES (5) THEN RETURN id",
                    "SELECT 2",
                ],
            ),
            (
                "@{OPTIMIZER_VERSION=7} SELECT 1; SELECT 2",
                &["@{OPTIMIZER_VERSION=7} SELECT 1", "SELECT 2"],
            ),
            // The grammar ends a string at `\'` and at the lone `'` of a
            // triple-quoted one, and reads `#` as an operator.
            (
                r"SELECT 'it\'s; x'; SELECT 2",
                &[r"SELECT 'it\'s; x'", "SELECT 2"],
            ),
            (
                "SELECT '''it's; x'''; SELECT 2",
                &["SELECT '''it's; x'''", "SELECT 2"],
            ),
            ("SELECT 1 # c; d\n; SELECT 2", &["SELECT 1", "SELECT 2"]),
            (
                "INSERT INTO firsts (tag) SELECT x FROM posts, UNNEST(posts.tags) AS x WITH OFFSET AS o WHERE o = 0",
                &[
                    "INSERT INTO firsts (tag) SELECT x FROM posts, UNNEST(posts.tags) AS x WITH OFFSET AS o WHERE o = 0",
                ],
            ),
        ] {
            assert_eq!(split(sql), statements, "{sql}");
        }
        // Mid-typing, the tokenizer gives up and the grammar still finds
        // the statement under the cursor.
        assert_eq!(
            split("SELECT 1; SELECT 'unclosed"),
            ["SELECT 1", "SELECT 'unclosed"]
        );
    }

    #[test]
    fn pipe_queries_read_dml_writes_and_what_will_not_parse_runs_once() {
        for sql in [
            "FROM singers |> WHERE id > 1 |> SELECT name",
            "FROM singers |> AGGREGATE COUNT(*) GROUP BY name",
            "FROM singers |> DROP name",
            "FROM singers |> SET name = 'x'",
            "FROM singers |> EXTEND UPPER(name) AS up |> ORDER BY up |> LIMIT 5",
            "SELECT * FROM singers |> WHERE id > 1",
        ] {
            assert_eq!(
                classify(Engine::Spanner, sql),
                crate::sql::Verdict::READ,
                "{sql}"
            );
        }
        for sql in [
            "INSERT INTO singers (id) VALUES (5)",
            "UPDATE singers SET name = 'x' WHERE id = 1",
            "DELETE FROM singers WHERE id = 1",
        ] {
            assert_eq!(
                classify(Engine::Spanner, sql).mode,
                Mode::ReadWrite,
                "{sql}"
            );
        }
        assert_eq!(
            classify(Engine::Spanner, "DROP TABLE singers").destructive,
            [Destructive::Drop]
        );
        // The server holds Read-only on every request, so these run once,
        // asked, in any mode.
        for sql in [
            "FROM singers |> WINDOW COUNT(*) OVER () AS n",
            "INSERT INTO singers (id) VALUES (5) THEN RETURN id",
            "INSERT OR UPDATE INTO singers (id) VALUES (5)",
            "@{OPTIMIZER_VERSION=7} SELECT 1",
            "CREATE TABLE t (id INT64, s STRING(MAX)) PRIMARY KEY (id)",
            "CREATE TABLE c (id INT64, n INT64) PRIMARY KEY (id, n), INTERLEAVE IN PARENT t",
            "CREATE INDEX i ON t (s) STORING (n)",
            "CREATE CHANGE STREAM s FOR ALL",
        ] {
            let verdict = classify(Engine::Spanner, sql);
            assert_eq!(verdict.mode, Mode::ReadOnly, "{sql}");
            assert_eq!(verdict.destructive, [Destructive::Unreadable], "{sql}");
        }
    }
}

#[cfg(test)]
mod live {
    use super::*;

    fn config() -> SpannerConfig {
        // A blank endpoint would send the live tests to Google Cloud.
        let endpoint = std::env::var("dbdelve_SPANNER_ENDPOINT")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .expect("set dbdelve_SPANNER_ENDPOINT to the Spanner Omni gRPC endpoint");
        SpannerConfig {
            project: "default".into(),
            instance: "default".into(),
            database: "dbdelve_dev".into(),
            emulator: endpoint,
            ..SpannerConfig::default()
        }
    }

    fn live() -> Connection {
        Connection::open(&config()).expect("connection should open")
    }

    fn run(connection: &Connection, sql: &str) -> Result<QueryResult, DbError> {
        connection.query(sql, &CancelToken::default(), Fetch::default())
    }

    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_a_read_renders_every_type_as_text() {
        let result = run(
            &live(),
            "SELECT 1 AS i, 'it\\x27s' AS s, NUMERIC '1.5' AS n, 2.5 AS f, \
             CAST('NaN' AS FLOAT64) AS nan, true AS b, DATE '2026-11-15' AS d, \
             TIMESTAMP '2026-11-15T01:02:03Z' AS t, b'abc' AS raw, JSON '{\"a\":1}' AS j, \
             [1, 2] AS ints, ['a', NULL] AS strings, CAST(NULL AS STRING) AS nothing",
        )
        .expect("a read");
        let types: Vec<_> = result
            .columns
            .iter()
            .map(|column| column.data_type.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            types,
            [
                "INT64",
                "STRING",
                "NUMERIC",
                "FLOAT64",
                "FLOAT64",
                "BOOL",
                "DATE",
                "TIMESTAMP",
                "BYTES",
                "JSON",
                "ARRAY<INT64>",
                "ARRAY<STRING>",
                "STRING"
            ]
        );
        let row: Vec<_> = result.rows[0].iter().collect();
        assert_eq!(
            row,
            [
                Some("1"),
                Some("it's"),
                Some("1.5"),
                Some("2.5"),
                Some("NaN"),
                Some("true"),
                Some("2026-11-15"),
                Some("2026-11-15T01:02:03Z"),
                Some("YWJj"),
                Some("{\"a\":1}"),
                Some("[1, 2]"),
                Some("[\"a\", null]"),
                None
            ]
        );
    }

    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_nested_values_preserve_names_and_exact_digits() {
        let result = run(
            &live(),
            "SELECT ARRAY(SELECT AS STRUCT 9007199254740993 AS id, \
             NUMERIC '123456789012345678.123456789' AS amount, \
             CAST(NULL AS STRING) AS note) AS items",
        )
        .unwrap();
        assert_eq!(
            result.columns[0].data_type.as_deref(),
            Some("ARRAY<STRUCT<id INT64, amount NUMERIC, note STRING>>")
        );
        assert_eq!(
            result.rows[0].get(0),
            Some(
                r#"[{"id": 9007199254740993, "amount": 123456789012345678.123456789, "note": null}]"#
            )
        );
    }

    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_read_only_is_independent_across_database_and_export_handles() {
        let connection = live();
        connection.set_read_only(true).unwrap();
        let other = connection.on_database(&connection.config.database).unwrap();
        let export = connection.apart();
        connection.set_read_only(false).unwrap();
        for held in [other, export] {
            let error = run(&held, "CREATE TABLE").unwrap_err();
            assert!(error.message.starts_with("Read-only"), "{error}");
            assert_eq!(run(&held, "SELECT 1").unwrap().rows[0].get(0), Some("1"));
        }
        let error = run(&connection, "SELECT 1; CREATE TABLE").unwrap_err();
        assert!(error.message.contains("mixing"), "{error}");
    }

    fn conformance_subject() -> crate::db::conformance::Subject {
        use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
        Subject {
            connection: crate::db::Connection::open(crate::db::ConnectionConfig::Spanner(config()))
                .expect("connection should open"),
            target: crate::db::Target::built_in(Engine::Spanner),
            schema: "",
            relation: "conformance",
            key: "id",
            columns: &COLUMNS,
            read: sql_read(Engine::Spanner, ""),
            endless_rows: None,
            endless: "SELECT x FROM UNNEST(GENERATE_ARRAY(1, 16000)) AS x",
            runaway: "SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 16000)) AS a \
                      CROSS JOIN UNNEST(GENERATE_ARRAY(1, 16000)) AS b",
            read_only_refusal: "single-use transactions",
            fixture: Some(Fixture {
                types: &[
                    "INT64",
                    "STRING",
                    "INT64",
                    "NUMERIC",
                    "FLOAT64",
                    "BOOL",
                    "DATE",
                    "TIMESTAMP",
                    "BYTES",
                ],
                renders: &[
                    ("fraction", 0, "12.5"),
                    ("flag", 0, "true"),
                    ("flag", 1, "false"),
                    ("moment", 0, "2024-02-29T12:34:56Z"),
                    ("moment", 1, "1999-12-31T23:59:59Z"),
                    // BYTES arrive as base64 and are shown as that.
                    ("bytes", 0, "AP8="),
                    ("bytes", 1, "3q2+7w=="),
                ],
                find: Box::new(|key| sql_find(Engine::Spanner, "", key)),
            }),
            _guard: None,
        }
    }

    // Not `capped_read_keeps_the_users_transaction`: there is no `BEGIN`.
    // Not `generated_writes_round_trip` or `generated_reads_run`: the
    // fixture is keyed by an `INT64`, whose rows DBDelve does not name, and
    // its neutral values compare a `BOOL` with `1`; Spanner's own versions
    // are below.
    crate::db::conformance::suite!(
        live_conformance,
        "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT",
        conformance_subject:
        connects,
        query_round_trip,
        catalog_round_trip,
        structure_round_trip,
        types_render_as_expected,
        cancel_stops_a_long_query,
        row_limit_stops_an_eligible_read,
        row_limit_drains_an_ineligible_read,
        read_only_session_refuses_a_write,
    );

    /// Every filter operator the bar offers, sorted and paged by key, as a
    /// preview of the seeded `conformance` table, with values as the grid
    /// shows them.
    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_filters_sorts_and_pages_read_what_they_say() {
        use crate::explorer::{count_sql, preview_sql};
        use crate::filter::{Operator, filter_predicate};
        use crate::sql::{is_generated_select, paged};
        let connection = live();
        connection.set_read_only(true).expect("held");
        let structure = connection
            .structure("", "conformance", None)
            .expect("structure");
        let type_of = |column: &str| {
            structure
                .columns
                .iter()
                .find(|candidate| candidate.name == column)
                .map(|candidate| candidate.data_type.clone())
        };
        let ids = |filter: &str| -> Vec<String> {
            let sql = paged(
                Engine::Spanner,
                &preview_sql(Engine::Spanner, "", "conformance", filter, Some(10), 0),
                &["id".to_string()],
            )
            .expect("paged");
            assert!(is_generated_select(Engine::Spanner, &sql), "{sql}");
            run(&connection, &sql)
                .unwrap_or_else(|error| panic!("{sql}: {error}"))
                .rows
                .iter()
                .map(|row| row.get(0).unwrap_or_default().to_string())
                .collect()
        };
        let predicate = |column: &str, operator: Operator, value: &str| {
            filter_predicate(
                Engine::Spanner,
                column,
                type_of(column).as_deref(),
                operator,
                value,
            )
            .expect("offered")
        };
        for (column, operator, value, wanted) in [
            ("label", Operator::Equals, "Zoë 李 🐉 'quoted'", &["2"][..]),
            ("label", Operator::NotEquals, "alpha", &["2", "3"]),
            ("label", Operator::Contains, "'quoted", &["2"]),
            ("label", Operator::NotContains, "lph", &["2", "3"]),
            ("label", Operator::StartsWith, "nul", &["3"]),
            ("label", Operator::EndsWith, "pha", &["1"]),
            ("id", Operator::Greater, "1", &["2", "3"]),
            ("id", Operator::LessOrEqual, "2", &["1", "2"]),
            ("whole", Operator::Equals, "9007199254740993", &["1"]),
            ("whole", Operator::IsNull, "", &["3"]),
            ("label", Operator::IsEmpty, "", &[]),
            ("id", Operator::InList, "1, 3", &["1", "3"]),
            ("id", Operator::Between, "1 .. 2", &["1", "2"]),
            ("label", Operator::Regex, "^al", &["1"]),
            ("fraction", Operator::Equals, "12.5", &["1"]),
            ("ratio", Operator::Equals, "-1.25", &["2"]),
            ("flag", Operator::Equals, "true", &["1"]),
            ("day", Operator::Equals, "1999-12-31", &["2"]),
            ("moment", Operator::Equals, "2024-02-29T12:34:56Z", &["1"]),
            ("moment", Operator::Contains, "1999", &["2"]),
            ("id", Operator::Contains, "2", &["2"]),
        ] {
            assert_eq!(
                ids(&predicate(column, operator, value)),
                wanted,
                "{column} {operator:?} {value}"
            );
        }
        let page = paged(
            Engine::Spanner,
            &preview_sql(Engine::Spanner, "", "conformance", "", Some(1), 1),
            &["id".to_string()],
        )
        .expect("paged");
        assert_eq!(
            run(&connection, &page).expect("a page").rows[0].get(0),
            Some("2")
        );
        let sorted = crate::sql::with_order_by(
            Engine::Spanner,
            &preview_sql(Engine::Spanner, "", "conformance", "", Some(10), 0),
            &[crate::sql::SortKey {
                expression: "`label`".into(),
                ascending: false,
            }],
        )
        .expect("spliced");
        assert!(is_generated_select(Engine::Spanner, &sorted), "{sorted}");
        let first = run(&connection, &sorted).expect("sorted");
        // Byte order: `n` sorts after `Z`.
        assert_eq!(first.rows[0].get(1), Some("nulls"), "{sorted}");
        let count = count_sql(Engine::Spanner, "", "conformance", "");
        assert_eq!(
            run(&connection, &count).expect("a count").rows[0].get(0),
            Some("3")
        );
    }

    /// The writes stage 3 is done by: an edit, an insert, a row delete, a
    /// multi-row edit that fails half way and a schema change, each as the
    /// grid or the user would send it, through the gate first.
    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_edits_inserts_deletes_and_schema_changes_do_what_they_say() {
        use crate::sql::{delete_row, insert_row, is_generated_write_on};
        let connection = live();
        let types: Vec<(String, String)> = [
            ("name", "STRING(64)"),
            ("note", "STRING(MAX)"),
            ("rank", "INT64"),
        ]
        .iter()
        .map(|(name, kind)| (name.to_string(), kind.to_string()))
        .collect();
        let gated = |sql: &str| {
            assert!(
                is_generated_write_on(Engine::Spanner, sql),
                "the gate refuses {sql}"
            );
            run(&connection, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
        };
        let note = |name: &str| {
            run(
                &connection,
                &format!(
                    "SELECT note FROM labels WHERE name = {}",
                    Engine::Spanner.quote_literal(name)
                ),
            )
            .expect("read")
            .rows
            .first()
            .map(|row| row.get(0).map(str::to_string))
        };
        let preview = run(&connection, "SELECT * FROM labels").expect("preview");
        assert_eq!(preview.edit.expect("keyed by a string").keys, [0]);
        let singers = run(&connection, "SELECT * FROM singers").expect("preview");
        assert_eq!(singers.edit.expect("keyed by a number").keys, [0]);

        // A row keyed by an INT64, every numeric type and BOOL written bare.
        let numbers: Vec<(String, String)> = [
            ("id", "INT64"),
            ("name", "STRING(MAX)"),
            ("score", "NUMERIC"),
            ("ok", "BOOL"),
            ("f", "FLOAT64"),
        ]
        .iter()
        .map(|(name, kind)| (name.to_string(), kind.to_string()))
        .collect();
        let id = [("id", "-9001")];
        gated(
            &insert_row(
                Engine::Spanner,
                "",
                "singers",
                &[
                    ("id", Some("-9001")),
                    ("name", Some("numbered")),
                    ("score", Some("1.25")),
                    ("ok", Some("true")),
                    ("f", Some("-2.5e-3")),
                ],
                &numbers,
            )
            .expect("insertable"),
        );
        let update = crate::sql::update_row(
            Engine::Spanner,
            "",
            "singers",
            &[
                (
                    "score",
                    crate::result_grid::NewValue::Value("-1234567890123456.78".into()),
                ),
                ("ok", crate::result_grid::NewValue::Value("false".into())),
                ("f", crate::result_grid::NewValue::Value("3".into())),
            ],
            &id,
            &numbers,
        )
        .expect("an update");
        assert_eq!(gated(&update).rows_affected, Some(1));
        let row = run(
            &connection,
            "SELECT CAST(score AS STRING), ok, f FROM singers \
             WHERE id = -9001 AND score = -1234567890123456.78",
        )
        .expect("read");
        assert_eq!(
            (0..3)
                .map(|at| row.rows[0].get(at).map(str::to_string))
                .collect::<Vec<_>>(),
            [
                Some("-1234567890123456.78".into()),
                Some("false".into()),
                Some("3".into())
            ]
        );
        assert!(
            run(
                &connection,
                "SELECT id FROM singers WHERE id = -9001 AND score = -1234567890123456.79",
            )
            .expect("read")
            .rows
            .is_empty(),
            "a bare NUMERIC comparison must not round through FLOAT64"
        );
        let delete = delete_row(Engine::Spanner, "", "singers", &id, &numbers).expect("a key");
        assert_eq!(gated(&delete).rows_affected, Some(1));

        // A quote and a line break in the key, both escaped in the literal.
        let key = "zz it's".to_string() + "\n" + "new";
        let lit = |value: &str| Engine::Spanner.quote_literal(value);
        let insert = insert_row(
            Engine::Spanner,
            "",
            "labels",
            &[("name", Some(key.as_str())), ("note", Some("inserted"))],
            &types,
        )
        .expect("insertable");
        gated(&insert);
        assert_eq!(note(&key), Some(Some("inserted".into())));

        let edit = format!(
            "UPDATE `labels` SET `note` = {}, `rank` = 7 WHERE `name` = {}",
            lit("edited '"),
            lit(&key)
        );
        assert_eq!(gated(&edit).rows_affected, Some(1));
        assert_eq!(note(&key), Some(Some("edited '".into())));

        // The second fails on its type, so the first is not applied either.
        let half = format!(
            "UPDATE `labels` SET `note` = 'half' WHERE `name` = 'alpha';\n\
             UPDATE `labels` SET `note` = 'half' WHERE `name` = {} AND `rank` = 'x'",
            lit(&key)
        );
        assert!(is_generated_write_on(Engine::Spanner, &half));
        let error = run(&connection, &half).expect_err("refused");
        assert!(
            error.message.starts_with("Statement 2 of 2 failed"),
            "{}",
            error.message
        );
        assert_eq!(note("alpha"), Some(Some("first".into())));

        let delete = delete_row(
            Engine::Spanner,
            "",
            "labels",
            &[("name", key.as_str())],
            &types,
        )
        .expect("a string key");
        assert_eq!(gated(&delete).rows_affected, Some(1));
        assert_eq!(note(&key), None);

        run(
            &connection,
            "CREATE TABLE live_made (id STRING(10) NOT NULL) PRIMARY KEY (id);",
        )
        .expect("created");
        assert!(
            connection.catalog(None).expect("catalog").schemas[0]
                .relations
                .iter()
                .any(|relation| relation.name == "live_made")
        );
        run(&connection, "DROP TABLE live_made").expect("dropped");
    }

    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_a_batch_write_commits_every_statement_and_reports_the_affected_count() {
        use crate::sql::is_generated_write_on;
        let connection = live();
        let cleanup = "DELETE FROM `labels` WHERE `name` = 'dbdelve_batch_1';\n\
                       DELETE FROM `labels` WHERE `name` = 'dbdelve_batch_2'";
        run(&connection, cleanup).expect("clear previous batch rows");
        let inserted = run(
            &connection,
            "INSERT INTO `labels` (`name`, `note`, `rank`) VALUES ('dbdelve_batch_1', 'before 1', 1) THEN RETURN `name`;\n\
             INSERT INTO `labels` (`name`, `note`, `rank`) VALUES ('dbdelve_batch_2', 'before 2', 2) THEN RETURN `name`",
        )
        .expect("seed rows in one returning transaction");
        assert_eq!(inserted.rows_affected, Some(2));
        assert_eq!(inserted.rows.len(), 1);
        assert_eq!(inserted.rows[0].get(0), Some("dbdelve_batch_2"));
        let batch = "UPDATE `labels` SET `note` = 'after 1', `rank` = 11 WHERE `name` = 'dbdelve_batch_1';\n\
                     UPDATE `labels` SET `note` = 'after 2', `rank` = 22 WHERE `name` = 'dbdelve_batch_2'";
        assert!(is_generated_write_on(Engine::Spanner, batch), "{batch}");
        let written = run(&connection, batch).expect("batch update committed");
        assert_eq!(written.rows_affected, Some(2));
        let back = run(
            &connection,
            "SELECT `name`, `note`, `rank` FROM `labels` \
             WHERE `name` IN ('dbdelve_batch_1', 'dbdelve_batch_2') ORDER BY `name`",
        )
        .expect("read back");
        let rows: Vec<Vec<Option<&str>>> =
            back.rows.iter().map(|row| row.iter().collect()).collect();
        assert_eq!(
            rows,
            vec![
                vec![Some("dbdelve_batch_1"), Some("after 1"), Some("11")],
                vec![Some("dbdelve_batch_2"), Some("after 2"), Some("22")],
            ]
        );
        run(&connection, cleanup).expect("cleanup batch rows");
    }

    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_an_agent_reads_metadata_under_a_cancellable_read_only_hold() {
        use crate::db::{ConnectionConfig, RelationKind, Shown};

        let profile = ConnectionConfig::Spanner(config()).with_statement_timeout(30);
        let agent = crate::db::Connection::open_for_agent(profile).unwrap();
        let shown = Shown::everything();
        let cancel = CancelToken::default();
        let databases = agent
            .databases_cancellable(Engine::Spanner, &shown, &cancel)
            .unwrap();
        assert_eq!(databases.current.as_deref(), Some("dbdelve_dev"));
        let catalog = agent.catalog_cancellable(&shown, &cancel).unwrap();
        assert!(
            catalog.schemas[0]
                .relations
                .iter()
                .any(|r| r.name == "albums")
        );
        let structure = agent.structure_cancellable("", "albums", &cancel).unwrap();
        assert_eq!(structure.row_key(), ["id", "album_id"]);
        let ddl = agent
            .ddl_cancellable("", "albums", RelationKind::Table, &cancel)
            .unwrap();
        assert!(ddl.contains("CREATE TABLE albums"), "{ddl}");
        let error = agent
            .query("CREATE TABLE", &cancel, Fetch::default())
            .unwrap_err();
        assert!(error.message.starts_with("Read-only"), "{error}");

        let crate::db::Connection::Spanner(connection) = &agent else {
            unreachable!()
        };
        let error = connection
            .metadata(Some(&cancel), async {
                agent.cancel(&cancel)?;
                tokio::task::yield_now().await;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.message, CANCELLED);
        assert!(
            agent
                .catalog_cancellable(&shown, &CancelToken::default())
                .is_ok()
        );
    }

    #[test]
    #[ignore = "requires Spanner Omni at dbdelve_SPANNER_ENDPOINT"]
    fn live_the_catalog_and_a_structure_are_read() {
        let connection = live();
        let catalog = connection.catalog(None).expect("a catalog");
        let relations: Vec<&str> = catalog.schemas[0]
            .relations
            .iter()
            .map(|relation| relation.name.as_str())
            .collect();
        assert!(relations.contains(&"singers"), "{relations:?}");
        assert!(relations.contains(&"albums"), "{relations:?}");
        let structure = connection
            .structure("", "albums", None)
            .expect("a structure");
        assert_eq!(structure.row_key(), ["id", "album_id"]);
        let index = structure
            .indexes
            .iter()
            .find(|i| i.name == "albums_by_title")
            .unwrap();
        assert_eq!(index.kind, IndexKind::Unique);
        assert_eq!(index.columns, ["title"]);
        assert!(
            structure
                .constraints
                .iter()
                .any(|key| key.name == "fk_singer"
                    && key.definition == "FOREIGN KEY (id) REFERENCES `singers` (id)"),
            "{:?}",
            structure.constraints
        );
        let databases = connection.databases(None).expect("databases");
        assert!(
            databases.names.iter().any(|name| name == "dbdelve_dev"),
            "{databases:?}"
        );
        assert_eq!(databases.current.as_deref(), Some("dbdelve_dev"));
        let ddl = connection.ddl("", "albums", None).expect("ddl");
        assert!(ddl.contains("CREATE TABLE albums"), "{ddl}");
    }
}
