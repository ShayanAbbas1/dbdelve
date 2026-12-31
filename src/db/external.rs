//! A connection through an engine plugin: one child process per connection,
//! spoken to in `dbdelve-plugin-protocol` frames.
//!
//! A plugin that dies or breaks the protocol loses its connection, which is
//! reported as a reset and never reopened or replayed here: the workspace's own
//! reconnect opens a fresh one and re-applies the Read-only hold before
//! anything else runs on it.

#[cfg(test)]
mod db2;
#[cfg(test)]
pub(crate) mod echo;
mod edit;
mod host;
mod oracle;
#[cfg(test)]
mod psqlodbc;
mod rows;

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arrow_schema::SchemaRef;
use dbdelve_plugin_protocol::arrow::{decode_batch, decode_schema};
use dbdelve_plugin_protocol::limits::{
    CANCEL_DEADLINE, HELLO_DEADLINE, OPEN_DEADLINE, credit_cost,
};
use dbdelve_plugin_protocol::{
    ErrorKind, GRAPH, Graph as WireGraph, PROTOCOL, Password, REFERENCES, RelationKind as WireKind,
    Request, Response, Structure as WireStructure, TRANSACTIONS, Transaction, WRITE,
};

use super::odbc_string::{self, Refusal};
use super::plugin::Plugin;
use super::tunnel::Tunnel;
use super::{
    CancelToken, Cancelling, Catalog, ColumnDefinition, DbError, Engine, Fetch, ForeignKey,
    IncomingKey, Index, IndexKind, NamedDefinition, QueryResult, Relation, RelationKind, Schema,
    SchemaGraph, SshTunnel, Stopped, Structure, assemble_schema_graph, named,
};
use crate::sql;
use host::{Host, Routed, failure};
use rows::{Rows, Said};

pub const CANCELLED: &str = "Cancelled.";

/// The dialects whose rows a plugin driver may write back: those with a
/// conformance subject passing `generated_writes_round_trip` through a real
/// driver (Postgres through psqlODBC, Generic SQL through Db2's driver and
/// psqlODBC). Every other dialect is read-only through a plugin, whatever it
/// can do built in, until a subject proves it. The driver earns the rest per
/// connection: the plugin offers `write`, and marks the key columns it reads
/// back exactly.
pub(super) fn writes_rows(engine: Engine) -> bool {
    matches!(engine, Engine::Generic | Engine::Postgres)
}

/// Why rows read through a plugin speaking `engine` are never written back,
/// when they are not.
pub(super) fn unwritable(engine: Engine) -> Option<String> {
    (!writes_rows(engine)).then(|| {
        format!(
            "Editing rows through a plugin driver is not supported for {} yet, so these rows \
             are read-only.",
            engine.label()
        )
    })
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SessionOptions {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub time_zone: Option<String>,
    pub password_command: Option<super::PasswordCommand>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ExternalConfig {
    pub options: SessionOptions,
    pub plugin: &'static Plugin,
    /// The built-in dialect DBDelve writes SQL in for this connection.
    pub speaks: Engine,
    /// As the user typed it, and as it is stored. Through a tunnel the
    /// plugin is handed a copy naming the forward instead, which exists only
    /// in the `open` request.
    pub connection: String,
    pub user: String,
    pub password: String,
    /// Seconds, 0 for none.
    pub statement_timeout: u32,
    pub ssh: Option<SshTunnel>,
    pub ssm: Option<super::SsmTunnel>,
    pub proxy: Option<super::proxy::Proxy>,
    pub kubernetes: Option<super::K8sTunnel>,
}

/// By hand, so no `{:?}` prints the password, nor the connection string, which
/// can carry one of its own (`PWD=`).
impl fmt::Debug for ExternalConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalConfig")
            .field("plugin", &self.plugin.id)
            .field("speaks", &self.speaks)
            .field("user", &self.user)
            .field("statement_timeout", &self.statement_timeout)
            .field("ssh", &self.ssh)
            .field("proxy", &self.proxy)
            .field("kubernetes", &self.kubernetes)
            .finish_non_exhaustive()
    }
}

/// What the plugin said about the connection it opened.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Opened {
    pub(super) dbms_name: String,
    pub(super) dbms_version: String,
    pub(super) driver: String,
    pub(super) stops_early: bool,
    /// The optional messages both `hello` and `opened` listed: the only ones
    /// this connection ever sends.
    pub(super) optional: Vec<String>,
}

#[derive(Clone)]
pub struct Connection {
    read_only: Arc<std::sync::atomic::AtomicBool>,
    startup: Arc<Vec<String>>,
    schema: Arc<Mutex<Option<String>>>,
    initial_database: Option<String>,
    initial_schema: Option<String>,
    initial_path: Option<String>,
    after_startup_path: Option<String>,
    pub(super) per_membership: Arc<std::sync::OnceLock<bool>>,
    host: Arc<Host>,
    opened: Arc<Opened>,
    /// What [`Self::apart`] opens again.
    config: Arc<ExternalConfig>,
    /// Lives while any clone does; [`Self::apart`] dials it again.
    tunnel: Option<Arc<Tunnel>>,
    /// The `graph` request in flight, which any Cancel on this connection
    /// stops ([`Self::schema_graph`]).
    graph: Arc<Mutex<GraphRead>>,
}

/// Where a connection's `graph` read is, for a Cancel to find.
#[derive(Default)]
enum GraphRead {
    #[default]
    Idle,
    Sent(u64),
    /// A Cancel came: the request that follows, of this read or of the next
    /// one if nothing was sent, is refused unsent, as a run's query asked to
    /// stop before it went out is.
    Cancelled,
}

impl Connection {
    /// Refuses a dialect a plugin may not carry, and a string a tunnel cannot
    /// be sure of, before ssh or the plugin starts, for a config that reached
    /// here by any path, a hand-edited profile's included.
    pub fn open(config: &ExternalConfig) -> Result<Self, DbError> {
        if !config.speaks.speaks_through_plugins() {
            return Err(failure(format!(
                "{}'s SQL cannot be spoken through a plugin driver.",
                config.speaks.label()
            )));
        }
        // Refused whatever the mode, since the mode can change once connected.
        if config.speaks.holds_read_only() && odbc_string::reconnects_silently(&config.connection) {
            return Err(failure(format!(
                "AUTO_RECONNECT lets the driver open a new session without saying so, which would \
                 drop the Read-only hold DBDelve puts on a {} session. Remove it to connect.",
                config.speaks.label()
            )));
        }
        let forward = match super::tunnel::selected(
            config.ssh.as_ref(),
            config.ssm.as_ref(),
            config.proxy.as_ref(),
            config.kubernetes.as_ref(),
            None,
        )? {
            Some(transport) => Some((
                transport,
                odbc_string::endpoint(&config.connection).map_err(refused)?,
            )),
            None => None,
        };
        let tunnel = || {
            forward
                .map(|(transport, endpoint)| {
                    Tunnel::open(transport, &endpoint.host, endpoint.port).map(Arc::new)
                })
                .transpose()
        };
        Self::handshake(Host::start(config.plugin)?, config, tunnel)
    }

    /// A session of its own: a second process on the same config, through
    /// this one's tunnel.
    pub fn apart(&self) -> Result<Self, DbError> {
        let mut config = self.config.as_ref().clone();
        config.options.schema = self
            .schema
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.reopen(&config)
    }

    fn reopen(&self, config: &ExternalConfig) -> Result<Self, DbError> {
        let session = Self::handshake(Host::start(config.plugin)?, config, || {
            Ok(self.tunnel.clone())
        })?;
        if self.read_only.load(Ordering::Acquire) {
            session.set_read_only(true)?;
        }
        session.with_startup(self.startup.as_ref().clone())
    }

    pub(super) fn on_database(&self, database: &str) -> Result<Self, DbError> {
        self.pg()?;
        let mut config = self.config.as_ref().clone();
        config.options.database = Some(database.into());
        config.options.schema = None;
        self.reopen(&config)
    }

    pub(super) fn is_odbc(&self) -> bool {
        self.config.plugin.id == "odbc"
    }

    pub(super) fn postgres(&self) -> bool {
        self.config.plugin.id == "odbc"
            && self.speaks() == Engine::Postgres
            && self.opened.dbms_name.eq_ignore_ascii_case("PostgreSQL")
    }

    pub(super) fn pg(&self) -> Result<super::postgres::CatalogReader<'_>, DbError> {
        self.postgres()
            .then_some(super::postgres::CatalogReader::Odbc(self))
            .ok_or_else(|| failure("This operation requires a PostgreSQL ODBC connection.".into()))
    }

    pub(super) fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let _session = self.host.session();
        self.query_held(sql, &CancelToken::default(), Fetch::default())
    }

    pub(super) fn with_startup(mut self, statements: Vec<String>) -> Result<Self, DbError> {
        // The handshake already picked the profile's schema. As on native
        // Postgres, the script runs there and can set its own search_path.
        for statement in &statements {
            self.internal_query(statement)?;
        }
        if self.postgres() && !statements.is_empty() {
            self.after_startup_path = self
                .internal_query("SHOW search_path")?
                .rows
                .first()
                .and_then(|row| row.get(0))
                .map(str::to_owned);
        }
        self.startup = Arc::new(statements);
        Ok(self)
    }

    pub(super) fn current_database(&self) -> Option<&str> {
        self.initial_database.as_deref()
    }

    pub(super) fn current_schema(&self) -> Option<&str> {
        self.initial_schema.as_deref()
    }

    pub(super) fn set_schema(&self, schema: Option<&str>) {
        *self.schema.lock().unwrap_or_else(PoisonError::into_inner) = schema.map(str::to_owned);
    }

    fn place_held(&self, schema: Option<&str>, cancel: &CancelToken) -> Result<(), DbError> {
        self.pg()?;
        let path = self.initial_path.as_deref().unwrap_or_default();
        let path = match schema {
            // Restore the script's path for an unbound run. An explicit
            // schema always goes ahead of the server's original default.
            None => self
                .after_startup_path
                .as_deref()
                .unwrap_or(path)
                .to_owned(),
            Some(name) => {
                let quoted = Engine::Postgres.quote_identifier(name);
                if path.is_empty() {
                    quoted
                } else {
                    format!("{quoted}, {path}")
                }
            }
        };
        let open = self.host.in_transaction.load(Ordering::Relaxed);
        let query = if open {
            "SHOW search_path".to_string()
        } else {
            format!(
                "SELECT pg_catalog.set_config('search_path', {}, false)",
                super::postgres_literal(&path)
            )
        };
        let result = self.query_held(&query, cancel, Fetch::default())?;
        if result.rows.first().and_then(|row| row.get(0)) != Some(path.as_str()) {
            return Err(failure(
                "Commit or roll back before switching schemas.".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn apply_schema(&self) -> Result<(), DbError> {
        let _session = self.host.session();
        let schema = self
            .schema
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.place_held(schema.as_deref(), &CancelToken::default())
    }

    pub(super) fn query_bound(
        &self,
        schema: Option<&str>,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let read = {
            let _session = self.host.session();
            self.place_held(schema, cancel).map_err(super::unplaced)?;
            self.read_held(sql, cancel, fetch)?
        };
        if fetch.skip_edit_target {
            return Ok(read.0);
        }
        Ok(self.editable(sql, read))
    }

    pub(super) fn ping(&self, idle: &dyn Fn() -> bool) -> Result<(), DbError> {
        let Some(_session) = self.host.session_by(Instant::now()) else {
            return Ok(());
        };
        if idle() && !self.host.in_transaction.load(Ordering::Relaxed) {
            let sql = match self.speaks() {
                Engine::Oracle => "SELECT 1 FROM DUAL",
                Engine::Generic => "VALUES (1)",
                _ => "SELECT 1",
            };
            self.query_held(sql, &CancelToken::default(), Fetch::default())?;
        }
        Ok(())
    }

    pub fn speaks(&self) -> Engine {
        self.config.speaks
    }

    /// The dialect's own session statement, run through the plugin as any
    /// built-in runs it. A hold that fails to land loses the session for
    /// good: the gate counts on it for a statement it cannot read, so this
    /// session must run nothing more, and the workspace's reconnect either
    /// lands the hold or fails the connection. A Generic session holds
    /// nothing and sends nothing, which the gate already allows for.
    pub fn set_read_only(&self, read_only: bool) -> Result<(), DbError> {
        let Some(statement) = super::read_only_statement(self.config.speaks, read_only) else {
            return Ok(());
        };
        // Held across the loss too, so no statement waiting on the session
        // runs between a hold that failed and the session being given up.
        let _session = self.host.session();
        let held = self.query_held(statement, &CancelToken::default(), Fetch::default());
        if read_only && held.is_err() {
            self.host.lose_session();
        }
        if held.is_ok() {
            self.read_only.store(read_only, Ordering::Release);
        }
        held.map(|_| ())
    }

    /// `tunnel` is opened only once the plugin has answered `prepare`, so a
    /// plugin that cannot start fails without an ssh session first.
    fn handshake(
        host: Arc<Host>,
        config: &ExternalConfig,
        tunnel: impl FnOnce() -> Result<Option<Arc<Tunnel>>, DbError>,
    ) -> Result<Self, DbError> {
        let name = &host.plugin.name;
        let hello = Request::Hello { protocol: PROTOCOL };
        let Response::Hello {
            protocol, optional, ..
        } = ask(&host, hello, "hello", HELLO_DEADLINE)?
        else {
            return Err(unexpected(&host, "hello"));
        };
        if protocol != PROTOCOL {
            return Err(failure(format!(
                "The {name} plugin speaks protocol {protocol}; this DBDelve speaks {PROTOCOL}."
            )));
        }

        let fields = BTreeMap::from([
            ("connection".to_owned(), config.connection.clone()),
            ("user".to_owned(), config.user.clone()),
        ]);
        let prepare = Request::Prepare {
            fields: fields.clone(),
        };
        let Response::Prepared { .. } = ask(&host, prepare, "prepare", HELLO_DEADLINE)? else {
            return Err(unexpected(&host, "prepare"));
        };

        let tunnel = tunnel()?;
        let command = config.options.password_command.as_ref();
        let endpoint = if command
            .is_some_and(|c| c.command.contains("%HOSTNAME%") || c.command.contains("%PORT%"))
        {
            Some(odbc_string::endpoint(&config.connection).map_err(refused)?)
        } else {
            None
        };
        let login = super::ServerConfig {
            host: endpoint
                .as_ref()
                .map(|e| e.host.clone())
                .unwrap_or_default(),
            port: endpoint.map(|e| e.port),
            user: config.user.clone(),
            password: config.password.clone(),
            password_command: command.cloned(),
            ..Default::default()
        };
        let opened = || {
            let forward = tunnel.as_deref().map(Tunnel::dial).transpose()?;
            let mut fields = fields;
            fields.insert("connection".to_owned(), dialled(config, forward)?);
            let open = Request::Open {
                fields,
                password: Password(login.login_password(config.speaks)?.into_owned()),
                statement_timeout: config.statement_timeout,
            };
            login.forgetting_on_failure(config.speaks, ask(&host, open, "open", OPEN_DEADLINE))
        };
        let answer = match &tunnel {
            Some(tunnel) => opened().map_err(|error| tunnel.explain(error)),
            None => opened(),
        };
        let Response::Opened {
            dbms_name,
            dbms_version,
            driver,
            stops_early,
            optional: offered,
        } = answer?
        else {
            return Err(unexpected(&host, "open"));
        };
        let opened = Opened {
            dbms_name,
            dbms_version,
            driver,
            stops_early,
            optional: offered
                .into_iter()
                .filter(|message| optional.contains(message))
                .collect(),
        };
        let mut connection = Self {
            host,
            opened: Arc::new(opened),
            config: Arc::new(config.clone()),
            tunnel,
            graph: Arc::default(),
            schema: Arc::new(Mutex::new(config.options.schema.clone())),
            read_only: Arc::default(),
            startup: Arc::default(),
            initial_database: None,
            initial_schema: None,
            initial_path: None,
            after_startup_path: None,
            per_membership: Arc::default(),
        };
        if connection.postgres() {
            let session = connection.internal_query(
                "SELECT pg_catalog.current_database(), pg_catalog.current_schema(), pg_catalog.current_setting('search_path')"
            )?;
            let row = session
                .rows
                .first()
                .ok_or_else(|| failure("PostgreSQL did not identify its session.".into()))?;
            if let Some(expected) = config.options.database.as_deref()
                && row.get(0) != Some(expected)
            {
                return Err(failure(
                    "The ODBC driver opened a different database. The connection was closed."
                        .into(),
                ));
            }
            connection.initial_database = row.get(0).map(str::to_owned);
            connection.initial_schema = row.get(1).map(str::to_owned);
            connection.initial_path = row.get(2).map(str::to_owned);
            if config.options.schema.is_some() {
                connection.apply_schema()?;
            }
        } else if config.options.database.is_some() || config.options.schema.is_some() {
            return Err(failure(
                "This ODBC driver did not identify a PostgreSQL database.".into(),
            ));
        }
        if let Some(zone) = config.options.time_zone.as_deref() {
            super::check_time_zone(zone).map_err(failure)?;
            if let Some(statement) = super::time_zone_statement(config.speaks, zone) {
                connection.internal_query(&statement)?;
            }
        }
        Ok(connection)
    }

    pub(super) fn opened(&self) -> &Opened {
        &self.opened
    }

    pub fn is_lost(&self) -> bool {
        self.host.is_lost()
    }

    /// Whether a read stopped at the row limit can end early here, rather
    /// than always being drained to its end by the plugin.
    pub fn stops_at_limit(&self) -> bool {
        self.opened.stops_early
    }

    /// Runs SQL as typed. QuerySets enforces a limit per set. Older plugins
    /// receive Stop at the first cap. Never replay a query after a reset.
    ///
    /// Every statement queues on the one process, so `cancel` is what tells
    /// this statement from the ones beside it: a Cancel under it that came
    /// while it waited for the session drops it unsent, and one that comes
    /// once it is sent stops it and nothing else.
    pub fn query(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let read = {
            let _session = self.host.session();
            self.read_held(sql, cancel, fetch)?
        };
        if fetch.skip_edit_target {
            return Ok(read.0);
        }
        Ok(self.editable(sql, read))
    }

    /// A statement DBDelve wrote: a preview, count or lookup runs as
    /// [`Self::query`] does, and a batch of the grid's writes as one
    /// [`Request::Write`] ([`Self::write`]), the transaction its brackets
    /// asked for being the driver's own rather than their text.
    pub fn generated(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        if let Some(statements) = plugin_writes(self.config.speaks, sql)? {
            return self.write(statements, cancel);
        }
        let engine = self.config.speaks;
        if self.config.plugin.id == "odbc"
            && self
                .opened
                .dbms_name
                .split_whitespace()
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("Oracle"))
            && let Some(catalog) = oracle::catalog(engine, sql)
        {
            let _session = self.host.session();
            // A driver or account without dictionary access should still
            // browse ordinary tables. A lost or cancelled run ends here.
            let projection = match self.query_held(&catalog, cancel, Fetch::default()) {
                Err(error) if self.is_lost() || cancel.is_asked() || error.message == CANCELLED => {
                    return Err(error);
                }
                Err(_) => None,
                Ok(columns) => oracle::project(engine, sql, &columns.rows)?,
            };
            if let Some(projected) = projection {
                // Never infer an edit target from the original wildcard:
                // projected spatial values are display text only.
                let mut result = self.query_held(&projected, cancel, fetch)?;
                result.read_only_reason = Some(
                    "Oracle ODBC cannot return SDO_GEOMETRY values, so this preview is read-only."
                        .into(),
                );
                return Ok(result);
            }
        }
        self.query(sql, cancel, fetch)
    }

    /// Whether the plugin runs DBDelve's writes, all or none, through its
    /// driver's own transaction: only then are its rows offered for editing.
    fn writes(&self) -> bool {
        self.offers(WRITE)
    }

    fn transaction(&self, action: Transaction) -> Result<QueryResult, DbError> {
        if !self.offers(TRANSACTIONS) || !self.writes() {
            return Err(failure(
                "This ODBC driver cannot provide a transaction for this operation.".into(),
            ));
        }
        if matches!(action, Transaction::Verify | Transaction::Begin)
            && self.host.in_transaction.load(Ordering::Relaxed)
        {
            return Err(failure(
                "Commit or roll back the open transaction first.".into(),
            ));
        }
        let answer = self.call_held(
            Request::Transaction { action },
            "transaction",
            catalog_deadline(self.config.statement_timeout),
        )?;
        self.transaction_answer(action, answer)
    }

    fn transaction_answer(
        &self,
        action: Transaction,
        answer: Response,
    ) -> Result<QueryResult, DbError> {
        match (action, answer) {
            (Transaction::Begin | Transaction::Verify, Response::End { rows: 0, .. }) => {}
            (
                Transaction::Commit | Transaction::Rollback,
                Response::TransactionEnded { committed, lost },
            ) if committed == (action == Transaction::Commit) => {
                // The driver confirmed the outcome before attempting to
                // restore autocommit and isolation. Never invite a retry.
                if lost {
                    self.host.lose_session();
                }
            }
            _ => return Err(self.host.violated("unexpected transaction response", true)),
        }
        Ok(QueryResult::default())
    }

    /// Only called on a dedicated session for an already reviewed role
    /// or grant change. Repeat the gate here and let the driver enclose
    /// the whole submission, including multi-statement batches.
    pub(super) fn access_change(
        &self,
        sql: &str,
        cancel: &CancelToken,
    ) -> Result<QueryResult, DbError> {
        if !self.postgres()
            || !(sql::is_generated_role_change(self.speaks(), sql)
                || sql::is_generated_grant_change(self.speaks(), sql))
        {
            return Err(failure("DBDelve refused this access change.".into()));
        }
        let _session = self.host.session();
        self.transaction(Transaction::Begin)?;
        match self.query_held(sql, cancel, Fetch::default()) {
            Ok(result) if !cancel.is_asked() => {
                self.transaction(Transaction::Commit)?;
                Ok(result)
            }
            answer => {
                self.transaction(Transaction::Rollback)?;
                answer.and_then(|_| Err(failure(CANCELLED.into())))
            }
        }
    }

    /// The dedicated import session never shares a transaction with a grid.
    /// Import chunks may insert many rows. Grid writes must still count one.
    pub(super) fn import(&self, sql: &str, cancel: &CancelToken) -> Result<QueryResult, DbError> {
        let _session = self.host.session();
        let engine = self.speaks();
        if !self.is_odbc() || !writes_rows(engine) || !sql::is_generated_write_on(engine, sql) {
            return Err(failure("DBDelve refused this import statement.".into()));
        }
        match sql {
            "BEGIN" => self.transaction(Transaction::Begin),
            "COMMIT" => self.transaction(Transaction::Commit),
            "ROLLBACK" => self.transaction(Transaction::Rollback),
            _ if sql.starts_with("INSERT INTO ")
                && matches!(sql::generated_writes(engine, sql).as_deref(), Some([one]) if one == sql.trim_end_matches(';')) =>
            {
                self.query_held(sql, cancel, Fetch::default())
            }
            _ => Err(failure("DBDelve refused this import statement.".into())),
        }
    }

    pub(super) fn apply_verified(
        &self,
        steps: &[super::VerifiedStep],
        cancel: &CancelToken,
        proceed: &dyn Fn() -> bool,
    ) -> super::ApplyOutcome {
        use super::Sending;
        let _session = self.host.session();
        let mut send = |sql: &str, sending: Sending| match sending {
            Sending::Open if self.is_odbc() && writes_rows(self.speaks()) => {
                self.transaction(Transaction::Verify)
            }
            Sending::Open => Err(failure("This connection cannot verify edits.".into())),
            Sending::Bracket if sql == "COMMIT" => self.transaction(Transaction::Commit),
            Sending::Bracket => self.transaction(Transaction::Rollback),
            Sending::Abandon => {
                self.host.lose_session();
                Ok(QueryResult::default())
            }
            Sending::Read | Sending::Catalog => self.query_held(sql, cancel, Fetch::default()),
            Sending::Write(_) => self
                .send(
                    Request::Change { sql: sql.into() },
                    None,
                    false,
                    cancel,
                    Fetch::default(),
                    Instant::now(),
                )
                .map(|(result, _)| result),
        };
        super::run_verified(
            self.speaks(),
            steps,
            &mut send,
            proceed,
            &|_| false,
            &|_| self.is_lost(),
        )
    }

    fn offers(&self, message: &str) -> bool {
        self.opened.optional.iter().any(|name| name == message)
    }

    /// Whether [`Self::schema_graph`] is answered here: only once the plugin
    /// offered `graph`, whatever dialect the profile speaks, since the read
    /// is the driver's catalog and not SQL.
    pub fn draws_diagrams(&self) -> bool {
        self.offers(GRAPH)
    }

    /// The tables and keys of `schemas`, in one `graph` request per schema,
    /// one after another, that the plugin answers with as many driver calls
    /// as it needs. Refused unsent when the plugin did not offer `graph`.
    ///
    /// Read as a query is, not as a catalog request: no deadline, since a
    /// driver that reads keys a table at a time takes as long as the schema
    /// is large, and any Cancel on this connection stops it with the query's
    /// own deadline behind it. The read is no run's, and runs alone on a
    /// connection of its own ([`Self::apart`]), so a Cancel here is for it,
    /// even one that comes before the request goes out, which refuses it
    /// unsent: between two schemas' requests, that refuses the next one.
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        if !self.draws_diagrams() {
            return Err(failure(format!(
                "This version of the {} plugin cannot draw diagrams, so nothing was sent.",
                self.host.plugin.name
            )));
        }
        let _session = self.host.session();
        let read = schemas
            .iter()
            .map(|schema| self.graph_request(schema))
            .collect::<Result<Vec<_>, _>>()
            .and_then(|wires| graph_from(schemas, &wires));
        // A Cancel during the read, its assembly included, was for all of it,
        // and is spent once it ends.
        let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*graph, GraphRead::Cancelled) {
            *graph = GraphRead::Idle;
        }
        read
    }

    fn graph_request(&self, schema: &str) -> Result<WireGraph, DbError> {
        let request = Request::Graph {
            schema: schema.to_owned(),
        };
        let (in_flight, answers) = {
            let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*graph, GraphRead::Cancelled) {
                *graph = GraphRead::Idle;
                return Err(failure("Cancelled before it was sent.".into()));
            }
            let sent = self.host.request(request)?;
            *graph = GraphRead::Sent(sent.0.id);
            sent
        };
        let answer = answers.recv();
        let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*graph, GraphRead::Sent(_)) {
            *graph = GraphRead::Idle;
        }
        drop(graph);
        drop(in_flight);
        match answer {
            Ok(Routed::Control(Response::Graph(wire))) => Ok(wire),
            Ok(Routed::Control(Response::Error {
                kind,
                message,
                position,
                lost,
                ..
            })) => Err(self.plugin_error(kind, message, position, lost)),
            Ok(Routed::Control(_) | Routed::Data(_)) => Err(self
                .host
                .violated("an answer to `graph` that is not `graph`", false)),
            Ok(Routed::Reset(_)) | Err(_) => Err(self.host.reset_error(false)),
        }
    }

    /// `statements` as one transaction of the driver's, committed only if
    /// each changed exactly one row. Sent like a query, so a Cancel under
    /// `cancel` reaches it, and refused unsent by a plugin that did not offer
    /// `write` or speaks a dialect DBDelve does not write through a plugin,
    /// and while the user's own statements have left a transaction open:
    /// the driver's commit or rollback would end theirs with it.
    fn write(&self, statements: Vec<String>, cancel: &CancelToken) -> Result<QueryResult, DbError> {
        if let Some(reason) = unwritable(self.config.speaks) {
            return Err(failure(reason));
        }
        if !self.writes() {
            return Err(failure(format!(
                "This version of the {} plugin cannot save edits, so nothing was sent.",
                self.host.plugin.name
            )));
        }
        let _session = self.host.session();
        if self.host.in_transaction.load(Ordering::Relaxed) {
            return Err(failure(
                "Commit or roll back the open transaction first: an edit through a plugin driver \
                 runs as a transaction of its own, so nothing was sent."
                    .into(),
            ));
        }
        let started = Instant::now();
        let (result, _) = self.send(
            Request::Write { statements },
            None,
            false,
            cancel,
            Fetch::default(),
            started,
        )?;
        Ok(result)
    }

    /// The edit target of the rows `sql` read, or why it has none, put on
    /// the result. Asked of the plugin only for a dialect DBDelve writes
    /// through a plugin, on a connection whose plugin offered `write`.
    fn editable(&self, sql: &str, read: (QueryResult, Vec<Said>)) -> QueryResult {
        let (mut result, said) = read;
        if result.columns.is_empty() {
            return result;
        }
        if !result.rest.is_empty() {
            result.read_only_reason =
                Some("A query with multiple result sets cannot be edited.".into());
            return result;
        }
        let speaks = self.config.speaks;
        if let Some(reason) = unwritable(speaks) {
            result.read_only_reason = Some(reason);
            return result;
        }
        if !self.writes() {
            result.read_only_reason = Some(format!(
                "This version of the {} plugin cannot save edits, so these rows are read-only.",
                self.host.plugin.name
            ));
            return result;
        }
        if self.is_odbc() && !self.offers(TRANSACTIONS) {
            result.read_only_reason = Some(
                "This ODBC bridge cannot verify edits. Update the bridge to edit these rows."
                    .into(),
            );
            return result;
        }
        let describe = |schema: &str, relation: &str| self.described(schema, relation);
        (result.edit, result.read_only_reason) = edit::target(
            speaks,
            sql,
            &result.columns,
            &said,
            self.postgres() && self.offers(TRANSACTIONS),
            describe,
        );
        result
    }

    /// [`Self::query`] with the session already held.
    fn query_held(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.read_held(sql, cancel, fetch).map(|(result, _)| result)
    }

    /// [`Self::query_held`], with what the plugin said of each of the
    /// result's columns.
    fn read_held(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<(QueryResult, Vec<Said>), DbError> {
        let _held = fetch.hold()?;
        let started = Instant::now();
        let eligible = fetch.reads_only && fetch.limit.is_some() && self.opened.stops_early;
        let query = if self.offers(dbdelve_plugin_protocol::RESULT_SETS) {
            Request::QuerySets {
                sql: sql.to_owned(),
                limit: fetch.limit.map(|limit| limit as u64),
            }
        } else {
            Request::Query {
                sql: sql.to_owned(),
                eligible,
            }
        };
        let leaves = sql::leaves(self.config.speaks, sql).transaction;
        let uncertain = sql::transaction_uncertain(self.config.speaks, sql);
        self.send(query, leaves, uncertain, cancel, fetch, started)
    }

    /// A query or write, sent and read under `cancel`, with the session
    /// already held. `leaves` is whether the request leaves a transaction
    /// open, where it says, and `uncertain` that it may leave one open
    /// whatever `leaves` says.
    fn send(
        &self,
        request: Request,
        leaves: Option<bool>,
        uncertain: bool,
        cancel: &CancelToken,
        fetch: Fetch,
        started: Instant,
    ) -> Result<(QueryResult, Vec<Said>), DbError> {
        let multiple = matches!(request, Request::QuerySets { .. });
        let eligible = matches!(request, Request::Query { eligible: true, .. });
        // Sent and claimed under the run's lock, so a Cancel either finds the
        // run asked before anything went out, or finds the id with its request
        // already queued ahead of the cancel's frame.
        let (in_flight, answers) = {
            let mut run = claims(cancel);
            if run.asked {
                return Err(failure("Cancelled before it was sent.".into()));
            }
            let sent = self.host.request(request)?;
            // Opening is marked once sent, ending only once answered (in
            // `read`): a request sent is only queued, and a plugin answers
            // one cancelled before it ran without running it, so a COMMIT
            // cancelled unsent or unrun leaves the user's transaction open.
            if leaves == Some(true) || uncertain {
                self.host.in_transaction.store(true, Ordering::Relaxed);
            }
            run.plugin_requests.push((self.clone(), sent.0.id));
            sent
        };
        let _claim = Claim {
            cancel,
            host: &self.host,
            id: in_flight.id,
        };
        let ends = leaves == Some(false);
        self.read(
            in_flight.id,
            &answers,
            Read::new(fetch, eligible, started, multiple),
            ends,
            ends && !uncertain,
        )
    }

    /// The user's Cancel, which may abort an open transaction, as cancelling
    /// a built-in's statement does. It stops only the statements `cancel`
    /// sent, and a `graph` read; one still waiting for the session is dropped
    /// when its turn comes. A catalog request is no run's, so no Cancel
    /// reaches it.
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        let mut run = claims(cancel);
        run.asked = true;
        for (connection, id) in &run.plugin_requests {
            connection.host.cancel(*id);
        }
        // Marked whatever it reached: one that lands as a request is answered
        // reaches nothing, and the read's next request must not go out.
        let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        if let GraphRead::Sent(id) = *graph {
            self.host.cancel(id);
        }
        *graph = GraphRead::Cancelled;
        Ok(())
    }

    pub fn catalog(&self) -> Result<Catalog, DbError> {
        if self.postgres() {
            return self.pg()?.catalog();
        }
        let Response::Catalog { schemas } = self.call(Request::Catalog)? else {
            return Err(self
                .host
                .violated("an answer to `catalog` that is not `catalog`", false));
        };
        let schemas = schemas
            .into_iter()
            .map(|schema| Schema {
                name: schema.name,
                relations: schema
                    .relations
                    .into_iter()
                    .map(|relation| Relation {
                        name: relation.name,
                        kind: match relation.kind {
                            WireKind::Table => RelationKind::Table,
                            WireKind::View => RelationKind::View,
                            WireKind::MaterializedView => RelationKind::MaterializedView,
                        },
                        partition_of: None,
                        size: None,
                        rows: None,
                        comment: None,
                    })
                    .collect(),
                routines: Vec::new(),
                sequences: Vec::new(),
            })
            .collect();
        Ok(Catalog {
            schemas,
            database: None,
            ..Default::default()
        })
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        if self.postgres() {
            return self.pg()?.structure(schema, relation);
        }
        self.described(schema, relation).map(structure_from)
    }

    /// Standard ODBC exposes no view body or complete constraint definitions.
    /// The clipboard must say exactly what this reconstruction leaves out.
    pub(super) fn ddl(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
    ) -> Result<String, DbError> {
        if self.postgres() {
            return self.pg()?.ddl(schema, relation, kind);
        }
        if self.config.plugin.id != "odbc" || kind != RelationKind::Table {
            return Err(failure(
                "This ODBC driver does not expose the object's definition.".into(),
            ));
        }
        let table = self.described(schema, relation)?;
        if table.columns.is_empty() {
            return Err(failure(
                "The driver returned no columns for this table.".into(),
            ));
        }
        let engine = self.speaks();
        let mut fields = table
            .columns
            .iter()
            .map(|column| {
                let mut field = format!(
                    "{} {}",
                    engine.quote_identifier(&column.name),
                    column.data_type
                );
                if let Some(value) = column.default.as_deref().filter(|value| !value.is_empty()) {
                    field.push_str(" DEFAULT ");
                    field.push_str(value);
                }
                if !column.nullable {
                    field.push_str(" NOT NULL");
                }
                field
            })
            .collect::<Vec<_>>();
        if !table.primary_key.is_empty() {
            let names = table
                .primary_key
                .iter()
                .map(|key| engine.quote_identifier(key))
                .collect::<Vec<_>>()
                .join(", ");
            fields.push(format!("PRIMARY KEY ({names})"));
        }
        Ok(format!(
            "-- Reconstructed from ODBC metadata. Verify types and defaults.\n-- Indexes and constraints other than the primary key are omitted.\nCREATE TABLE {} (\n    {}\n);",
            odbc_table_name(engine, schema, relation),
            fields.join(",\n    ")
        ))
    }

    /// The plugin's own answer to `structure`, its key's names as the
    /// catalog holds them.
    fn described(&self, schema: &str, relation: &str) -> Result<WireStructure, DbError> {
        let request = Request::Structure {
            schema: schema.to_owned(),
            relation: relation.to_owned(),
        };
        match self.call(request)? {
            Response::Structure(wire) => Ok(wire),
            _ => Err(self
                .host
                .violated("an answer to `structure` that is not `structure`", false)),
        }
    }

    /// Empty when the plugin did not offer `references`: nothing is sent it
    /// never listed.
    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        if self.postgres() {
            return self.pg()?.references(schema, relation);
        }
        if !self.opened.optional.iter().any(|name| name == REFERENCES) {
            return Ok(Vec::new());
        }
        let request = Request::References {
            schema: schema.to_owned(),
            relation: relation.to_owned(),
        };
        match self.call(request)? {
            Response::References { references } => Ok(references
                .into_iter()
                .map(|wire| IncomingKey {
                    schema: wire.schema,
                    table: wire.table,
                    columns: vec![wire.column],
                    referenced_columns: vec![wire.referenced_column],
                })
                .collect()),
            _ => Err(self
                .host
                .violated("an answer to `references` that is not `references`", false)),
        }
    }

    /// One non-query request, under the session like a statement, and
    /// bounded by [`catalog_deadline`], since no Cancel reaches it: once while
    /// it waits for the session, which a statement may hold for as long as
    /// the server takes, and once for the plugin's answer. The answer gets
    /// the whole deadline rather than what the wait left of it, because past
    /// it the plugin is ended and the session reset, which a request that
    /// waited its turn has done nothing to deserve.
    fn call(&self, request: Request) -> Result<Response, DbError> {
        let what = match &request {
            Request::Catalog => "catalog",
            Request::Structure { .. } => "structure",
            Request::References { .. } => "references",
            _ => "a request",
        };
        let deadline = catalog_deadline(self.config.statement_timeout);
        let Some(_session) = self.host.session_by(Instant::now() + deadline) else {
            return Err(failure(format!(
                "`{what}` waited {} s for the {} plugin's session, busy with another \
                 statement, and was not sent.",
                deadline.as_secs(),
                self.host.plugin.name
            )));
        };
        self.call_held(request, what, deadline)
    }

    fn call_held(
        &self,
        request: Request,
        what: &str,
        deadline: Duration,
    ) -> Result<Response, DbError> {
        let (_in_flight, answers) = self.host.request(request)?;
        match answers.recv_timeout(deadline) {
            Ok(Routed::Control(Response::Error {
                kind,
                message,
                position,
                lost,
                ..
            })) => Err(self.plugin_error(kind, message, position, lost)),
            Ok(Routed::Control(response)) => Ok(response),
            Ok(Routed::Data(_)) => Err(self
                .host
                .violated("data in answer to a catalog request", false)),
            Ok(Routed::Reset(_)) | Err(RecvTimeoutError::Disconnected) => {
                Err(self.host.reset_error(false))
            }
            Err(RecvTimeoutError::Timeout) => Err(self.host.end(
                format!(
                    "The {} plugin did not answer `{what}` within {} s and was stopped.",
                    self.host.plugin.name,
                    deadline.as_secs()
                ),
                false,
            )),
        }
    }

    fn plugin_error(
        &self,
        kind: ErrorKind,
        message: String,
        position: Option<u32>,
        lost: bool,
    ) -> DbError {
        if lost {
            self.host.lose_session();
        }
        match kind {
            ErrorKind::Cancelled => failure(CANCELLED.to_owned()),
            _ => DbError {
                message,
                position: position.and_then(|at| usize::try_from(at).ok()),
            },
        }
    }

    /// `ends` clears the open transaction once the statement has run, on its
    /// `end`, and `fails_ended` on a server's error, since a server ends a
    /// transaction whose COMMIT fails. Every other way out leaves it marked.
    fn read(
        &self,
        id: u64,
        answers: &Receiver<Routed>,
        mut read: Read<'_>,
        ends: bool,
        fails_ended: bool,
    ) -> Result<(QueryResult, Vec<Said>), DbError> {
        loop {
            let Ok(routed) = answers.recv() else {
                return Err(self.host.reset_error(true));
            };
            match routed {
                Routed::Data(payload) => {
                    read.data(&payload)
                        .map_err(|violation| self.host.violated(&violation, true))?;
                    if read.stop_due() {
                        self.host.send(id, Request::Stop);
                    }
                    // Only now, with every kept row handed on: a feed whose
                    // taker has stopped taking holds this back, and the plugin
                    // stops sending without the reader ever pausing.
                    let bytes = credit_cost(payload.len());
                    self.host.send(id, Request::Credit { bytes });
                }
                Routed::Control(Response::End {
                    rows,
                    rows_affected,
                    stopped,
                    messages,
                    more_sets,
                }) => {
                    if ends {
                        self.host.in_transaction.store(false, Ordering::Relaxed);
                    }
                    let end = End {
                        rows,
                        rows_affected,
                        stopped,
                        messages,
                        more_sets,
                    };
                    return read
                        .finish(end)
                        .map_err(|violation| self.host.violated(&violation, true));
                }
                Routed::Control(Response::Error {
                    kind,
                    message,
                    position,
                    lost,
                    ..
                }) => {
                    if fails_ended && kind == ErrorKind::Server && !lost {
                        self.host.in_transaction.store(false, Ordering::Relaxed);
                    }
                    let error = self.plugin_error(kind, message, position, lost);
                    // The driver's connection failed (SQLSTATE class `08`)
                    // under a statement, rather than the server answering:
                    // the statement may have run.
                    return Err(match lost && kind != ErrorKind::Cancelled {
                        true => super::lost_reply(&error.message),
                        false => error,
                    });
                }
                Routed::Control(_) => {
                    return Err(self.host.violated(
                        "an answer to a query that is neither `end` nor `error`",
                        true,
                    ));
                }
                Routed::Reset(_) => return Err(self.host.reset_error(true)),
            }
        }
    }
}

/// The plugin's graphs, one per schema of `schemas` in order, through the same
/// assembly every built-in's catalog rows go through, in the shapes
/// [`assemble_schema_graph`] names.
fn graph_from(schemas: &[String], wires: &[WireGraph]) -> Result<SchemaGraph, DbError> {
    let mut columns = Vec::new();
    let mut unique_keys = Vec::new();
    let mut foreign_keys = Vec::new();
    // Grouped by position, not name: a driver may name a constraint and an
    // index alike (Db2 names a primary key after another column's unique
    // index). The diagram uses the columns of each key without its name.
    let most = wires.iter().map(|wire| wire.unique_keys.len()).max();
    let positions: Vec<String> = (0..most.unwrap_or(0)).map(|at| at.to_string()).collect();
    for (schema, wire) in schemas.iter().zip(wires) {
        let schema = Some(schema.as_str());
        for table in &wire.tables {
            let name = Some(table.name.as_str());
            if table.columns.is_empty() {
                columns.push(vec![schema, name, None, None, None]);
            }
            for column in &table.columns {
                let nullable = match column.nullable {
                    true => "yes",
                    false => "no",
                };
                columns.push(vec![
                    schema,
                    name,
                    Some(column.name.as_str()),
                    Some(column.data_type.as_str()),
                    Some(nullable),
                ]);
            }
        }
        for (key, at) in wire.unique_keys.iter().zip(&positions) {
            let kind = match key.primary {
                true => "primary",
                false => "unique",
            };
            for column in &key.columns {
                unique_keys.push(vec![
                    schema,
                    Some(key.table.as_str()),
                    Some(at.as_str()),
                    Some(column.as_str()),
                    Some(kind),
                ]);
            }
        }
        for key in &wire.foreign_keys {
            for (column, referenced) in key.columns.iter().zip(&key.referenced_columns) {
                let row = [
                    &key.table,
                    &key.name,
                    column,
                    &key.referenced_schema,
                    &key.referenced_table,
                    referenced,
                ];
                foreign_keys.push(
                    std::iter::once(schema)
                        .chain(row.map(|cell| Some(cell.as_str())))
                        .collect(),
                );
            }
        }
    }
    assemble_schema_graph(
        schemas,
        &named(
            &[
                "table_schema",
                "table_name",
                "column_name",
                "data_type",
                "nullable",
            ],
            columns,
        )?,
        &named(
            &[
                "table_schema",
                "table_name",
                "constraint_name",
                "column_name",
                "key_kind",
            ],
            unique_keys,
        )?,
        &named(
            &[
                "table_schema",
                "table_name",
                "constraint_name",
                "column_name",
                "referenced_schema",
                "referenced_table",
                "referenced_column",
            ],
            foreign_keys,
        )?,
    )
}

/// The string the plugin is to dial: the user's own without a tunnel, and with
/// one the same string pointed at `forward`, checked to name nothing else.
fn dialled(config: &ExternalConfig, forward: Option<SocketAddr>) -> Result<String, DbError> {
    let address = match &config.options.database {
        Some(database) => {
            odbc_string::postgres_database(&config.connection, database).map_err(refused)?
        }
        None => config.connection.clone(),
    };
    match forward {
        None => Ok(address),
        Some(local) => odbc_string::through_tunnel(&address, local).map_err(refused),
    }
}

fn refused(Refusal(sentence): Refusal) -> DbError {
    failure(sentence)
}

fn claims(cancel: &CancelToken) -> MutexGuard<'_, Cancelling> {
    cancel.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A statement's request id on its run's token until it returns, unwinding
/// included.
struct Claim<'a> {
    cancel: &'a CancelToken,
    host: &'a Arc<Host>,
    id: u64,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        claims(self.cancel)
            .plugin_requests
            .retain(|(connection, id)| *id != self.id || !Arc::ptr_eq(&connection.host, self.host));
    }
}

/// A driver without schemas returns an empty TABLE_SCHEM. An empty
/// quoted identifier in its place would produce unusable CREATE TABLE SQL.
fn odbc_table_name(engine: Engine, schema: &str, table: &str) -> String {
    if schema.is_empty() {
        engine.quote_identifier(table)
    } else {
        engine.qualified(schema, table)
    }
}

/// The key goes into `constraints` in the `PRIMARY KEY (a, b)` rendering
/// `Structure::primary_key` and `row_key` read back. Names are written bare,
/// since the plugin's dialect is not known here; a column whose name holds `, `
/// cannot be told from two, so it reads back as no key and the grid stays
/// read-only rather than guess.
fn structure_from(wire: WireStructure) -> Structure {
    let constraints = match wire.primary_key.is_empty() {
        true => Vec::new(),
        false => vec![NamedDefinition {
            name: "PRIMARY KEY".into(),
            definition: format!("PRIMARY KEY ({})", wire.primary_key.join(", ")),
        }],
    };
    Structure {
        columns: wire
            .columns
            .into_iter()
            .map(|column| ColumnDefinition {
                choices: Vec::new(),
                name: column.name,
                data_type: column.data_type,
                nullable: column.nullable,
                default: column.default,
                comment: column.comment,
            })
            .collect(),
        indexes: wire
            .indexes
            .into_iter()
            .map(|index| Index {
                kind: match (index.primary, index.unique) {
                    (true, _) => IndexKind::Primary,
                    (false, true) => IndexKind::Unique,
                    (false, false) => IndexKind::Plain,
                },
                definition: format!(
                    "{}INDEX {} ({})",
                    if index.unique { "UNIQUE " } else { "" },
                    index.name,
                    index.columns.join(", ")
                ),
                name: index.name,
                columns: index.columns,
                predicate: None,
            })
            .collect(),
        constraints,
        foreign_keys: wire
            .foreign_keys
            .into_iter()
            .map(|key| ForeignKey {
                column: key.column,
                referenced_schema: key.referenced_schema,
                referenced_table: key.referenced_table,
                referenced_column: key.referenced_column,
            })
            .collect(),
        referenced_by: Vec::new(),
    }
}

/// A query's `end`, as the read takes it.
struct End {
    rows: u64,
    rows_affected: Option<u64>,
    stopped: bool,
    messages: Vec<String>,
    more_sets: u32,
}

/// One query's rows as they arrive, kept up to the limit.
struct Read<'a> {
    fetch: Fetch<'a>,
    eligible: bool,
    started: Instant,
    set: Option<(SchemaRef, Rows)>,
    result: QueryResult,
    kept: usize,
    /// Rows in the batches decoded, kept or not: what `end` may not undercount.
    seen: u64,
    /// When the kept rows reached the limit.
    filled: Option<Duration>,
    stop_sent: bool,
    multiple: bool,
    completed: Vec<QueryResult>,
}

impl<'a> Read<'a> {
    fn new(fetch: Fetch<'a>, eligible: bool, started: Instant, multiple: bool) -> Self {
        Self {
            fetch,
            eligible,
            started,
            set: None,
            result: QueryResult::default(),
            kept: 0,
            seen: 0,
            filled: None,
            stop_sent: false,
            multiple,
            completed: vec![],
        }
    }

    /// One data frame: the result set's schema, then its batches. `Err` is
    /// the violation in it.
    fn data(&mut self, payload: &[u8]) -> Result<(), String> {
        if self.multiple
            && let Some(count) = dbdelve_plugin_protocol::preceding_rows(payload)
        {
            if self.set.is_none()
                || self.completed.len() + 1 >= dbdelve_plugin_protocol::MAX_RESULT_SETS
            {
                return Err("unexpected result set boundary".into());
            }
            self.finish_rows(count, false)?;
            self.completed.push(std::mem::take(&mut self.result));
            // The live feed belongs to the first grid. Subsequent sets
            // live in QueryResult::rest, just like the native drivers.
            self.fetch.feed = None;
            self.set = None;
            self.kept = 0;
            self.seen = 0;
            self.filled = None;
            return Ok(());
        }
        let Some((schema, rows)) = &mut self.set else {
            let schema = decode_schema(payload).map_err(|violation| violation.to_string())?;
            let rows = Rows::new(&schema);
            if let Some(feed) = self.fetch.feed {
                feed.begin(rows.columns().to_vec());
            }
            self.result.columns = rows.columns().to_vec();
            self.set = Some((schema, rows));
            return Ok(());
        };
        let room = self
            .fetch
            .limit
            .map_or(usize::MAX, |limit| limit.saturating_sub(self.kept));
        // In flight when `stop` went: the plugin's `end` counts these rows,
        // so they are dropped without decoding.
        if room == 0 {
            return Ok(());
        }
        let batch = decode_batch(schema, payload).map_err(|violation| violation.to_string())?;
        self.seen += batch.num_rows() as u64;
        let batch = batch.slice(0, batch.num_rows().min(room));
        let (feed, result) = (self.fetch.feed, &mut self.result);
        // Decoding validated every buffer, but the formatters are arrow's, and
        // a panic in them is the plugin's data, never DBDelve's crash.
        let pushed = panic::catch_unwind(AssertUnwindSafe(|| {
            rows.push_batch(&batch, |row| {
                result.bytes += row.text_len();
                match feed {
                    Some(feed) => feed.push(row),
                    None => result.rows.push(row),
                }
            })
        }))
        .map_err(|_| "result data that made rendering panic".to_owned())?;
        pushed.map_err(|error| error.message)?;
        self.kept += batch.num_rows();
        if batch.num_rows() > 0 && self.fetch.limit == Some(self.kept) {
            self.filled = Some(self.started.elapsed());
            if let Some(feed) = self.fetch.feed {
                feed.fill();
            }
        }
        Ok(())
    }

    /// Legacy queries use a single Stop message. QuerySets applies the
    /// cap independently to each set in the bridge.
    fn stop_due(&mut self) -> bool {
        let due = !self.multiple
            && !self.stop_sent
            && self.fetch.limit.is_some_and(|limit| self.kept >= limit);
        self.stop_sent |= due;
        due
    }

    fn finish_rows(&mut self, rows: u64, stopped: bool) -> Result<(), String> {
        // Short of the limit every row the statement made has arrived, so the
        // count must match exactly; past it, rows were dropped unread and it
        // can only be larger. Trusting it otherwise shows a cut result whole.
        let reached = self.fetch.limit.is_some_and(|limit| self.kept >= limit);
        if rows < self.seen || (!reached && rows > self.seen) {
            return Err(format!(
                "`end` counting {} rows where {} arrived",
                rows, self.seen
            ));
        }
        let capped = !stopped && reached && rows > self.kept as u64;
        self.result.capped_from = capped.then(|| usize::try_from(rows).unwrap_or(usize::MAX));
        self.result.stopped = stopped.then_some(Stopped::AtLimit);
        self.result.elapsed = match self.filled {
            Some(filled) if capped || stopped => filled,
            _ => self.started.elapsed(),
        };
        Ok(())
    }

    /// The result, timed as Postgres's is: to the last kept row when rows
    /// past the limit came after it. `Err` is a plugin claiming to have ended
    /// early a statement it was never allowed to.
    fn finish(mut self, end: End) -> Result<(QueryResult, Vec<Said>), String> {
        if end.stopped && !(self.eligible && self.stop_sent) {
            return Err("`end` saying it stopped a statement it was not asked to stop".into());
        }
        self.finish_rows(end.rows, end.stopped)?;
        if !self.completed.is_empty() {
            if self.set.is_none() {
                return Err("missing schema after a result set boundary".into());
            }
            self.completed.push(self.result);
            let mut sets = self.completed.into_iter();
            self.result = sets.next().expect("there is a completed result");
            self.result.rest = sets.collect();
            self.set = None;
        }
        self.result.rows_affected = end.rows_affected;
        self.result.messages = end.messages;
        // Legacy plugins and a query over the set cap report omissions.
        if self.multiple && end.more_sets > 0 {
            self.result.note_result_set_limit(end.more_sets as usize);
        } else if end.more_sets > 0 {
            let sets = match end.more_sets {
                1 => "set",
                _ => "sets",
            };
            self.result.messages.push(format!(
                "{} more result {sets} followed, which the plugin did not send.",
                end.more_sets
            ));
        }
        let said = self
            .set
            .as_ref()
            .map(|(_, rows)| rows.said().to_vec())
            .unwrap_or_default();
        Ok((self.result, said))
    }
}

/// How long a catalog, structure or references request may take before the
/// plugin is ended. These are no run's, so no Cancel reaches them, and a
/// driver wedged in one would hold the session until disconnect. A plugin is
/// handed the statement timeout for its catalog calls too, so past it the
/// grace covers only a driver that ignores it; with no timeout the bound is
/// generous, because listing a large catalog is slow without being stuck.
fn catalog_deadline(statement_timeout: u32) -> Duration {
    match statement_timeout {
        0 => CATALOG_BOUND,
        seconds => Duration::from_secs(seconds.into()) + CANCEL_DEADLINE,
    }
}

const CATALOG_BOUND: Duration = Duration::from_secs(300);

/// One step of opening: its answer, or the error that ends the open. A plugin
/// that dies on the way is reported with its stderr, since a missing driver
/// library says why there and nowhere else.
fn ask(host: &Host, request: Request, what: &str, deadline: Duration) -> Result<Response, DbError> {
    let (_, answers) = host.request(request).map_err(|_| host.startup_error())?;
    match answers.recv_timeout(deadline) {
        Ok(Routed::Control(Response::Error { message, .. })) => Err(failure(message)),
        Ok(Routed::Control(response)) => Ok(response),
        Ok(Routed::Data(_)) => Err(unexpected(host, what)),
        Ok(Routed::Reset(_)) | Err(RecvTimeoutError::Disconnected) => Err(host.startup_error()),
        Err(RecvTimeoutError::Timeout) => {
            host.kill();
            Err(failure(format!(
                "The {} plugin did not answer `{what}` within {} s.",
                host.plugin.name,
                deadline.as_secs()
            )))
        }
    }
}

fn unexpected(host: &Host, what: &str) -> DbError {
    host.kill();
    failure(format!(
        "The {} plugin answered `{what}` with something protocol {PROTOCOL} does not allow there.",
        host.plugin.name
    ))
}

/// The writes a statement DBDelve wrote asks a plugin to run, or `None` for a
/// read. A write the built-in gate admits but a plugin's does not (a draft's
/// shapes, a NULL term) is refused rather than sent as a query, where it would
/// run outside the driver's transaction and the plugin's own guard.
fn plugin_writes(speaks: Engine, text: &str) -> Result<Option<Vec<String>>, DbError> {
    match sql::plugin_generated_writes(speaks, text) {
        Some(statements) => Ok(Some(statements)),
        None if sql::generated_writes(speaks, text).is_some() => Err(DbError {
            message: "dbdelve refused to run a statement it wrote itself: a plugin connection \
                      does not take this write."
                .into(),
            position: None,
        }),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use dbdelve_plugin_protocol::limits::CLOSE_GRACE;

    use super::*;
    use crate::db::Feed;

    #[test]
    fn odbc_copy_ddl_omits_an_absent_schema_and_quotes_each_name() {
        assert_eq!(
            odbc_table_name(Engine::Generic, "", "shipping"),
            r#""shipping""#
        );
        assert_eq!(odbc_table_name(Engine::Generic, "", "a\"b"), r#""a""b""#);
        assert_eq!(
            odbc_table_name(Engine::Generic, "warehouse", "shipping"),
            r#""warehouse"."shipping""#
        );
    }

    fn config() -> ExternalConfig {
        ExternalConfig {
            options: Default::default(),
            plugin: echo::plugin(),
            speaks: Engine::Postgres,
            connection: "DSN=echo".to_owned(),
            user: "someone@example.com".to_owned(),
            password: String::new(),
            statement_timeout: 0,
            ssm: None,
            proxy: None,
            kubernetes: None,
            ssh: None,
        }
    }

    fn open_with(env: &[(&str, &str)]) -> Result<Connection, DbError> {
        open_as(&config(), env)
    }

    fn open_as(config: &ExternalConfig, env: &[(&str, &str)]) -> Result<Connection, DbError> {
        let plugin = echo::plugin();
        let mut command = Command::new(&plugin.executable);
        command.envs(env.iter().copied());
        Connection::handshake(Host::spawn(plugin, command)?, config, || Ok(None))
    }

    fn gone_within(pid: u32, deadline: Duration) -> bool {
        let start = Instant::now();
        while echo::alive(pid) {
            if start.elapsed() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[test]
    fn open_answers_and_dropping_the_last_handle_ends_the_process() {
        let connection = Connection::open(&config()).unwrap();
        assert_eq!(
            *connection.opened(),
            Opened {
                dbms_name: "Echo".to_owned(),
                dbms_version: env!("CARGO_PKG_VERSION").to_owned(),
                driver: "dbdelve-echo".to_owned(),
                stops_early: true,
                optional: vec![
                    "references".to_owned(),
                    "write".to_owned(),
                    "graph".to_owned()
                ],
            }
        );
        let pid = connection.host.pid().unwrap();
        assert!(echo::alive(pid));

        let clone = connection.clone();
        drop(connection);
        assert!(echo::alive(pid), "a clone still holds the connection");
        drop(clone);
        assert!(gone_within(pid, CLOSE_GRACE + Duration::from_secs(1)));
    }

    /// Echo takes a moment over `close` and exits on EOF, so it writes its
    /// marker only if stdin stayed open until it was about to answer.
    #[test]
    fn a_close_is_answered_before_the_plugin_reads_the_end_of_its_stdin() {
        let marker =
            std::env::temp_dir().join(format!("dbdelve-echo-closed-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let connection = open_with(&[("DBDELVE_ECHO_CLOSED", marker.to_str().unwrap())]).unwrap();
        let pid = connection.host.pid().unwrap();
        drop(connection);
        assert!(gone_within(pid, CLOSE_GRACE + Duration::from_secs(1)));
        let answered = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(answered, "echo read EOF before it had answered `close`");
    }

    fn through_the_engine_enum(config: ExternalConfig) -> crate::db::Connection {
        crate::db::Connection::open(crate::db::ConnectionConfig::External(config)).unwrap()
    }

    fn one_cell(result: &QueryResult) -> String {
        result.rows[0].get(0).unwrap().to_owned()
    }

    #[test]
    fn a_plugin_connection_answers_through_the_engine_enum() {
        let connection = through_the_engine_enum(config());
        let cancel = crate::db::CancelToken::default();
        let read = connection
            .query("rows 10", &cancel, Fetch::default())
            .unwrap();
        assert_eq!(read.rows.len(), 10);
        let preview = connection
            .generated("rows 10", &cancel, None, Some(3))
            .unwrap();
        assert_eq!(preview.rows.len(), 3);
        assert!(
            !connection
                .catalog(&crate::db::Shown::everything())
                .unwrap()
                .schemas
                .is_empty()
        );
        for result in [&read, &preview] {
            assert!(result.edit.is_none());
            assert_eq!(
                result.read_only_reason.as_deref(),
                Some(crate::sql::Unread::Unparsed.reason())
            );
        }
        assert_eq!(connection.reported_dbms(), Some("Echo"));
        assert!(connection.stops_at_limit());
    }

    fn speaking(speaks: Engine) -> crate::db::Connection {
        through_the_engine_enum(ExternalConfig { speaks, ..config() })
    }

    fn read(connection: &crate::db::Connection, sql: &str) -> QueryResult {
        connection
            .query(sql, &CancelToken::default(), Fetch::default())
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    #[test]
    fn a_preview_and_a_query_of_a_keyed_table_name_their_rows_by_its_key() {
        let connection = speaking(Engine::Postgres);
        let preview = connection
            .generated(
                "SELECT * FROM \"main\".\"accounts\" LIMIT 10",
                &CancelToken::default(),
                None,
                None,
            )
            .unwrap();
        let typed = read(&connection, "SELECT ID, Label FROM Main.Accounts");
        for result in [preview, typed] {
            let edit = result
                .edit
                .unwrap_or_else(|| panic!("{:?}", result.read_only_reason));
            assert_eq!(
                (edit.schema.as_str(), edit.table.as_str()),
                ("main", "accounts")
            );
            assert_eq!(edit.columns, [Some("id".into()), Some("label".into())]);
            assert_eq!(edit.keys, [0]);
        }
    }

    #[test]
    fn generic_sql_finds_the_one_table_a_bare_name_folds_to() {
        let connection = speaking(Engine::Generic);
        let items = read(&connection, "SELECT id, label FROM main.items")
            .edit
            .unwrap();
        assert_eq!(
            (items.schema.as_str(), items.table.as_str()),
            ("MAIN", "ITEMS")
        );
        assert_eq!(items.columns, [Some("ID".into()), Some("LABEL".into())]);
        let accounts = read(&connection, "SELECT * FROM main.accounts")
            .edit
            .unwrap();
        assert_eq!(accounts.schema, "main");
        let cased = read(&connection, "SELECT id, Label FROM \"main\".Cased")
            .edit
            .unwrap();
        assert_eq!(
            (cased.table.as_str(), cased.columns.as_slice()),
            ("Cased", &[Some("id".into()), Some("Label".into())][..])
        );
    }

    #[test]
    fn rows_whose_table_or_key_is_in_doubt_stay_read_only_and_say_why() {
        let connection = speaking(Engine::Generic);
        for (sql, starts) in [
            ("SELECT * FROM accounts", "Name the table with its schema"),
            (
                "SELECT * FROM main.both",
                "Both main.both and MAIN.BOTH exist",
            ),
            (
                "SELECT * FROM main.Cased",
                "Both main.Cased and MAIN.CASED exist",
            ),
            (
                "SELECT * FROM main.keyless",
                "main.keyless has no primary key",
            ),
            (
                "SELECT label FROM main.accounts",
                "The key column id is not among",
            ),
            (
                "SELECT * FROM main.inexact",
                "The driver does not read the key column id",
            ),
            (
                "SELECT id, upper(label) FROM main.accounts",
                "Only rows selected as",
            ),
            (
                "SELECT id, label FROM main.mixed",
                "mixed has both a column label and a column LABEL",
            ),
        ] {
            let result = read(&connection, sql);
            assert!(result.edit.is_none(), "{sql}");
            let reason = result.read_only_reason.unwrap_or_default();
            assert!(reason.starts_with(starts), "{sql}: {reason}");
        }
    }

    #[test]
    fn a_dialect_not_proven_through_a_plugin_or_a_plugin_without_write_reads_only() {
        let reason = |connection: &crate::db::Connection| {
            read(connection, "SELECT * FROM main.accounts").read_only_reason
        };
        let mysql = speaking(Engine::MySql);
        assert_eq!(reason(&mysql), unwritable(Engine::MySql));
        let refused = mysql
            .generated(
                &update_batch(Engine::MySql, &["1"]),
                &CancelToken::default(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(Some(refused.message), unwritable(Engine::MySql));
        let plain = open_with(&[("DBDELVE_ECHO_PLAIN", "1")]).unwrap();
        let result = plain
            .query(
                "SELECT * FROM main.accounts",
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap();
        assert!(result.edit.is_none());
        assert_eq!(
            result.read_only_reason.as_deref(),
            Some("This version of the Echo plugin cannot save edits, so these rows are read-only.")
        );
    }

    fn update_batch(engine: Engine, ids: &[&str]) -> String {
        use crate::result_grid::{NewValue, PendingRow};
        let rows: Vec<PendingRow> = ids
            .iter()
            .map(|id| PendingRow {
                schema: "main".into(),
                table: "accounts".into(),
                sets: vec![("label".into(), NewValue::Value("new".into()))],
                keys: vec![("id".into(), (*id).into())],
                ..PendingRow::default()
            })
            .collect();
        let batch = crate::sql::update_batch(engine, &rows).unwrap();
        assert!(crate::sql::is_generated_write_on(engine, &batch), "{batch}");
        batch
    }

    fn last(connection: &crate::db::Connection) -> String {
        one_cell(&read(connection, "last"))
    }

    #[test]
    fn a_batch_of_writes_is_one_write_request_without_its_brackets() {
        let connection = speaking(Engine::Generic);
        let batch = update_batch(Engine::Generic, &["1", "2"]);
        assert!(batch.starts_with("BEGIN;"), "{batch}");
        let written = connection
            .generated(&batch, &CancelToken::default(), None, None)
            .unwrap();
        assert_eq!(written.rows_affected, Some(2));
        assert_eq!(
            last(&connection),
            "UPDATE \"main\".\"accounts\" SET \"label\" = 'new' WHERE \"id\" = '1'\n\
             UPDATE \"main\".\"accounts\" SET \"label\" = 'new' WHERE \"id\" = '2'"
        );

        let postgres = speaking(Engine::Postgres);
        let delete =
            crate::sql::delete_row(Engine::Postgres, "main", "accounts", &[("id", "1")], &[])
                .unwrap();
        let deleted = postgres
            .generated(&delete, &CancelToken::default(), None, None)
            .unwrap();
        assert_eq!(deleted.rows_affected, Some(1));
        assert_eq!(last(&postgres), delete.trim_end_matches(';'));
    }

    #[test]
    fn a_write_the_plugin_gate_refuses_is_refused_unsent_not_run_as_a_query() {
        let connection = speaking(Engine::Postgres);
        read(&connection, "pid");
        let null = "DELETE FROM \"main\".\"accounts\" WHERE \"id\" = '2' AND \"b\" IS NULL";
        assert!(crate::sql::generated_writes(Engine::Postgres, null).is_some());

        let error = connection
            .generated(null, &CancelToken::default(), None, None)
            .unwrap_err();

        assert!(
            error.message.starts_with("dbdelve refused"),
            "{}",
            error.message
        );
        assert_eq!(last(&connection), "pid", "nothing reached the plugin");
    }

    #[test]
    fn a_write_that_changes_no_row_saves_nothing_and_says_so() {
        let connection = speaking(Engine::Postgres);
        let batch = update_batch(Engine::Postgres, &["1", "missing"]);
        let error = connection
            .generated(&batch, &CancelToken::default(), None, None)
            .unwrap_err();
        assert_eq!(
            error.message,
            "Statement 2 changed 0 rows, so nothing was saved."
        );
        assert!(!connection.is_lost());
    }

    #[test]
    fn a_write_waits_for_the_users_own_transaction_to_end() {
        let connection = speaking(Engine::Postgres);
        let batch = update_batch(Engine::Postgres, &["1"]);
        let write = || connection.generated(&batch, &CancelToken::default(), None, None);
        for end in ["commit", "rollback"] {
            read(&connection, "begin");
            let refused = write().unwrap_err();
            assert_eq!(
                refused.message,
                "Commit or roll back the open transaction first: an edit through a plugin driver \
                 runs as a transaction of its own, so nothing was sent."
            );
            assert_eq!(last(&connection), "begin");
            read(&connection, end);
            assert_eq!(write().unwrap().rows_affected, Some(1));
        }
    }

    #[test]
    fn an_opening_sqlparser_cannot_read_refuses_writes_until_it_ends() {
        let connection = speaking(Engine::Postgres);
        let batch = update_batch(Engine::Postgres, &["1"]);
        let write = || connection.generated(&batch, &CancelToken::default(), None, None);
        let _ = connection.query(
            "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ WRITE DEFERRABLE",
            &CancelToken::default(),
            Fetch::default(),
        );
        let refused = write().unwrap_err();
        assert!(
            refused.message.starts_with("Commit or roll back"),
            "{refused}"
        );
        read(&connection, "rollback");
        assert_eq!(write().unwrap().rows_affected, Some(1));
    }

    #[test]
    fn a_transaction_block_failing_part_way_refuses_writes() {
        let connection = speaking(Engine::Postgres);
        let batch = update_batch(Engine::Postgres, &["1"]);
        let write = || connection.generated(&batch, &CancelToken::default(), None, None);
        let failed = connection
            .query(
                "begin; update t set a = 1; commit",
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap_err();
        assert!(failed.message.starts_with("echo does not know"), "{failed}");
        let refused = write().unwrap_err();
        assert!(
            refused.message.starts_with("Commit or roll back"),
            "{refused}"
        );
        read(&connection, "rollback");
        assert_eq!(write().unwrap().rows_affected, Some(1));
    }

    #[test]
    fn a_commit_cancelled_unsent_leaves_writes_refused() {
        let connection = speaking(Engine::Postgres);
        read(&connection, "begin");
        let cancelled = CancelToken::alongside();
        connection.cancel(&cancelled).unwrap();
        let unsent = connection
            .query("commit", &cancelled, Fetch::default())
            .unwrap_err();
        assert_eq!(unsent.message, "Cancelled before it was sent.");
        let batch = update_batch(Engine::Postgres, &["1"]);
        let refused = connection
            .generated(&batch, &CancelToken::default(), None, None)
            .unwrap_err();
        assert!(
            refused.message.starts_with("Commit or roll back"),
            "{refused}"
        );
        assert_eq!(last(&connection), "begin");
    }

    /// Sent is only queued: a plugin answers a COMMIT cancelled before it ran
    /// without running it, and the user's transaction is still open.
    #[test]
    fn a_commit_cancelled_before_it_ran_leaves_writes_refused() {
        let connection = open_with(&[("DBDELVE_ECHO_HELD_ENDS", "1")]).unwrap();
        connection
            .query("begin", &CancelToken::default(), Fetch::default())
            .unwrap();
        let (error, _) = cancelled(&connection, "commit", Duration::from_millis(200));
        assert!(error.message.starts_with(CANCELLED), "{error}");
        let refused = connection
            .generated(
                &update_batch(Engine::Postgres, &["1"]),
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap_err();
        assert!(
            refused.message.starts_with("Commit or roll back"),
            "{refused}"
        );
        let last = connection
            .query("last", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(cell(&last), Some("commit"));
    }

    #[test]
    fn a_write_the_plugin_did_not_offer_is_never_sent() {
        let connection = open_with(&[("DBDELVE_ECHO_PLAIN", "1")]).unwrap();
        connection
            .query("echo before", &CancelToken::default(), Fetch::default())
            .unwrap();
        let error = connection
            .generated(
                &update_batch(Engine::Postgres, &["1"]),
                &CancelToken::default(),
                Fetch::default(),
            )
            .unwrap_err();
        assert_eq!(
            error.message,
            "This version of the Echo plugin cannot save edits, so nothing was sent."
        );
        let last = connection
            .query("last", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(cell(&last), Some("echo before"));
    }

    #[test]
    fn statements_alongside_share_the_process_and_a_session_apart_starts_its_own() {
        let connection = through_the_engine_enum(config());
        let crate::db::Connection::External(inner) = &connection else {
            panic!("not a plugin connection");
        };
        let own = inner.host.pid().unwrap().to_string();
        let alongside = connection
            .query_alongside(
                "pid",
                &crate::db::CancelToken::alongside(),
                Fetch::default(),
                true,
            )
            .unwrap();
        assert_eq!(one_cell(&alongside), own);
        let apart = connection.apart().unwrap();
        let theirs = apart
            .query("pid", &crate::db::CancelToken::default(), Fetch::default())
            .unwrap();
        assert_ne!(one_cell(&theirs), own);
    }

    #[test]
    fn the_read_only_hold_is_the_dialects_own_statement_as_written() {
        for (speaks, sent) in [
            (Engine::Postgres, "SET default_transaction_read_only = on"),
            (Engine::MySql, "SET SESSION TRANSACTION READ ONLY"),
            // Holds nothing, so sends nothing; the gate asks for Read-write
            // for what it cannot read instead.
            (Engine::Generic, ""),
        ] {
            let connection = through_the_engine_enum(ExternalConfig { speaks, ..config() });
            connection.set_read_only(true).unwrap();
            let last = connection
                .query("last", &crate::db::CancelToken::default(), Fetch::default())
                .unwrap();
            assert_eq!(one_cell(&last), sent, "{speaks:?}");
        }
    }

    #[test]
    fn a_hold_that_fails_loses_the_session_rather_than_run_unheld() {
        let connection = open_with(&[("DBDELVE_ECHO_REFUSE_SET", "1")]).unwrap();
        let error = connection.set_read_only(true).err().unwrap();
        assert_eq!(error.message, "echo refused the setting, as asked");
        assert!(connection.is_lost());
        assert!(
            connection
                .query("rows 1", &CancelToken::default(), Fetch::default())
                .is_err()
        );

        // Failing to let go leaves the server held tighter than asked, which
        // costs nothing the gate relies on.
        let connection = open_with(&[("DBDELVE_ECHO_REFUSE_SET", "1")]).unwrap();
        assert!(connection.set_read_only(false).is_err());
        assert!(!connection.is_lost());
    }

    #[test]
    fn a_dialect_no_plugin_can_hold_is_refused_before_anything_starts() {
        for speaks in [Engine::ClickHouse, Engine::MongoDb, Engine::Redis] {
            let error = Connection::open(&ExternalConfig { speaks, ..config() })
                .err()
                .unwrap();
            assert_eq!(
                error.message,
                format!(
                    "{}'s SQL cannot be spoken through a plugin driver.",
                    speaks.label()
                )
            );
        }
    }

    #[test]
    fn a_silent_reconnect_is_refused_only_where_a_hold_would_be_dropped() {
        let reconnecting = |speaks| ExternalConfig {
            speaks,
            connection: "DSN=echo;AUTO_RECONNECT=1".into(),
            ..config()
        };
        for speaks in [Engine::MySql, Engine::Postgres] {
            let error = Connection::open(&reconnecting(speaks)).err().unwrap();
            assert!(
                error.message.starts_with("AUTO_RECONNECT"),
                "{}",
                error.message
            );
        }
        Connection::open(&reconnecting(Engine::Generic)).unwrap();
    }

    #[test]
    fn the_plugin_dials_the_stored_string_or_its_rewrite_through_the_tunnel() {
        let config = ExternalConfig {
            connection: "DRIVER=Db2;HOSTNAME=db.example;PORT=50000;UID=a".into(),
            ..config()
        };
        let local = "127.0.0.1:61234".parse().unwrap();
        assert_eq!(dialled(&config, None).unwrap(), config.connection);
        assert_eq!(
            dialled(&config, Some(local)).unwrap(),
            "DRIVER=Db2;HOSTNAME=127.0.0.1;PORT=61234;UID=a"
        );
        let dsn = ExternalConfig {
            connection: "Db2Dev".into(),
            ..config
        };
        assert_eq!(dialled(&dsn, None).unwrap(), "Db2Dev");
        let refused = dialled(&dsn, Some(local)).err().unwrap();
        assert!(
            refused.message.starts_with("A DSN keeps"),
            "{}",
            refused.message
        );
    }

    /// Neither the SSH host nor the plugin's executable exists, so any error
    /// but the refusal would mean one of them was started first.
    #[test]
    fn a_string_the_tunnel_cannot_route_is_refused_before_ssh_or_the_plugin_starts() {
        let plugin = Box::leak(Box::new(Plugin {
            id: "echo".to_owned(),
            name: "Echo".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            executable: echo::plugin().executable.with_file_name("dbdelve-nowhere"),
        }));
        let config = ExternalConfig {
            plugin,
            connection: "Db2Dev".into(),
            ssm: None,
            ssh: Some(SshTunnel {
                host: "unreachable.invalid".into(),
                ..SshTunnel::default()
            }),
            ..config()
        };
        let error = Connection::open(&config).err().unwrap();
        assert!(
            error
                .message
                .starts_with("A DSN keeps its server's address"),
            "{}",
            error.message
        );
        assert_eq!(
            crate::db::ConnectionConfig::External(config).ssh(),
            Some(&SshTunnel {
                host: "unreachable.invalid".into(),
                ..SshTunnel::default()
            })
        );
    }

    #[test]
    fn a_config_never_prints_its_secrets() {
        let config = ExternalConfig {
            connection: "DSN=echo;PWD=hunter2".to_owned(),
            password: "hunter3".to_owned(),
            ..config()
        };
        let printed = format!("{config:?}");
        assert!(!printed.contains("hunter"), "{printed}");
    }

    #[test]
    fn an_optional_message_only_one_side_lists_is_not_negotiated() {
        let connection = open_with(&[("DBDELVE_ECHO_PLAIN", "1")]).unwrap();
        assert!(connection.opened().optional.is_empty());
    }

    #[test]
    fn a_protocol_mismatch_fails_the_open_naming_both() {
        let error = open_with(&[("DBDELVE_ECHO_PROTOCOL", "99")]).err().unwrap();
        assert_eq!(
            error.message,
            "The Echo plugin speaks protocol 99; this DBDelve speaks 1."
        );
    }

    #[test]
    fn a_plugin_that_dies_before_hello_says_why_through_its_stderr() {
        let said = "libodbc.so.2: cannot open shared object file";
        let error = open_with(&[("DBDELVE_ECHO_STDERR", said)]).err().unwrap();
        assert_eq!(
            error.message,
            format!("The Echo plugin could not start: {said}")
        );
    }

    #[test]
    fn a_missing_executable_fails_the_open() {
        let plugin = Box::leak(Box::new(Plugin {
            id: "echo".to_owned(),
            name: "Echo".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            executable: echo::plugin().executable.with_file_name("dbdelve-nowhere"),
        }));
        let error = Connection::open(&ExternalConfig { plugin, ..config() })
            .err()
            .unwrap();
        assert!(
            error
                .message
                .starts_with("The Echo plugin could not start: "),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_violation_after_open_is_a_reset_and_ends_the_process() {
        for statement in ["garbage", "oversize", "empty"] {
            let connection = Connection::open(&config()).unwrap();
            let pid = connection.host.pid().unwrap();
            let query = Request::Query {
                sql: statement.to_owned(),
                eligible: false,
            };
            let (_, answers) = connection.host.request(query).unwrap();
            let Ok(Routed::Reset(cause)) = answers.recv_timeout(Duration::from_secs(5)) else {
                panic!("{statement}: no reset");
            };
            assert!(
                cause.starts_with("The Echo plugin broke protocol 1 ("),
                "{statement}: {cause}"
            );
            assert!(connection.is_lost());
            assert!(
                !echo::alive(pid),
                "{statement}: the plugin outlived its reset"
            );

            let again = connection.host.request(Request::Catalog).err().unwrap();
            assert!(
                again.message.starts_with(&format!(
                    "{cause} The connection was reset: any open transaction"
                )),
                "{statement}: {}",
                again.message
            );
            assert!(!again.message.contains("committed is unknown"));
            let running = connection.host.reset_error(true).message;
            assert!(
                running.ends_with("Whether the statement that was running committed is unknown.")
            );
        }
    }

    /// Past the window echo waits for grants, so reaching `end` proves each
    /// one was counted and none was spent before the reader knew of it.
    #[test]
    fn a_read_larger_than_the_window_flows_on_granted_credit() {
        use dbdelve_plugin_protocol::limits::WINDOW;

        let connection = Connection::open(&config()).unwrap();
        let query = Request::Query {
            sql: "rows 1000000".to_owned(),
            eligible: false,
        };
        let (in_flight, answers) = connection.host.request(query).unwrap();
        let id = in_flight.id;
        let mut received = 0;
        let rows = loop {
            match answers.recv_timeout(Duration::from_secs(10)).unwrap() {
                Routed::Data(payload) => {
                    received += payload.len() as u64;
                    let bytes = credit_cost(payload.len());
                    connection.host.send(id, Request::Credit { bytes });
                }
                Routed::Control(Response::End { rows, .. }) => break rows,
                Routed::Control(other) => panic!("{other:?}"),
                Routed::Reset(cause) => panic!("{cause}"),
            }
        };
        assert_eq!(rows, 1_000_000);
        assert!(
            received > 2 * WINDOW,
            "{received} bytes never needed a grant"
        );
        assert!(!connection.is_lost());
    }

    #[test]
    fn data_beyond_credit_is_a_reset() {
        let connection = Connection::open(&config()).unwrap();
        let query = Request::Query {
            sql: "flood".to_owned(),
            eligible: false,
        };
        let (_, answers) = connection.host.request(query).unwrap();
        let cause = loop {
            match answers.recv_timeout(Duration::from_secs(10)).unwrap() {
                Routed::Data(_) => {}
                Routed::Reset(cause) => break cause,
                Routed::Control(other) => panic!("{other:?}"),
            }
        };
        assert!(cause.contains("of credit left"), "{cause}");
        assert!(connection.is_lost());
    }

    /// The grandchild holds stdout open for 20 s, so only the exit itself can
    /// tell the caller in time.
    #[test]
    fn a_plugin_that_exits_is_a_reset_even_while_its_stdout_stays_open() {
        let connection = Connection::open(&config()).unwrap();
        let started = Instant::now();
        let error = connection
            .query("orphan", &CancelToken::default(), Fetch::default())
            .err()
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(
            error.message.contains("The Echo plugin stopped ("),
            "{}",
            error.message
        );
        assert!(error.message.ends_with("committed is unknown."));
        // Gone mid-statement: the reply was lost, not refused.
        assert!(error.lost_reply(), "{}", error.message);
        assert!(connection.is_lost());
        let again = connection.catalog().unwrap_err();
        assert!(again.message.contains("The connection was reset"));
    }

    #[test]
    fn a_crash_mid_frame_is_a_stop_with_its_status_not_a_violation() {
        let connection = Connection::open(&config()).unwrap();
        let error = connection
            .query("cut", &CancelToken::default(), Fetch::default())
            .err()
            .unwrap();
        assert!(
            error.message.contains("The Echo plugin stopped ("),
            "{}",
            error.message
        );
        assert!(error.message.contains('4'), "{}", error.message);
    }

    #[test]
    fn a_catalog_answer_out_of_place_says_nothing_of_a_commit() {
        let connection = open_with(&[]).unwrap();
        let error = connection.host.violated("a test's violation", false);
        assert!(
            error
                .message
                .contains("broke protocol 1 (a test's violation)")
        );
        assert!(!error.message.contains("committed is unknown"));
    }

    #[test]
    fn an_exit_after_open_is_reported_with_its_status() {
        let connection = Connection::open(&config()).unwrap();
        let query = Request::Query {
            sql: "exit 3".to_owned(),
            eligible: false,
        };
        let (_, answers) = connection.host.request(query).unwrap();
        let Ok(Routed::Reset(cause)) = answers.recv_timeout(Duration::from_secs(5)) else {
            panic!("no reset");
        };
        // ExitStatus's own wording differs on Windows; the prefix is ours.
        assert!(cause.starts_with("The Echo plugin stopped ("), "{cause}");
        assert!(cause.contains('3'), "{cause}");
        assert!(connection.is_lost());
    }

    fn capped(limit: usize, reads_only: bool) -> Fetch<'static> {
        Fetch {
            limit: Some(limit),
            reads_only,
            ..Fetch::default()
        }
    }

    fn cell(result: &QueryResult) -> Option<&str> {
        result.rows.first()?.get(0)
    }

    #[test]
    fn every_row_arrives_in_order_with_its_nulls() {
        let connection = Connection::open(&config()).unwrap();
        let result = connection
            .query("rows 10000", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(result.rows.len(), 10_000);
        for (n, row) in (1..).zip(&result.rows) {
            assert_eq!(row.get(0), Some(n.to_string().as_str()));
            let label = (n % 7 != 0).then(|| format!("row {n}"));
            assert_eq!(row.get(1), label.as_deref(), "row {n}");
        }
        assert_eq!(
            result
                .columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["n", "label"]
        );
        assert_eq!((result.capped_from, result.stopped), (None, None));
        assert!(result.edit.is_none() && result.read_only_reason.is_some());

        let typed = "echo SELECT 'a' -- x";
        let result = connection
            .query(typed, &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(cell(&result), Some(typed));
    }

    #[test]
    fn rows_go_to_the_feed_when_there_is_one() {
        let connection = Connection::open(&config()).unwrap();
        let feed = Feed::default();
        let fetch = Fetch {
            feed: Some(&feed),
            ..capped(1500, false)
        };
        let result = connection
            .query("rows 3000", &CancelToken::default(), fetch)
            .unwrap();
        assert!(result.rows.is_empty());
        let fed = feed.take();
        assert_eq!(fed.rows.len(), 1500);
        assert_eq!(fed.columns.len(), 2);
        assert!(fed.filled.is_some());
        assert_eq!(result.capped_from, Some(3000));
    }

    #[test]
    fn the_row_limit_stops_an_eligible_read() {
        let connection = Connection::open(&config()).unwrap();
        assert!(connection.stops_at_limit());
        let started = Instant::now();
        let result = connection
            .query("rows 1000000", &CancelToken::default(), capped(100, true))
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(result.stopped, Some(Stopped::AtLimit));
        assert_eq!(result.capped_from, None);
        assert_eq!(result.rows.len(), 100);
        assert_eq!(result.rows[99].get(0), Some("100"));
    }

    #[test]
    fn an_ineligible_read_drains_without_cancelling() {
        let connection = Connection::open(&config()).unwrap();
        let result = connection
            .query("rows 1000000", &CancelToken::default(), capped(100, false))
            .unwrap();
        assert_eq!(result.capped_from, Some(1_000_000));
        assert_eq!(result.stopped, None);
        assert_eq!(result.rows.len(), 100);

        let cancels = connection
            .query("cancels", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(cell(&cancels), Some("0"));
    }

    #[test]
    fn a_plugin_that_cannot_stop_early_is_never_told_it_may() {
        let connection = open_with(&[("DBDELVE_ECHO_DRAINS", "1")]).unwrap();
        assert!(!connection.stops_at_limit());
        let result = connection
            .query("rows 1000000", &CancelToken::default(), capped(100, true))
            .unwrap();
        assert_eq!(result.stopped, None);
        assert_eq!(result.capped_from, Some(1_000_000));
    }

    #[test]
    fn an_end_whose_count_contradicts_the_rows_that_arrived_is_a_violation() {
        for (statement, limit) in [
            ("miscount 10 11", None),
            ("miscount 10 9", None),
            ("miscount 2000 1024", Some(1500)),
        ] {
            let connection = Connection::open(&config()).unwrap();
            let fetch = Fetch {
                limit,
                ..Fetch::default()
            };
            let error = connection
                .query(statement, &CancelToken::default(), fetch)
                .unwrap_err();
            assert!(
                error.message.contains("broke protocol 1 (`end` counting"),
                "{statement}: {}",
                error.message
            );
        }
    }

    #[test]
    fn a_capped_read_keeps_the_users_transaction() {
        let connection = Connection::open(&config()).unwrap();
        connection
            .query("begin", &CancelToken::default(), Fetch::default())
            .unwrap();
        let result = connection
            .query("rows 1000000", &CancelToken::default(), capped(2, true))
            .unwrap();
        assert_eq!(result.stopped, None, "stopping would end the transaction");
        assert_eq!(result.capped_from, Some(1_000_000));
        assert_eq!(result.rows.len(), 2);

        connection
            .query("commit", &CancelToken::default(), Fetch::default())
            .unwrap();
        let after = connection
            .query("rows 1000000", &CancelToken::default(), capped(2, true))
            .unwrap();
        assert_eq!(after.stopped, Some(Stopped::AtLimit));
    }

    #[test]
    fn a_limit_of_zero_keeps_no_rows_and_still_says_how_many_there_were() {
        let connection = Connection::open(&config()).unwrap();
        let result = connection
            .query("rows 5000", &CancelToken::default(), capped(0, false))
            .unwrap();
        assert!(result.rows.is_empty());
        assert_eq!(result.columns.len(), 2);
        assert_eq!(result.capped_from, Some(5000));
    }

    #[test]
    fn a_statement_not_held_is_never_sent() {
        let connection = Connection::open(&config()).unwrap();
        let held = || false;
        let fetch = Fetch {
            held: Some(&held),
            ..Fetch::default()
        };
        let error = connection
            .query("begin", &CancelToken::default(), fetch)
            .err()
            .unwrap();
        assert_eq!(error.message, "Cancelled before it was sent.");
        connection
            .query("rows 3", &CancelToken::default(), Fetch::default())
            .unwrap();
    }

    #[test]
    fn odbc_confirmed_commit_or_rollback_survives_a_failed_session_reset() {
        for action in [Transaction::Commit, Transaction::Rollback] {
            let connection = Connection::open(&config()).unwrap();
            let profile = crate::db::Connection::External(connection.clone());
            assert!(!profile.lost_after_query(false, false));
            connection
                .transaction_answer(
                    action,
                    Response::TransactionEnded {
                        committed: action == Transaction::Commit,
                        lost: true,
                    },
                )
                .expect("the driver confirmed the transaction outcome");
            assert!(profile.lost_after_query(false, false));
            assert!(connection.internal_query("rows 1").is_err());
        }
        let connection = Connection::open(&config()).unwrap();
        let rolled_back = Response::TransactionEnded {
            committed: false,
            lost: false,
        };
        assert!(
            connection
                .transaction_answer(Transaction::Commit, rolled_back)
                .is_err()
        );
        assert!(connection.is_lost());
    }

    #[test]
    fn a_server_error_is_the_statements_and_lost_marks_the_connection() {
        let connection = Connection::open(&config()).unwrap();
        let error = connection
            .query("fail", &CancelToken::default(), Fetch::default())
            .err()
            .unwrap();
        assert_eq!(error.message, "echo failed, as asked");
        assert!(!error.lost_reply());
        assert!(!connection.is_lost());

        let lost = connection
            .query("lost", &CancelToken::default(), Fetch::default())
            .err()
            .unwrap();
        // A class-08 failure is the connection's, so the outcome is unknown.
        assert!(lost.lost_reply(), "{}", lost.message);
        assert!(connection.is_lost());
        for refused in [
            connection
                .query("rows 1", &CancelToken::default(), Fetch::default())
                .unwrap_err(),
            connection.catalog().unwrap_err(),
        ] {
            assert!(
                refused
                    .message
                    .starts_with("The Echo plugin lost its session. The connection was reset"),
                "{}",
                refused.message
            );
        }
    }

    #[test]
    fn result_sets_after_the_first_are_said_and_not_shown() {
        let connection = Connection::open(&config()).unwrap();
        let result = connection
            .query("sets 3", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.messages,
            ["2 more result sets followed, which the plugin did not send."]
        );
    }

    #[test]
    fn a_crash_mid_stream_is_a_reset_and_nothing_runs_again() {
        let connection = Connection::open(&config()).unwrap();
        let error = connection
            .query("crash", &CancelToken::default(), Fetch::default())
            .err()
            .unwrap();
        assert!(error.message.contains("stopped ("), "{}", error.message);
        assert!(
            error.message.contains("committed is unknown"),
            "{}",
            error.message
        );
        assert!(connection.is_lost());

        let again = connection
            .query("rows 1", &CancelToken::default(), Fetch::default())
            .err()
            .unwrap();
        assert!(
            again.message.contains("The connection was reset"),
            "{}",
            again.message
        );
        assert!(!again.message.contains("committed is unknown"));
        assert_eq!(connection.host.pid(), None, "no process was started again");
    }

    #[test]
    fn result_data_the_protocol_does_not_carry_is_a_reset_never_a_panic() {
        for statement in ["compressed", "dictionary"] {
            let connection = Connection::open(&config()).unwrap();
            let pid = connection.host.pid().unwrap();
            let error = connection
                .query(statement, &CancelToken::default(), Fetch::default())
                .err()
                .unwrap();
            assert!(
                error.message.contains("broke protocol 1 ("),
                "{statement}: {}",
                error.message
            );
            assert!(error.message.contains("committed is unknown"));
            assert!(connection.is_lost());
            assert!(gone_within(pid, Duration::from_secs(5)), "{statement}");
        }
    }

    /// `sql` on its own thread under a run of its own, cancelled after
    /// `after`: the result, and how long it took to come back once cancelled.
    fn cancelled(connection: &Connection, sql: &str, after: Duration) -> (DbError, Duration) {
        let run = CancelToken::default();
        let worker = {
            let (running, sql, run) = (connection.clone(), sql.to_owned(), run.clone());
            std::thread::spawn(move || running.query(&sql, &run, Fetch::default()))
        };
        std::thread::sleep(after);
        let cancelled = Instant::now();
        connection.cancel(&run).unwrap();
        let error = worker.join().unwrap().err().unwrap();
        (error, cancelled.elapsed())
    }

    #[test]
    fn a_cancel_ends_the_running_statement() {
        let connection = Connection::open(&config()).unwrap();
        let (error, took) = cancelled(&connection, "sleep 60000", Duration::from_millis(200));
        assert!(error.message.starts_with(CANCELLED), "{}", error.message);
        assert!(took < CANCEL_DEADLINE / 2, "{took:?}");
        assert!(!connection.is_lost());

        let cancels = connection
            .query("cancels", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(cell(&cancels), Some("1"));
    }

    #[test]
    fn a_cancel_with_nothing_running_sends_nothing() {
        let connection = Connection::open(&config()).unwrap();
        connection.cancel(&CancelToken::default()).unwrap();
        let run = CancelToken::default();
        connection.query("rows 1", &run, Fetch::default()).unwrap();
        connection.cancel(&run).unwrap();
        let cancels = connection
            .query("cancels", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(cell(&cancels), Some("0"));
    }

    /// Two lanes of a queue run at once, queued on the one process: a Cancel
    /// under the waiting lane's token drops it unsent and leaves the running
    /// one be, and one under the running lane's stops it and not the lane
    /// waiting behind it.
    #[test]
    fn a_cancel_stops_only_what_its_own_run_sent() {
        let connection = Connection::open(&config()).unwrap();
        let lane = |run: &CancelToken, sql: &'static str| {
            let (connection, run) = (connection.clone(), run.clone());
            let lane = std::thread::spawn(move || connection.query(sql, &run, Fetch::default()));
            std::thread::sleep(Duration::from_millis(200));
            lane
        };
        let take = |run: &CancelToken, sql| {
            let result = connection.query(sql, run, Fetch::default()).unwrap();
            cell(&result).map(str::to_owned)
        };

        let (running, waiting) = (CancelToken::alongside(), CancelToken::alongside());
        let ran = lane(&running, "sleep 1000");
        let dropped = lane(&waiting, "echo waiting");
        connection.cancel(&waiting).unwrap();
        ran.join().unwrap().unwrap();
        let error = dropped.join().unwrap().unwrap_err();
        assert_eq!(error.message, "Cancelled before it was sent.");
        let idle = CancelToken::default();
        assert_eq!(take(&idle, "last").as_deref(), Some("sleep 1000"));
        assert_eq!(take(&idle, "cancels").as_deref(), Some("0"));

        let (running, waiting) = (CancelToken::alongside(), CancelToken::alongside());
        let stopped = lane(&running, "sleep 60000");
        let behind = lane(&waiting, "echo behind");
        connection.cancel(&running).unwrap();
        let error = stopped.join().unwrap().unwrap_err();
        assert!(error.message.starts_with(CANCELLED), "{}", error.message);
        let behind = behind.join().unwrap().unwrap();
        assert_eq!(cell(&behind), Some("echo behind"));
        assert_eq!(take(&idle, "cancels").as_deref(), Some("1"));
    }

    #[test]
    fn a_plugin_that_does_not_answer_a_cancel_is_killed_at_the_deadline() {
        let connection = Connection::open(&config()).unwrap();
        let pid = connection.host.pid().unwrap();
        let (error, took) = cancelled(&connection, "hang", Duration::from_millis(200));
        assert!(took < CANCEL_DEADLINE + Duration::from_secs(1), "{took:?}");
        assert!(
            error.message.contains(
                "The Echo plugin did not answer a cancel within 5 s and was stopped. The \
                 connection was reset"
            ),
            "{}",
            error.message
        );
        assert!(error.message.ends_with("committed is unknown."));
        assert!(error.lost_reply(), "{}", error.message);
        assert!(connection.is_lost());
        assert!(gone_within(pid, Duration::from_secs(1)));
    }

    /// The feed holds ten rows and nobody takes them, so the query's thread
    /// sits in `push` while the plugin spends its window and waits.
    #[test]
    fn a_cancel_is_answered_under_a_stalled_consumer_and_the_window_holds() {
        use dbdelve_plugin_protocol::MAX_PAYLOAD;
        use dbdelve_plugin_protocol::limits::{BATCH_TARGET, WINDOW};

        let connection = Connection::open(&config()).unwrap();
        let pid = connection.host.pid().unwrap();
        let feed = Feed::bounded(10);
        let run = CancelToken::default();
        let worker = {
            let (connection, feed, run) = (connection.clone(), feed.clone(), run.clone());
            std::thread::spawn(move || {
                let fetch = Fetch {
                    feed: Some(&feed),
                    ..Fetch::default()
                };
                connection.query("rows 10000000", &run, fetch)
            })
        };

        let waiting = Instant::now();
        while connection.host.peak() < (WINDOW - BATCH_TARGET as u64) as i64 {
            assert!(
                waiting.elapsed() < Duration::from_secs(20),
                "the window never filled"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let id = connection.host.running().unwrap();
        connection.cancel(&run).unwrap();
        let cancelled = Instant::now();
        while connection.host.is_pending(id) && echo::alive(pid) {
            assert!(cancelled.elapsed() < CANCEL_DEADLINE + Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!worker.is_finished(), "the consumer was stalled throughout");
        let bound = WINDOW.max(credit_cost(MAX_PAYLOAD)) as i64;
        assert!(
            connection.host.peak() <= bound,
            "{}",
            connection.host.peak()
        );

        while !worker.is_finished() {
            feed.take();
            std::thread::yield_now();
        }
        let error = worker.join().unwrap().err().unwrap();
        assert_eq!(error.message, CANCELLED);
        assert!(!connection.is_lost());
    }

    #[test]
    fn the_catalog_lists_schemas_and_kinds() {
        let catalog = open_with(&[]).unwrap().catalog().unwrap();
        let names: Vec<_> = catalog.schemas.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["main", "audit"]);
        let kinds: Vec<_> = catalog.schemas[0]
            .relations
            .iter()
            .map(|r| r.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                RelationKind::Table,
                RelationKind::View,
                RelationKind::MaterializedView
            ]
        );
    }

    #[test]
    fn structure_round_trips_and_its_key_reads_back() {
        let structure = open_with(&[])
            .unwrap()
            .structure("main", "accounts")
            .unwrap();
        assert_eq!(structure.primary_key(), ["id"]);
        assert_eq!(structure.row_key(), ["id"]);
        assert_eq!(structure.indexes[0].kind, IndexKind::Primary);
        assert_eq!(structure.indexes[1].kind, IndexKind::Plain);
        assert_eq!(structure.foreign_keys[0].referenced_schema, "main");
        assert_eq!(structure.foreign_keys[0].referenced_table, "accounts");
        assert_eq!(structure.columns[1].default.as_deref(), Some("'none'"));
    }

    #[test]
    fn a_column_name_holding_a_comma_reads_back_as_no_key() {
        let wire = WireStructure {
            columns: ["a, b"]
                .map(|name| dbdelve_plugin_protocol::Column {
                    comment: None,
                    name: name.into(),
                    data_type: "int".into(),
                    nullable: false,
                    default: None,
                })
                .into(),
            primary_key: vec!["a, b".into()],
            ..Default::default()
        };
        assert!(structure_from(wire).row_key().is_empty());
    }

    #[test]
    fn references_are_asked_only_when_negotiated() {
        let references = open_with(&[])
            .unwrap()
            .references("main", "accounts")
            .unwrap();
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].table, "main.accounts");
        let plain = open_with(&[("DBDELVE_ECHO_PLAIN", "1")]).unwrap();
        assert!(plain.references("main", "accounts").unwrap().is_empty());
    }

    #[test]
    fn a_graph_reads_through_the_shared_assembly() {
        let connection = open_with(&[]).unwrap();
        assert!(connection.draws_diagrams());
        let graph = connection.schema_graph(&["main".into()]).unwrap();
        crate::db::graph::seed::assert_keys_read_back(&graph);
        let names: Vec<_> = graph
            .tables
            .iter()
            .map(|table| table.name.as_ref())
            .collect();
        assert_eq!(names, ["accounts", "orders", "order_items", "empty"]);
        assert!(graph.tables[3].columns.is_empty());
        let owner = graph.keys.last().unwrap();
        assert_eq!(
            owner.referenced,
            crate::db::KeyTarget::Elsewhere {
                schema: "elsewhere".into(),
                table: "owners".into(),
            }
        );
        assert_eq!(
            connection
                .schema_graph(&["fail".into()])
                .unwrap_err()
                .message,
            "no such schema"
        );
    }

    /// Each schema is its own request, and the echo plugin answers every one
    /// with the same tables, whose keys name `main`: read together, each
    /// schema keeps its own tables, and `other`'s keys resolve across into
    /// `main`'s. A request that fails fails the read.
    #[test]
    fn a_graph_of_two_schemas_asks_for_each_and_keeps_them_apart() {
        let connection = open_with(&[]).unwrap();
        let one = connection.schema_graph(&["main".into()]).unwrap();
        let two = (connection.schema_graph(&["main".into(), "other".into()])).unwrap();
        let (at, keys) = (one.tables.len(), one.keys.len());
        let schemas: Vec<_> = two.tables.iter().map(|t| t.schema.as_ref()).collect();
        assert_eq!(schemas, [["main"; 4], ["other"; 4]].concat());
        assert_eq!(two.keys[..keys], one.keys[..]);
        let moved: Vec<_> = (one.keys.iter().cloned())
            .map(|mut key| {
                key.table += at as u32;
                key
            })
            .collect();
        assert_eq!(two.keys[keys..], moved[..]);
        assert_eq!(
            (connection.schema_graph(&["main".into(), "fail".into()]))
                .unwrap_err()
                .message,
            "no such schema"
        );
    }

    /// Db2 names a primary key after another column's unique index; read as
    /// one key, neither column would be unique.
    #[test]
    fn unique_keys_named_alike_stay_apart() {
        use dbdelve_plugin_protocol::{Column, GraphTable, UniqueKey};

        let column = |name: &str| Column {
            name: name.to_string(),
            comment: None,
            data_type: "BIGINT".to_string(),
            nullable: false,
            default: None,
        };
        let key = |column: &str, primary| UniqueKey {
            table: "accounts".to_string(),
            name: "SQL960".to_string(),
            columns: vec![column.to_string()],
            primary,
        };
        let wire = WireGraph {
            tables: vec![GraphTable {
                name: "accounts".to_string(),
                columns: vec![column("id"), column("external_id")],
            }],
            unique_keys: vec![key("id", true), key("external_id", false)],
            foreign_keys: Vec::new(),
        };
        let graph = graph_from(&["S".into()], &[wire]).unwrap();
        let [id, external_id] = &graph.tables[0].columns[..] else {
            panic!("two columns");
        };
        assert!(id.primary && id.unique);
        assert!(!external_id.primary && external_id.unique);
    }

    /// A plugin from before `graph` draws nothing, and is never sent one.
    #[test]
    fn a_plugin_that_did_not_offer_graph_draws_no_diagram_and_is_sent_none() {
        let plain = open_with(&[("DBDELVE_ECHO_PLAIN", "1")]).unwrap();
        assert!(!plain.draws_diagrams());
        let profile = crate::db::Connection::External(plain.clone());
        let target = crate::db::Target {
            engine: Engine::Postgres,
            driver: crate::db::Driver::Plugin(echo::plugin()),
        };
        assert!(!profile.draws_diagrams(target));
        let error = plain.schema_graph(&["main".into()]).unwrap_err();
        assert_eq!(
            error.message,
            "This version of the Echo plugin cannot draw diagrams, so nothing was sent."
        );
        assert!(
            plain
                .query("last", &CancelToken::default(), Fetch::default())
                .is_ok()
        );
        let offered = crate::db::Connection::External(open_with(&[]).unwrap());
        assert!(offered.draws_diagrams(target));
    }

    /// The read is no run's, so a Cancel under any token on its connection
    /// stops it, and the session runs on.
    #[test]
    fn a_cancel_on_its_connection_stops_a_graph_read() {
        let connection = open_with(&[]).unwrap();
        let canceller = connection.clone();
        let started = Instant::now();
        std::thread::spawn(move || {
            // Once it is out: a Cancel before then refuses it unsent instead.
            while !matches!(*canceller.graph.lock().unwrap(), GraphRead::Sent(_)) {
                assert!(started.elapsed() < CANCEL_DEADLINE, "never sent");
                std::thread::sleep(Duration::from_millis(5));
            }
            canceller.cancel(&CancelToken::default()).unwrap();
        });
        let error = connection.schema_graph(&["sleep".into()]).unwrap_err();
        assert_eq!(error.message, CANCELLED);
        assert!(
            started.elapsed() < CANCEL_DEADLINE,
            "{:?}",
            started.elapsed()
        );
        assert!(!connection.is_lost());
        assert!(connection.schema_graph(&["main".into()]).is_ok());
    }

    /// A Cancel that lands as one schema's request is answered reaches no
    /// running request, so it stops the read's next one; the read after it
    /// starts clean.
    #[test]
    fn a_cancel_as_one_schema_is_answered_stops_the_rest_of_the_read() {
        let connection = open_with(&[]).unwrap();
        let canceller = connection.clone();
        let started = Instant::now();
        std::thread::spawn(move || {
            while !matches!(*canceller.graph.lock().unwrap(), GraphRead::Sent(_)) {
                assert!(started.elapsed() < CANCEL_DEADLINE, "never sent");
                std::thread::sleep(Duration::from_millis(5));
            }
            canceller.cancel(&CancelToken::default()).unwrap();
        });
        let error = (connection.schema_graph(&["late".into(), "main".into()])).unwrap_err();
        assert_eq!(error.message, "Cancelled before it was sent.");
        assert!(connection.schema_graph(&["main".into()]).is_ok());
    }

    /// No schemas is an empty graph, asked of nothing, so a Cancel waiting
    /// for the read is still there for it.
    #[test]
    fn a_graph_of_no_schemas_sends_nothing_and_keeps_a_pending_cancel() {
        let connection = open_with(&[]).unwrap();
        let profile = crate::db::Connection::External(connection.clone());
        connection.cancel(&CancelToken::default()).unwrap();
        assert_eq!(profile.schema_graph(&[]).unwrap(), SchemaGraph::default());
        let error = profile.schema_graph(&["main".into()]).unwrap_err();
        assert_eq!(error.message, "Cancelled before it was sent.");
    }

    /// The window between a diagram's connection opening and its read going
    /// out: a Cancel there is kept, and the read never sent, so it cannot run
    /// on with no deadline behind it.
    #[test]
    fn a_cancel_before_a_graph_read_is_sent_refuses_it_unsent() {
        let connection = open_with(&[]).unwrap();
        connection.cancel(&CancelToken::default()).unwrap();
        let started = Instant::now();
        let error = connection.schema_graph(&["sleep".into()]).unwrap_err();
        assert_eq!(error.message, "Cancelled before it was sent.");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!connection.is_lost());
        assert!(
            connection.schema_graph(&["main".into()]).is_ok(),
            "kept for one read"
        );
    }

    #[test]
    fn a_catalog_error_is_the_calls_and_lost_marks_the_connection() {
        let connection = open_with(&[]).unwrap();
        let error = connection.structure("main", "fail").unwrap_err();
        assert_eq!(error.message, "no such relation");
        assert!(!connection.is_lost());
        assert_eq!(
            connection.structure("main", "lost").unwrap_err().message,
            "session gone"
        );
        assert!(connection.is_lost());
    }

    #[test]
    fn a_catalog_call_after_a_reset_is_the_reset() {
        let connection = open_with(&[]).unwrap();
        let _ = connection.query("exit 3", &CancelToken::default(), capped(10, false));
        let error = connection.catalog().unwrap_err();
        assert!(
            error.message.contains("connection was reset"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_catalog_call_past_its_deadline_ends_the_plugin_and_names_the_call() {
        let config = ExternalConfig {
            statement_timeout: 1,
            ..config()
        };
        let connection = open_as(&config, &[("DBDELVE_ECHO_WEDGED", "1")]).unwrap();
        let pid = connection.host.pid().unwrap();
        let started = Instant::now();
        let error = connection.structure("main", "accounts").unwrap_err();
        let took = started.elapsed();
        let deadline = catalog_deadline(1);
        assert!(
            took >= deadline && took < deadline + Duration::from_secs(1),
            "{took:?}"
        );
        assert!(
            error.message.starts_with(
                "The Echo plugin did not answer `structure` within 6 s and was stopped. The \
                 connection was reset"
            ),
            "{}",
            error.message
        );
        assert!(connection.is_lost());
        assert!(gone_within(pid, Duration::from_secs(1)));
        assert_eq!(catalog_deadline(0), CATALOG_BOUND);
    }

    #[test]
    fn a_catalog_call_queued_behind_a_statement_gives_up_at_its_deadline_and_keeps_the_session() {
        let config = ExternalConfig {
            statement_timeout: 1,
            ..config()
        };
        let connection = Connection::open(&config).unwrap();
        let run = CancelToken::default();
        let running = {
            let (connection, run) = (connection.clone(), run.clone());
            std::thread::spawn(move || connection.query("sleep 60000", &run, Fetch::default()))
        };
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        let error = connection.catalog().unwrap_err();
        let took = started.elapsed();
        let deadline = catalog_deadline(1);
        assert!(
            took >= deadline && took < deadline + Duration::from_secs(1),
            "{took:?}"
        );
        assert_eq!(
            error.message,
            "`catalog` waited 6 s for the Echo plugin's session, busy with another statement, \
             and was not sent."
        );
        assert!(!connection.is_lost());

        connection.cancel(&run).unwrap();
        let cancelled = running.join().unwrap().unwrap_err();
        assert!(
            cancelled.message.starts_with(CANCELLED),
            "{}",
            cancelled.message
        );
        assert!(!connection.catalog().unwrap().schemas.is_empty());
    }

    #[test]
    fn stdin_eof_ends_echo() {
        let mut child = crate::db::spawn(
            Command::new(&echo::plugin().executable)
                .stdin(Stdio::piped())
                .stdout(Stdio::null()),
        )
        .unwrap();
        drop(child.stdin.take());
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(15) {
                let _ = child.kill();
                panic!("echo outlived its stdin");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
