//! The SQLite boundary.
//!
//! The mirror image of `postgres.rs` in three ways, and each one is a place
//! this file has to do work that one does not. There is no server, so there are
//! no credentials and no TLS. There is no wire protocol formatting values on
//! the way out, so every cell is rendered here rather than arriving as text.
//! And there is no catalog, so most questions about a table's shape use a
//! `PRAGMA` — reached through SQLite's table-valued pragma functions, which is
//! what lets the answers come back as ordinary result sets the shared
//! assemblers in `mod.rs` already know how to read.
//!
//! What SQLite gives back for free is the one thing Postgres charges a round
//! trip for. `columns_with_metadata` says which table and which column every
//! result column was read from, which is exactly what in-grid editing needs, so
//! there is no describe step and nothing here can disturb an open transaction.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::types::ValueRef;
use rusqlite::{Batch, InterruptHandle, OpenFlags};
use sqlparser::ast::{ColumnOption, GeneratedExpressionMode, Statement};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

use super::{
    ApplyOutcome, ApplyStage, Catalog, Column, ColumnDefinition, DbError, EditTarget, Engine,
    Fetch, ForeignKey, IncomingKey, Index, IndexKind, KeyTarget, NamedDefinition, QueryResult,
    RowBuilder, RowMatch, SchemaGraph, Sending, Stopped, Structure, VerifiedStep, assemble_catalog,
    assemble_references, assemble_schema_graph, assemble_structure, non_utf8_error, optional_cell,
    percent_decoded, plain_error, required_cell,
};

/// The path out of a `sqlite:` or `file:` URL.
///
/// Everything after the scheme is the path, less an optional `//`, so
/// `sqlite:///tmp/a.db` and `sqlite:/tmp/a.db` both name `/tmp/a.db` and
/// `sqlite:./dev/dbdelve_dev.db` names a relative one. No query string is
/// honoured: SQLite's own URI parameters would be a second way to say things
/// the profile already says, and one of them is `mode=rwc`, which would put
/// back the file creation [`Connection::open`] deliberately refuses.
pub fn path_from_url(url: &str) -> Result<String, String> {
    let path = url_path(url)?;
    if path.is_empty() {
        return Err("Connection URL does not name a database file.".into());
    }
    Ok(path)
}

/// [`path_from_url`] less its refusal of a URL with nothing after the scheme,
/// which DuckDB reads as a database in memory.
pub(super) fn url_path(url: &str) -> Result<String, String> {
    let rest = url
        .split_once(':')
        .map(|(_, rest)| rest)
        .ok_or_else(|| "Connection URL does not name a database file.".to_string())?;
    let path = rest.strip_prefix("//").unwrap_or(rest);
    let mut decoded = percent_decoded(path)?;
    // `sqlite:///C:/a.db` is the standard spelling of a Windows path, and the
    // slash before the drive is the URL's, not the path's. Stripped on every
    // platform: a Unix path starting `/C:/` is not one anyone means.
    if let [b'/', drive, b':', ..] = decoded.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        decoded.remove(0);
    }
    Ok(decoded)
}

/// A live connection. Cloneable so a background task can take one without
/// borrowing the view.
///
/// ponytail: one mutex per connection, so queries on a profile serialise. A
/// profile runs one query at a time by design; revisit only if concurrent
/// statements per connection become a feature.
#[derive(Clone)]
pub struct Connection {
    connection: Arc<Mutex<rusqlite::Connection>>,
    /// Taken in `open`, off the connection, before it goes behind the mutex —
    /// see [`super::Connection::cancel`]. `sqlite3_interrupt` is documented
    /// safe to call from another thread, which is why `SQLITE_OPEN_NO_MUTEX`
    /// below is no obstacle to it and stays.
    interrupt: Arc<InterruptHandle>,
    /// The profile's statement timeout. SQLite has no such setting, so this is
    /// a wall-clock timer firing the same interrupt — see `run`.
    statement_timeout: Option<Duration>,
    /// The file, for [`Self::alongside`] to open again; `None` in memory.
    path: Option<String>,
    /// The statements the profile's gated startup script came to, replayed on
    /// every session opened beside this one. Empty until
    /// [`Self::with_startup`] sets it.
    startup: Arc<[String]>,
    /// Opened with `SQLITE_OPEN_READ_ONLY`, which [`Self::alongside`] keeps.
    read_only: bool,
}

impl Connection {
    pub fn open(path: &str, statement_timeout: u32) -> Result<Self, DbError> {
        Self::open_with(path, statement_timeout, false)
    }

    /// Opened by the engine for reads only: any write is refused by SQLite
    /// itself, whatever statement reaches it.
    ///
    /// ponytail: a read-only open of a WAL file needs its `-shm` to exist or to
    /// be creatable beside it, so a file on a read-only directory that is not
    /// held open by a writer is refused. The upgrade is `immutable=1`, which
    /// would stop it seeing the user's later commits.
    pub fn open_read_only(path: &str, statement_timeout: u32) -> Result<Self, DbError> {
        Self::open_with(path, statement_timeout, true)
    }

    fn open_with(path: &str, statement_timeout: u32, read_only: bool) -> Result<Self, DbError> {
        let path = crate::store::home_expanded(path);
        if !path.exists() {
            return Err(plain_error(format!(
                "No database file at {}",
                path.display()
            )));
        }

        Ok(Self::wrap(
            open_file(&path, read_only)?,
            statement_timeout,
            read_only,
        ))
    }

    fn wrap(connection: rusqlite::Connection, statement_timeout: u32, read_only: bool) -> Self {
        Self {
            startup: Arc::default(),
            read_only,
            interrupt: Arc::new(connection.get_interrupt_handle()),
            statement_timeout: (statement_timeout > 0)
                .then(|| Duration::from_secs(u64::from(statement_timeout))),
            path: connection
                .path()
                .filter(|path| !path.is_empty())
                .map(str::to_string),
            connection: Arc::new(Mutex::new(connection)),
        }
    }

    /// A second connection to the same file, for a statement to run on beside
    /// this one's; see [`super::Connection::query_alongside`].
    pub fn alongside(&self) -> Result<Self, DbError> {
        let path = self.path.as_deref().ok_or_else(|| {
            plain_error("An in-memory database cannot be opened a second time.".into())
        })?;
        let connection = open_file(std::path::Path::new(path), self.read_only)?;
        let beside = Self {
            interrupt: Arc::new(connection.get_interrupt_handle()),
            connection: Arc::new(Mutex::new(connection)),
            ..self.clone()
        };
        beside.replay()?;
        Ok(beside)
    }

    /// Runs `statements` now, in the order written, and keeps them for every
    /// session [`Self::alongside`] opens. The first error stops the rest.
    pub fn with_startup(mut self, statements: Vec<String>) -> Result<Self, DbError> {
        self.startup = statements.into();
        self.replay()?;
        Ok(self)
    }

    /// The startup statements on this session, rows discarded.
    fn replay(&self) -> Result<(), DbError> {
        self.startup
            .iter()
            .try_for_each(|statement| self.internal_query(statement).map(|_| ()))
    }

    /// Interrupting is local and immediate: there is no server to ask, so
    /// unlike the two client-server engines this cannot fail and cannot race
    /// with a statement that already finished — `sqlite3_interrupt` on an idle
    /// connection does nothing.
    pub fn cancel(&self) -> Result<(), DbError> {
        self.interrupt.interrupt();
        Ok(())
    }

    /// Arms the statement timeout, if the profile has one, until the returned
    /// sender is dropped.
    ///
    /// A thread per statement, parked on a channel that never receives: the
    /// timer's only job is to outlive the statement or be dropped by it, and
    /// `recv_timeout` is the stdlib's way to wait for exactly that without
    /// leaving a thread sleeping out the full timeout after a fast query.
    ///
    /// It measures wall clock, not work done, because that is all a timer
    /// outside SQLite can see: a statement parked on a locked database is
    /// stopped as readily as one scanning a table.
    fn deadline(&self) -> Option<Sender<()>> {
        let limit = self.statement_timeout?;
        let interrupt = self.interrupt.clone();
        let (sender, receiver) = channel::<()>();
        std::thread::spawn(move || {
            if receiver.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                interrupt.interrupt();
            }
        });
        Some(sender)
    }

    /// Run one statement verbatim, keeping what `fetch` asks for of its rows;
    /// see [`super::Connection::query`].
    ///
    /// The SQL is never rewritten — no limit injected, no reformatting. The
    /// rows are stepped one at a time, so one past the limit is dropped as
    /// soon as it is counted.
    pub fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.run(sql, !fetch.skip_edit_target, fetch)
    }

    /// dbdelve's own SQL. Its rows are never editable, so it does not pay for the
    /// round trip that reads a primary key.
    fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        self.run(sql, false, Fetch::default())
    }

    /// Applies `steps` as one verified sequence on this connection, which it
    /// holds for the whole of it ([`super::run_verified`]): there is one
    /// writer on a SQLite file, so nothing of this session's lands between the
    /// re-reads and the writes. A count is `changes()`, which excludes what a
    /// trigger or a foreign key wrote. The statement timeout is armed once for
    /// the sequence. `proceed` says no once a Cancel has come.
    pub fn apply_verified(
        &self,
        steps: &[VerifiedStep],
        proceed: &dyn Fn() -> bool,
    ) -> ApplyOutcome {
        let _deadline = self.deadline();
        let Ok(connection) = self.connection.lock() else {
            return ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: plain_error(
                    "The connection is unavailable after an earlier internal failure.".into(),
                ),
            };
        };
        let mut send = |sql: &str, sending: Sending| {
            // A transaction of the user's, open on this connection: the
            // apply's `BEGIN` would fail inside it and its `ROLLBACK` end it.
            if sending == Sending::Open && !connection.is_autocommit() {
                return Err(super::in_a_transaction());
            }
            if sending == Sending::Abandon && connection.is_autocommit() {
                return Ok(QueryResult::default());
            }
            let answer = ran(&connection, sql, Fetch::default()).map(|(result, _)| result);
            #[cfg(test)]
            if sending == Sending::Bracket
                && sql == "COMMIT"
                && answer.is_ok()
                && tests::COMMIT_ANSWER_LOST.take()
            {
                return Err(plain_error(tests::LOST_ANSWER.into()));
            }
            answer
        };
        // A SQLite file has no socket to lose, and renders every cell the same
        // way on both reads, so nothing is skipped and no `COMMIT` error means
        // a lost session, but for the one a test stages.
        super::run_verified(
            Engine::Sqlite,
            steps,
            &mut send,
            proceed,
            &|_| false,
            &answer_lost,
        )
    }

    fn run(&self, sql: &str, editable: bool, fetch: Fetch) -> Result<QueryResult, DbError> {
        // Armed before the lock rather than after it, so time spent queued
        // behind another statement on this connection counts against the limit
        // too. Dropped at the end of this call, whichever way it leaves.
        let _deadline = self.deadline();
        let connection = self.connection.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        let held = fetch.hold()?;

        let (mut result, probed) = ran(&connection, sql, fetch)?;
        result.transaction_open = Some(!connection.is_autocommit());

        // The mutex is not reentrant and `edit_target` runs a pragma through it,
        // so the lock has to go before the question is asked.
        drop(held);
        drop(connection);
        if editable {
            (result.edit, result.read_only_reason) = self.edit_target(sql, &probed);
        }

        Ok(result)
    }

    /// Which table these columns can be written back to, if any, and when the
    /// answer is no for a reason the user can act on, that reason.
    ///
    /// Every step is allowed to answer "no": a join, a computed column, a table
    /// without a primary key whose values cannot all be matched, a key the
    /// select omitted. A failure answers "no" too — this runs after the user's
    /// statement already succeeded, and a pragma that refused must not turn
    /// that success into an error.
    fn edit_target(
        &self,
        sql: &str,
        probed: &[ProbedColumn],
    ) -> (Option<EditTarget>, Option<String>) {
        let Some((schema, table)) = sole_table(probed) else {
            return (None, None);
        };
        // ponytail: one pragma per result set, no cache. A map from table to key
        // held on the connection is the upgrade path if the trip shows up in
        // query timings.
        let Ok(key) = self.schema().primary_key(&schema, &table) else {
            return (None, None);
        };
        if !key.is_empty() {
            return (resolve_edit_target(probed, &schema, &table, &key), None);
        }
        // Provenance names a column's table, never which instance of it: the
        // two sides of a self-join each read `t`, and every-column matching
        // would then name a row that is neither. Only a plain read of one
        // table is edited by its values.
        if let Err(why) = crate::sql::table_read_or_why(Engine::Sqlite, sql) {
            return (None, Some(why.reason().into()));
        }
        match self.schema().table_columns(&schema, &table) {
            Ok(columns) => resolve_keyless_target(probed, &schema, &table, &columns),
            Err(_) => (None, None),
        }
    }

    fn schema(&self) -> Schema<impl Fn(&str) -> Result<QueryResult, DbError> + '_> {
        Schema {
            run: |sql: &str| self.internal_query(sql),
            engine: Engine::Sqlite,
        }
    }

    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.schema().catalog()
    }

    pub fn routines(&self) -> Result<Catalog, DbError> {
        self.schema().routines()
    }

    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        self.schema().references(schema, relation)
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.schema().structure(schema, relation)
    }

    /// Read just the table. The normal DDL includes triggers and indexes,
    /// which have their own names and can refer to the original table.
    pub(super) fn copy_create(
        &self,
        schema: &str,
        table: &str,
        name: &str,
    ) -> Result<String, DbError> {
        let refused = || {
            plain_error(
                "Only ordinary tables in main with a readable CREATE TABLE can be copied.".into(),
            )
        };
        if schema != "main" {
            return Err(refused());
        }
        let sql = format!(
            "SELECT sql FROM main.sqlite_master AS m WHERE m.type = 'table' AND m.name = {}
             AND EXISTS (SELECT 1 FROM pragma_table_list AS p
                         WHERE p.schema = 'main' AND p.name = m.name AND p.type = 'table')",
            Engine::Sqlite.quote_literal(table)
        );
        let listed = self.internal_query(&sql)?;
        let source = column_of(&listed, "sql")?.pop().ok_or_else(refused)?;
        let parsed = Parser::parse_sql(&SQLiteDialect {}, &source).map_err(|_| refused())?;
        let [Statement::CreateTable(created)] = parsed.as_slice() else {
            return Err(refused());
        };
        let [part] = created.name.0.as_slice() else {
            return Err(refused());
        };
        let original = part
            .as_ident()
            .filter(|part| part.value == table)
            .ok_or_else(refused)?;
        // sqlite_master normalizes this prefix. Keep everything after the
        // parsed identifier byte for byte, including comments and expressions.
        let prefix = format!("CREATE TABLE {original}");
        let body = source
            .strip_prefix(&prefix)
            .filter(|body| past_comments(body).starts_with('('))
            .ok_or_else(refused)?;
        Ok(format!(
            "CREATE TABLE {}{body}\n;",
            Engine::Sqlite.qualified(schema, name)
        ))
    }

    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        self.schema().ddl(schema, relation)
    }

    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        let [columns, unique_keys, foreign_keys] = self.schema().graph_results(schemas)?;
        let mut graph = assemble_schema_graph(schemas, &columns, &unique_keys, &foreign_keys)?;
        if graph.keys.is_empty() {
            return Ok(graph);
        }

        let connection = self.connection.lock().map_err(|_| {
            plain_error("The connection is unavailable after an earlier internal failure.".into())
        })?;
        apply_graph_uniqueness(
            &connection,
            &mut graph,
            &columns,
            &unique_keys,
            &foreign_keys,
        )?;
        Ok(graph)
    }
}

pub(super) struct Schema<F> {
    pub(super) run: F,
    pub(super) engine: Engine,
}

impl<F: Fn(&str) -> Result<QueryResult, DbError>> Schema<F> {
    fn argument(&self, schema: &str) -> String {
        match self.pragma_functions_take_a_schema() {
            true => format!(", {}", self.engine.quote_literal(schema)),
            false => String::new(),
        }
    }

    fn pragma_functions_take_a_schema(&self) -> bool {
        match self.engine {
            Engine::Sqlite => true,
            Engine::Turso => false,
            Engine::Postgres
            | Engine::MySql
            | Engine::MariaDb
            | Engine::DuckDb
            | Engine::SqlServer
            | Engine::Oracle
            | Engine::Snowflake
            | Engine::Databricks
            | Engine::ClickHouse
            | Engine::MongoDb
            | Engine::Redis
            | Engine::Generic => unreachable!("only SQLite and Turso read pragmas"),
        }
    }

    fn hidden(&self) -> &'static [&'static str] {
        match self.engine {
            Engine::Sqlite => &[],
            Engine::Turso => &["__turso_internal_"],
            Engine::Postgres
            | Engine::MySql
            | Engine::MariaDb
            | Engine::DuckDb
            | Engine::SqlServer
            | Engine::Oracle
            | Engine::Snowflake
            | Engine::Databricks
            | Engine::ClickHouse
            | Engine::MongoDb
            | Engine::Redis
            | Engine::Generic => unreachable!("only SQLite and Turso read pragmas"),
        }
    }

    /// The table's primary key columns, in key order.
    ///
    /// Empty for a table that declares none. Such a table still has a rowid
    /// that would identify a row, but the rowid is not in the result set unless
    /// the user selected it, and a predicate dbdelve cannot read off the grid is
    /// a predicate it must not write.
    fn primary_key(&self, schema: &str, table: &str) -> Result<Vec<String>, DbError> {
        let result = (self.run)(&format!(
            "SELECT name AS column_name
             FROM pragma_table_info({table}{schema})
             WHERE pk > 0
             ORDER BY pk",
            table = self.engine.quote_literal(table),
            schema = self.argument(schema),
        ))?;

        column_of(&result, "column_name")
    }

    /// The columns of an ordinary table, in table order, as `table_xinfo` lists
    /// them: the generated ones too, none of a virtual table's hidden ones.
    /// Empty for a view, a virtual table or a table that is not there, none of
    /// which has rows to name by their values.
    fn table_columns(&self, schema: &str, table: &str) -> Result<Vec<TableColumn>, DbError> {
        let result = (self.run)(&format!(
            "SELECT info.name AS column_name, info.type AS column_type,
                    info.hidden AS column_hidden
             FROM pragma_table_xinfo({table}{schema_argument}) AS info
             WHERE info.hidden IN (0, 2, 3)
               AND EXISTS (SELECT 1 FROM pragma_table_list AS listed
                           WHERE listed.name = {table} AND listed.schema = {schema}
                             AND listed.type = 'table')
             ORDER BY info.cid",
            table = self.engine.quote_literal(table),
            schema = self.engine.quote_literal(schema),
            schema_argument = self.argument(schema),
        ))?;

        result
            .rows
            .iter()
            .map(|row| {
                Ok(TableColumn {
                    name: required_cell(&result, row, "column_name")?.to_string(),
                    declared: required_cell(&result, row, "column_type")?.to_string(),
                    generated: required_cell(&result, row, "column_hidden")? != "0",
                })
            })
            .collect()
    }

    pub(super) fn catalog(&self) -> Result<Catalog, DbError> {
        let schemas = self.schemas()?;
        if schemas.is_empty() {
            return Ok(Catalog::default());
        }

        let relations = (self.run)(&relations_sql(self.engine, &schemas, self.hidden()))?;
        assemble_catalog(relations, QueryResult::default())
    }

    /// SQLite has no stored functions or procedures at all, so an empty list is
    /// the true answer rather than a gap in what dbdelve can see -- and there is
    /// nothing to ask the file for.
    pub(super) fn routines(&self) -> Result<Catalog, DbError> {
        Ok(Catalog::default())
    }

    /// `main`, `temp`, and anything `ATTACH`ed — under SQLite's own names for
    /// them, which is what the user typed if they attached it.
    fn schemas(&self) -> Result<Vec<String>, DbError> {
        let result =
            (self.run)("SELECT name AS schema_name FROM pragma_database_list ORDER BY seq")?;

        column_of(&result, "schema_name")
    }

    /// Who points at this relation. SQLite has no catalog to ask from the
    /// referenced side, so every table of the schema is asked what it
    /// references. A key that names no column of the parent references the
    /// parent's primary key, filled in the way [`Connection::foreign_keys`] does.
    pub(super) fn references(
        &self,
        schema: &str,
        relation: &str,
    ) -> Result<Vec<IncomingKey>, DbError> {
        let mut result = (self.run)(&format!(
            "SELECT {schema_literal} AS source_schema,
                    tables.name AS source_table,
                    keys.\"from\" AS column_name,
                    COALESCE(keys.\"to\", '') AS referenced_column,
                    keys.id AS constraint_name
             FROM {schema_name}.sqlite_master AS tables,
                  pragma_foreign_key_list(tables.name{schema_argument}) AS keys
             WHERE tables.type = 'table'
               AND keys.\"table\" = {relation} COLLATE NOCASE
             ORDER BY tables.name, keys.id, keys.seq",
            schema_literal = self.engine.quote_literal(schema),
            schema_argument = self.argument(schema),
            schema_name = self.engine.quote_identifier(schema),
            relation = self.engine.quote_literal(relation),
        ))?;
        if result.rows.iter().any(|row| row.get(3) == Some("")) {
            // The rows of one key come in `seq` order, which is the order of
            // the primary key's columns it borrows.
            let key = self.primary_key(schema, relation)?;
            let mut position = 0;
            let mut previous: Option<(String, String)> = None;
            for row in &mut result.rows {
                let this = (
                    row.get(1).unwrap_or_default().to_string(),
                    row.get(4).unwrap_or_default().to_string(),
                );
                position = match previous.as_ref() == Some(&this) {
                    true => position + 1,
                    false => 0,
                };
                previous = Some(this);
                if row.get(3) == Some("") {
                    row.replace(&[(3, key.get(position).map(String::as_str))]);
                }
            }
            result.rows.retain(|row| row.get(3).is_some());
        }
        assemble_references(&result)
    }

    #[cfg(feature = "native-turso")]
    pub(super) fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        let [columns, unique_keys, foreign_keys] = self.graph_results(schemas)?;
        assemble_schema_graph(schemas, &columns, &unique_keys, &foreign_keys)
    }

    /// On SQLite, three statements over `sqlite_master` joined to the pragma
    /// functions, each one call however many tables there are. Turso reads
    /// each table through schema-qualified `PRAGMA` statements instead
    /// ([`Self::graph_rows_by_table`]), since its pragma functions take no
    /// schema and resolve a name `temp` first.
    ///
    /// A key's columns are matched to the tables' own spelling of them, since
    /// SQLite folds case in names and the graph does not.
    ///
    /// The three are read once per schema and their rows put together, since
    /// a schema is a database file of its own to the pragma functions.
    fn graph_results(&self, schemas: &[String]) -> Result<[QueryResult; 3], DbError> {
        let mut read: [QueryResult; 3] = Default::default();
        for schema in schemas {
            let rows = self.graph_rows(schema)?;
            for (all, more) in read.iter_mut().zip(rows) {
                all.columns = more.columns;
                all.rows.extend(more.rows);
            }
        }
        Ok(read)
    }

    fn graph_rows(&self, schema: &str) -> Result<[QueryResult; 3], DbError> {
        #[cfg(feature = "native-turso")]
        if !self.pragma_functions_take_a_schema() {
            return self.graph_rows_by_table(schema);
        }
        let master = self.engine.quote_identifier(schema);
        let schema_literal = self.engine.quote_literal(schema);
        let filter = self.graph_tables();
        let argument = self.argument(schema);

        let columns = (self.run)(&format!(
            "SELECT {schema_literal} AS table_schema,
                    tables.name AS table_name,
                    columns.name AS column_name,
                    columns.type AS data_type,
                    -- A correlated pragma_table_list scans every table per ANY column.
                    CASE WHEN upper(columns.type) = 'ANY' THEN tables.name IN (
                        SELECT name FROM pragma_table_list
                        WHERE schema = {schema_literal} AND strict
                    ) ELSE 0 END AS strict_any,
                    CASE
                        WHEN columns.\"notnull\" THEN 'no'
                        -- The rowid alias cannot hold a null, which the pragma
                        -- does not say; see `structure`. `PRIMARY KEY DESC` is
                        -- not an alias: it keeps an index, which marks it.
                        WHEN columns.pk = 1
                             AND upper(columns.type) = 'INTEGER'
                             AND (
                                 SELECT count(*)
                                 FROM pragma_table_info(tables.name{argument})
                                 WHERE pk > 0
                             ) = 1
                             AND NOT EXISTS (
                                 SELECT 1
                                 FROM pragma_index_list(tables.name{argument})
                                 WHERE origin = 'pk'
                             )
                            THEN 'no'
                        ELSE 'yes'
                    END AS nullable
             FROM {master}.sqlite_master AS tables
             LEFT JOIN pragma_table_xinfo(tables.name{argument}) AS columns
                    ON columns.hidden <> 1
             WHERE {filter}
             ORDER BY tables.name, columns.cid"
        ))?;

        // The primary key from the table's own columns, because a rowid alias
        // has no index to list; every other unique key from the indexes, so a
        // `WITHOUT ROWID` primary key is not read twice. A partial index or
        // one over an expression does not make its columns unique. Read each
        // index's collation, since it can override the column's declaration.
        let unique_keys = (self.run)(&format!(
            "SELECT {schema_literal} AS table_schema,
                    table_name, constraint_name, column_name, key_kind, collation
             FROM (
                 SELECT tables.name AS table_name,
                        -- Index names are the user's, so the two kinds are
                        -- prefixed apart: an index may be called anything.
                        'p' AS constraint_name,
                        columns.name AS column_name,
                        'primary' AS key_kind,
                        columns.pk AS key_position,
                        COALESCE(part.coll, 'BINARY') AS collation
                 FROM {master}.sqlite_master AS tables
                 JOIN pragma_table_info(tables.name{argument}) AS columns
                 LEFT JOIN pragma_index_list(tables.name{argument}) AS pk ON pk.origin = 'pk'
                 LEFT JOIN pragma_index_xinfo(pk.name{argument}) AS part
                        ON part.key = 1 AND part.cid = columns.cid
                 WHERE {filter} AND columns.pk > 0
                 UNION ALL
                 SELECT tables.name,
                        'i' || index_list.name,
                        key_column.name,
                        'unique',
                        key_column.seqno,
                        key_column.coll
                 FROM {master}.sqlite_master AS tables,
                      pragma_index_list(tables.name{argument}) AS index_list,
                      pragma_index_xinfo(index_list.name{argument}) AS key_column
                 WHERE {filter}
                   AND index_list.\"unique\" = 1
                   AND index_list.origin <> 'pk'
                   AND index_list.partial = 0
                   AND key_column.key = 1
                   AND NOT EXISTS (
                       SELECT 1
                       FROM pragma_index_xinfo(index_list.name{argument})
                       WHERE key = 1 AND name IS NULL
                   )
             )
             ORDER BY table_name, constraint_name, key_position"
        ))?;

        // A key naming no parent column references the parent's primary key,
        // which `pk` numbers in key order, as `seq` does the key. That is a
        // NULL `to`: an empty one names a column called so. A key whose
        // parent has no primary key column to pair with is left out whole,
        // rather than pointed at whatever the fallback would name.
        let mut foreign_keys = (self.run)(&format!(
            "SELECT {schema_literal} AS table_schema,
                    tables.name AS table_name,
                    CAST(keys.id AS text) AS constraint_name,
                    COALESCE((
                        SELECT name
                        FROM pragma_table_xinfo(tables.name{argument})
                        WHERE name = keys.\"from\" COLLATE NOCASE
                    ), keys.\"from\") AS column_name,
                    {schema_literal} AS referenced_schema,
                    keys.\"table\" AS referenced_table,
                    COALESCE((
                        SELECT name
                        FROM pragma_table_xinfo(keys.\"table\"{argument})
                        WHERE CASE
                                  WHEN keys.\"to\" IS NULL THEN pk = keys.seq + 1
                                  ELSE name = keys.\"to\" COLLATE NOCASE
                              END
                    ), keys.\"to\") AS referenced_column,
                    CASE WHEN keys.\"to\" IS NULL THEN (
                        SELECT part.coll
                        FROM pragma_index_list(keys.\"table\"{argument}) AS pk,
                             pragma_index_xinfo(pk.name{argument}) AS part
                        WHERE pk.origin = 'pk' AND part.key = 1 AND part.seqno = keys.seq
                    ) END AS referenced_index_collation
             FROM {master}.sqlite_master AS tables,
                  pragma_foreign_key_list(tables.name{argument}) AS keys
             WHERE {filter}
               AND NOT EXISTS (
                   SELECT 1
                   FROM pragma_foreign_key_list(tables.name{argument}) AS implied
                   WHERE implied.id = keys.id
                     AND implied.\"to\" IS NULL
                     AND NOT EXISTS (
                         SELECT 1
                         FROM pragma_table_xinfo(implied.\"table\"{argument})
                         WHERE pk = implied.seq + 1
                     )
               )
             ORDER BY tables.name, keys.id, keys.seq"
        ))?;
        // SQLite preserves the spelling in REFERENCES. Resolve it against
        // this schema's tables once: sqlite_master has no index on name, so
        // a correlated lookup scans the catalog for every key column.
        // Like SQLite's NOCASE, fold ASCII only. Leave unknown names alone:
        // graph assembly drops references to absent or excluded tables.
        if !foreign_keys.rows.is_empty() {
            let names: HashMap<_, _> = columns
                .rows
                .chunk_by(|a, b| a.get(1) == b.get(1))
                .filter_map(|table| table[0].get(1))
                .map(|name| (name.to_ascii_lowercase(), name))
                .collect();
            for row in &mut foreign_keys.rows {
                if let Some(parent) = row.get(5)
                    && let Some(&name) = names.get(&parent.to_ascii_lowercase())
                    && name != parent
                {
                    row.replace(&[(5, Some(name))]);
                }
            }
        }
        Ok([columns, unique_keys, foreign_keys])
    }

    /// The tables a graph draws, as a condition on `sqlite_master AS tables`.
    fn graph_tables(&self) -> String {
        format!(
            "tables.type = 'table'
               AND tables.name NOT LIKE 'sqlite\\_%' ESCAPE '\\'{}",
            hidden_prefixes(self.hidden(), "tables.name")
        )
    }

    /// [`Self::graph_rows`] where the pragma functions take no schema
    /// ([`Self::pragma_functions_take_a_schema`]): those resolve a name as an
    /// unqualified one does, `temp` first, so a table that a `temp` table or
    /// view shares a name with would be read as that one. The statement form
    /// does take the schema but cannot be joined, so each table is read on
    /// its own, into the rows the joined statements give.
    #[cfg(feature = "native-turso")]
    fn graph_rows_by_table(&self, schema: &str) -> Result<[QueryResult; 3], DbError> {
        use super::{Row, named};

        let master = self.engine.quote_identifier(schema);
        let pragma = |name: &str, argument: &str| {
            (self.run)(&format!(
                "PRAGMA {master}.{name}({})",
                self.engine.quote_literal(argument)
            ))
        };
        let names = (self.run)(&format!(
            "SELECT tables.name AS table_name, tables.sql AS table_sql
             FROM {master}.sqlite_master AS tables
             WHERE {}
             ORDER BY tables.name",
            self.graph_tables()
        ))?;
        let mut tables = Vec::with_capacity(names.rows.len());
        let mut definitions = Vec::with_capacity(names.rows.len());
        for row in &names.rows {
            let name = required_cell(&names, row, "table_name")?.to_string();
            let columns = pragma("table_xinfo", &name)?;
            tables.push((name, columns));
            definitions.push(optional_cell(&names, row, "table_sql"));
        }
        let by_name: HashMap<String, &(String, QueryResult)> = (tables.iter())
            .map(|table| (table.0.to_ascii_lowercase(), table))
            .collect();
        let cell = |result: &QueryResult, row: &Row, name: &str| {
            optional_cell(result, row, name).map(str::to_string)
        };
        let number = |result: &QueryResult, row: &Row, name: &str| {
            optional_cell(result, row, name).and_then(|value| value.parse::<i64>().ok())
        };
        let owned = |value: &str| Some(value.to_string());

        let (mut columns, mut unique_keys, mut foreign_keys) = (Vec::new(), Vec::new(), Vec::new());
        for ((table, info), definition) in tables.iter().zip(&definitions) {
            let indexes = pragma("index_list", table)?;
            let shown: Vec<&Row> = (info.rows.iter())
                .filter(|row| number(info, row, "hidden") != Some(1))
                .collect();
            if shown.is_empty() {
                columns.push(vec![owned(schema), owned(table), None, None, None]);
            }
            // As in `graph_rows`: the rowid alias cannot hold a null.
            let alias = (info.rows.iter())
                .filter(|row| number(info, row, "pk") > Some(0))
                .count()
                == 1
                && !(indexes.rows.iter())
                    .any(|row| optional_cell(&indexes, row, "origin") == Some("pk"));
            for row in &shown {
                let data_type = cell(info, row, "type").unwrap_or_default();
                let nullable = match number(info, row, "notnull") != Some(0)
                    || (alias
                        && number(info, row, "pk") == Some(1)
                        && data_type.eq_ignore_ascii_case("INTEGER"))
                {
                    true => "no",
                    false => "yes",
                };
                columns.push(vec![
                    owned(schema),
                    owned(table),
                    Some(required_cell(info, row, "name")?.to_string()),
                    Some(data_type),
                    owned(nullable),
                ]);
            }

            let mut primary: Vec<&Row> = (info.rows.iter())
                .filter(|row| number(info, row, "pk") > Some(0))
                .collect();
            primary.sort_by_key(|row| number(info, row, "pk"));
            for row in primary {
                unique_keys.push(vec![
                    owned(schema),
                    owned(table),
                    owned("p"),
                    Some(required_cell(info, row, "name")?.to_string()),
                    owned("primary"),
                ]);
            }
            for index in &indexes.rows {
                if number(&indexes, index, "unique") != Some(1)
                    || optional_cell(&indexes, index, "origin") == Some("pk")
                    || number(&indexes, index, "partial") != Some(0)
                {
                    continue;
                }
                let name = required_cell(&indexes, index, "name")?;
                let parts = pragma("index_xinfo", name)?;
                // By `cid`, not name: Turso folds an automatic index's names
                // to lower case and names an expression part after its text,
                // so only the table's own row is the column. An expression
                // (`cid` -1) leaves the whole index out, as `graph_rows` does.
                let keys: Option<Vec<&Row>> = (parts.rows.iter())
                    .filter(|row| number(&parts, row, "key") == Some(1))
                    .map(|part| {
                        let cid = number(&parts, part, "cid").filter(|cid| *cid >= 0)?;
                        (info.rows.iter()).find(|row| number(info, row, "cid") == Some(cid))
                    })
                    .collect();
                for row in keys.into_iter().flatten() {
                    unique_keys.push(vec![
                        owned(schema),
                        owned(table),
                        Some(format!("i{name}")),
                        Some(required_cell(info, row, "name")?.to_string()),
                        owned("unique"),
                    ]);
                }
            }

            // As in `graph_rows`: names matched to the tables' own spelling,
            // a key naming no parent column takes the parent's primary key,
            // and a key left without a parent column is left out whole. The
            // keys come from the definition read with the table's name, not
            // from `foreign_key_list`, which is read apart and gives an empty
            // `to` for both a key naming no column and one naming `""`.
            let spelled = |result: &QueryResult, name: &str| {
                (result.rows.iter())
                    .find(|row| {
                        optional_cell(result, row, "name")
                            .is_some_and(|own| own.eq_ignore_ascii_case(name))
                    })
                    .and_then(|row| cell(result, row, "name"))
            };
            let declared = definition.map(super::turso::foreign_keys);
            for (id, key) in declared.iter().flatten().enumerate() {
                let referenced = by_name.get(&key.parent_table.to_ascii_lowercase()).copied();
                let mut paired = Vec::with_capacity(key.child_columns.len());
                for (seq, from) in key.child_columns.iter().enumerate() {
                    let referenced_column = match (referenced, key.parent_columns.is_empty()) {
                        (None, _) => None,
                        (Some((_, parent)), false) => (key.parent_columns.get(seq))
                            .map(|to| spelled(parent, to).unwrap_or_else(|| to.clone())),
                        (Some((_, parent)), true) => (parent.rows.iter())
                            .find(|row| number(parent, row, "pk") == Some(seq as i64 + 1))
                            .map(|row| required_cell(parent, row, "name").map(str::to_string))
                            .transpose()?,
                    };
                    let (Some((parent, _)), Some(referenced_column)) =
                        (referenced, referenced_column)
                    else {
                        break;
                    };
                    paired.push(vec![
                        owned(schema),
                        owned(table),
                        Some(id.to_string()),
                        spelled(info, from).or_else(|| owned(from)),
                        owned(schema),
                        owned(parent),
                        Some(referenced_column),
                    ]);
                }
                if paired.len() == key.child_columns.len() {
                    foreign_keys.extend(paired);
                }
            }
        }
        Ok([
            named(
                &[
                    "table_schema",
                    "table_name",
                    "column_name",
                    "data_type",
                    "nullable",
                ],
                columns,
            )?,
            named(
                &[
                    "table_schema",
                    "table_name",
                    "constraint_name",
                    "column_name",
                    "key_kind",
                ],
                unique_keys,
            )?,
            named(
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
        ])
    }

    pub(super) fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        let columns = (self.run)(&format!(
            "SELECT name AS column_name,
                    type AS data_type,
                    CASE
                        WHEN \"notnull\" THEN 'no'
                        -- An `INTEGER PRIMARY KEY` is the rowid under another
                        -- name and cannot hold a null, but the pragma does not
                        -- say so. Every other kind of primary key column in
                        -- SQLite genuinely can, which is the quirk the rest of
                        -- this expression is careful to preserve.
                        WHEN pk = 1
                             AND upper(type) = 'INTEGER'
                             AND (
                                 SELECT count(*)
                                 FROM pragma_table_info({relation}{schema})
                                 WHERE pk > 0
                             ) = 1
                             -- `PRIMARY KEY DESC` is no alias: it keeps an index.
                             AND NOT EXISTS (
                                 SELECT 1
                                 FROM pragma_index_list({relation}{schema})
                                 WHERE origin = 'pk'
                             )
                            THEN 'no'
                        ELSE 'yes'
                    END AS nullable,
                    CASE hidden
                        WHEN 2 THEN 'GENERATED ALWAYS VIRTUAL'
                        WHEN 3 THEN 'GENERATED ALWAYS STORED'
                        ELSE COALESCE(dflt_value, '')
                    END AS column_default
             FROM pragma_table_xinfo({relation}{schema})
             -- A virtual table's hidden columns, which `SELECT *` leaves out
             -- too. 2 and 3 are generated columns.
             WHERE hidden <> 1
             ORDER BY cid",
            relation = self.engine.quote_literal(relation),
            schema = self.argument(schema),
        ))?;

        // The shared assembler reads the columns; SQLite has no catalog of
        // indexes or constraints to hand it, so those two are built below out of
        // pragmas rather than queried as definitions.
        let mut structure =
            assemble_structure(columns, QueryResult::default(), QueryResult::default())?;
        if structure
            .columns
            .iter()
            .any(|column| self.engine.generates(column))
        {
            self.spell_generated(schema, relation, &mut structure.columns)?;
        }
        structure.indexes = self.indexes(schema, relation)?;
        structure.constraints = self.constraints(schema, relation)?;
        structure.foreign_keys = self.foreign_keys(schema, relation)?;
        Ok(structure)
    }

    /// SQLite keeps a generated column's expression nowhere but in the
    /// table's `CREATE`, so it is read from there. One that does not parse
    /// keeps the default without its expression, which still marks the column
    /// as generated.
    fn spell_generated(
        &self,
        schema: &str,
        table: &str,
        columns: &mut [ColumnDefinition],
    ) -> Result<(), DbError> {
        let listed = (self.run)(&format!(
            "SELECT sql FROM {}.sqlite_master
             WHERE type = 'table' AND name = {} COLLATE NOCASE",
            self.engine.quote_identifier(schema),
            self.engine.quote_literal(table),
        ))?;
        let Some(created) = column_of(&listed, "sql")?.pop() else {
            return Ok(());
        };
        let Ok(statements) = Parser::parse_sql(&SQLiteDialect {}, &created) else {
            return Ok(());
        };
        let [Statement::CreateTable(created)] = statements.as_slice() else {
            return Ok(());
        };
        for definition in &created.columns {
            let Some((expression, mode)) =
                definition
                    .options
                    .iter()
                    .find_map(|option| match &option.option {
                        ColumnOption::Generated {
                            generation_expr: Some(expression),
                            generation_expr_mode,
                            ..
                        } => Some((expression, generation_expr_mode)),
                        _ => None,
                    })
            else {
                continue;
            };
            let Some(column) = columns
                .iter_mut()
                .find(|column| column.name.eq_ignore_ascii_case(&definition.name.value))
            else {
                continue;
            };
            // Without a word for it, SQLite stores nothing and computes on read.
            let mode = match mode {
                Some(GeneratedExpressionMode::Stored) => "STORED",
                Some(GeneratedExpressionMode::Virtual) | None => "VIRTUAL",
            };
            column.default = Some(format!("GENERATED ALWAYS AS ({expression}) {mode}"));
        }
        Ok(())
    }

    /// The relation's own `CREATE` first, then its indexes and triggers in
    /// the order they were made. An index SQLite made for a constraint has no
    /// text, and is declared by the table's.
    pub(super) fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        let listed = (self.run)(&format!(
            "SELECT sql FROM {}.sqlite_master
             WHERE tbl_name = {} COLLATE NOCASE AND sql IS NOT NULL
             ORDER BY type NOT IN ('table', 'view'), rowid",
            self.engine.quote_identifier(schema),
            self.engine.quote_literal(relation),
        ))?;
        let statements = column_of(&listed, "sql")?;
        if statements.is_empty() {
            return Err(plain_error(format!("{schema} has no relation {relation}.")));
        }
        Ok(statements.join(";\n") + ";")
    }

    /// An index the user wrote has its `CREATE INDEX` in `sqlite_master`. One
    /// SQLite created to enforce a `UNIQUE` or `PRIMARY KEY` has no row there at
    /// all, so its definition is reconstructed from the columns it covers.
    fn indexes(&self, schema: &str, relation: &str) -> Result<Vec<Index>, DbError> {
        let listed = (self.run)(&format!(
            "SELECT index_list.name AS object_name,
                    index_list.\"unique\" AS is_unique,
                    index_list.origin AS origin,
                    index_list.partial AS partial,
                    COALESCE(sqlite_master.sql, '') AS definition,
                    key_column.name AS column_name,
                    key_column.\"desc\" AS descending
             FROM pragma_index_list({relation}{schema}) AS index_list
             JOIN pragma_index_xinfo(index_list.name{schema}) AS key_column
             LEFT JOIN {schema_identifier}.sqlite_master
                    ON sqlite_master.type = 'index'
                   AND sqlite_master.name = index_list.name
             WHERE key_column.key = 1
             ORDER BY index_list.name, key_column.seqno",
            relation = self.engine.quote_literal(relation),
            schema = self.argument(schema),
            schema_identifier = self.engine.quote_identifier(schema),
        ))?;

        let cell = |row, column| required_cell(&listed, row, column);
        let mut indexes = Vec::new();
        // One row per key column, grouped by `object_name`, the first.
        for rows in listed.rows.chunk_by(|a, b| a.get(0) == b.get(0)) {
            let first = &rows[0];
            let sql = cell(first, "definition")?;
            let (written, predicate) = written_index(sql);
            let keys = rows
                .iter()
                .map(|row| {
                    let descending = cell(row, "descending")? == "1";
                    Ok((optional_cell(&listed, row, "column_name"), descending))
                })
                .collect::<Result<Vec<_>, DbError>>()?;
            let columns = keys
                .iter()
                .enumerate()
                .map(|(at, key)| match key {
                    (Some(name), true) => format!("{name} DESC"),
                    (Some(name), false) => name.to_string(),
                    // An expression has no name, so it is shown as written.
                    (None, _) => written.get(at).unwrap_or(&"(expression)").to_string(),
                })
                .collect();
            let unique = cell(first, "is_unique")? != "0";
            let partial = cell(first, "partial")? == "1";
            let definition = match sql {
                "" => {
                    let covered: Vec<String> = keys
                        .iter()
                        .filter_map(|(name, _)| name.map(str::to_string))
                        .collect();
                    format!(
                        "{} ({})",
                        if unique { "UNIQUE" } else { "INDEX" },
                        quoted_list(&covered)
                    )
                }
                sql => sql.to_string(),
            };
            indexes.push(Index {
                name: cell(first, "object_name")?.to_string(),
                kind: match (cell(first, "origin")?, unique) {
                    ("pk", _) => IndexKind::Primary,
                    (_, true) => IndexKind::Unique,
                    (_, false) => IndexKind::Plain,
                },
                columns,
                predicate: predicate.filter(|_| partial).map(str::to_string),
                definition,
            });
        }

        Ok(indexes)
    }

    /// The primary key and the foreign keys.
    ///
    /// `CHECK` constraints are deliberately absent: SQLite keeps them only
    /// inside the `CREATE TABLE` text, and recovering them means parsing DDL to
    /// show it back, which is a worse trade than not showing it.
    fn constraints(&self, schema: &str, relation: &str) -> Result<Vec<NamedDefinition>, DbError> {
        let mut constraints = Vec::new();

        let key = self.primary_key(schema, relation)?;
        if !key.is_empty() {
            constraints.push(NamedDefinition {
                name: "PRIMARY KEY".into(),
                definition: format!("PRIMARY KEY ({})", quoted_list(&key)),
            });
        }

        let listed = (self.run)(&format!(
            "SELECT id AS constraint_id,
                    \"table\" AS target_relation,
                    \"from\" AS source_column,
                    COALESCE(\"to\", '') AS target_column
             FROM pragma_foreign_key_list({relation}{schema})
             ORDER BY id, seq",
            relation = self.engine.quote_literal(relation),
            schema = self.argument(schema),
        ))?;

        // One constraint spans one row per column, so the rows are grouped here
        // rather than with `group_concat`, whose ordering clause is newer than
        // the oldest SQLite this could be pointed at.
        let mut current: Option<(String, KeyGroup)> = None;
        for row in &listed.rows {
            let id = required_cell(&listed, row, "constraint_id")?.to_string();
            let target = required_cell(&listed, row, "target_relation")?.to_string();
            let source_column = required_cell(&listed, row, "source_column")?.to_string();
            let target_column = required_cell(&listed, row, "target_column")?.to_string();

            match &mut current {
                Some((seen, key)) if *seen == id => {
                    key.sources.push(source_column);
                    if !target_column.is_empty() {
                        key.targets.push(target_column);
                    }
                }
                _ => {
                    if let Some((_, key)) = current.take() {
                        constraints.push(key.into());
                    }
                    current = Some((
                        id,
                        KeyGroup {
                            target,
                            sources: vec![source_column],
                            targets: Vec::from_iter(
                                (!target_column.is_empty()).then_some(target_column),
                            ),
                        },
                    ));
                }
            }
        }
        if let Some((_, key)) = current {
            constraints.push(key.into());
        }

        Ok(constraints)
    }

    /// The same pragma as [`Connection::constraints`], kept as fields: one
    /// entry per column of every foreign key, in key order.
    fn foreign_keys(&self, schema: &str, relation: &str) -> Result<Vec<ForeignKey>, DbError> {
        let listed = (self.run)(&format!(
            "SELECT id AS constraint_id,
                    \"table\" AS target_relation,
                    \"from\" AS source_column,
                    COALESCE(\"to\", '') AS target_column
             FROM pragma_foreign_key_list({relation}{schema})
             ORDER BY id, seq",
            relation = self.engine.quote_literal(relation),
            schema = self.argument(schema),
        ))?;

        let mut listed_keys = Vec::with_capacity(listed.rows.len());
        for row in &listed.rows {
            listed_keys.push((
                required_cell(&listed, row, "constraint_id")?.to_string(),
                required_cell(&listed, row, "target_relation")?.to_string(),
                required_cell(&listed, row, "source_column")?.to_string(),
                required_cell(&listed, row, "target_column")?.to_string(),
            ));
        }

        let mut parent_keys: HashMap<String, Vec<String>> = HashMap::new();
        let mut keys = Vec::new();
        for group in listed_keys.chunk_by(|a, b| a.0 == b.0) {
            let target = &group[0].1;
            let mut columns = Vec::with_capacity(group.len());
            for (position, (_, _, source, target_column)) in group.iter().enumerate() {
                let referenced_column = if target_column.is_empty() {
                    // A null `to` means the key references the parent's primary
                    // key without naming its columns, so the gap is filled from
                    // that key -- positionally, which is the correspondence the
                    // pragma's own `seq` order gives both sides.
                    if !parent_keys.contains_key(target) {
                        parent_keys.insert(target.clone(), self.primary_key(schema, target)?);
                    }
                    match parent_keys[target].get(position) {
                        Some(column) => column.clone(),
                        // A parent whose key cannot be stated gets no arrow at
                        // all: a `WHERE` aimed at a column that does not exist
                        // is worse than no navigation.
                        None => break,
                    }
                } else {
                    target_column.clone()
                };

                columns.push(ForeignKey {
                    column: source.clone(),
                    // A SQLite foreign key may not reference an attached
                    // database, so the parent of every key is in the database
                    // the key itself is in -- which is why the pragma reports no
                    // schema for one.
                    referenced_schema: schema.to_string(),
                    referenced_table: target.clone(),
                    referenced_column,
                });
            }

            if columns.len() == group.len() {
                keys.extend(columns);
            }
        }

        Ok(keys)
    }
}

/// One foreign key's rendering, gathered across the rows the pragma spreads it
/// over. Named for the grouping it does rather than for the key, because
/// [`ForeignKey`] is now the key as fields and this is the DDL text beside it.
struct KeyGroup {
    target: String,
    sources: Vec<String>,
    /// Empty when the key references the target's primary key without naming
    /// its columns, which SQLite reports as a null `to`.
    targets: Vec<String>,
}

impl From<KeyGroup> for NamedDefinition {
    fn from(key: KeyGroup) -> Self {
        let references = if key.targets.is_empty() {
            Engine::Sqlite.quote_identifier(&key.target)
        } else {
            format!(
                "{} ({})",
                Engine::Sqlite.quote_identifier(&key.target),
                quoted_list(&key.targets)
            )
        };

        Self {
            // SQLite does not report a constraint's name, so the columns it
            // constrains are what distinguishes one from another on a table
            // with more than one.
            name: format!("FOREIGN KEY ({})", quoted_list(&key.sources)),
            definition: format!(
                "FOREIGN KEY ({}) REFERENCES {references}",
                quoted_list(&key.sources)
            ),
        }
    }
}

/// One column as SQLite describes it: where the value came from.
///
/// All three are absent together for a computed column. The plumbing between
/// the description and [`resolve_edit_target`] stops in this module.
struct ProbedColumn {
    schema: Option<String>,
    table: Option<String>,
    column: Option<String>,
    /// A row read held a BLOB here. SQLite stores one in a column of any
    /// declared type, and its rendering, `x'…'`, is also a text such a column
    /// can hold, so no predicate spelled from it names that row alone.
    blob: bool,
    /// A row read held an infinite REAL here, which renders as `inf`, also a
    /// text the column can hold.
    infinite: bool,
}

/// The one table every column that came from a table came from.
///
/// A result set spanning two of them is a join, and a row of it is not a row of
/// either table, so there is nothing to write back to. A result set spanning
/// none is entirely computed. Two tables of the same name in different attached
/// databases are two tables, which is why the schema is half of the answer.
fn sole_table(probed: &[ProbedColumn]) -> Option<(String, String)> {
    let mut named = probed
        .iter()
        .filter_map(|column| Some((column.schema.clone()?, column.table.clone()?)));
    let first = named.next()?;
    named.all(|table| table == first).then_some(first)
}

/// Whether no two result columns read the same table column.
///
/// Two result columns reading the same table column are the two sides of a
/// self-join, and no driver reports the alias that tells them apart. The key
/// is located by position, so it would resolve to whichever side came first
/// and write the edit at the other row's key; the same shape also generates
/// one SET clause per side for the same column. Refusing the whole result set
/// is one answer to both.
fn reads_each_column_once(probed: &[ProbedColumn]) -> bool {
    let mut origins = HashSet::new();
    probed
        .iter()
        .filter_map(origin_of)
        .all(|column| origins.insert(column))
}

/// The real column name behind a result column. The caller has already
/// established that the columns carrying a table all carry the same one, so
/// carrying a table at all means carrying this one.
fn origin_of(column: &ProbedColumn) -> Option<String> {
    column.table.as_ref().and(column.column.clone())
}

/// The description decided against the table's key.
///
/// Refuses unless *every* primary key column is present in the result set: a
/// partial key matches more rows than the one the user is looking at, and an
/// empty one matches all of them.
fn resolve_edit_target(
    probed: &[ProbedColumn],
    schema: &str,
    table: &str,
    key: &[String],
) -> Option<EditTarget> {
    if !reads_each_column_once(probed) {
        return None;
    }
    let keys = key
        .iter()
        .map(|name| {
            probed
                .iter()
                .position(|column| origin_of(column).as_deref() == Some(name.as_str()))
        })
        .collect::<Option<Vec<usize>>>()?;
    if keys.is_empty() {
        return None;
    }

    Some(EditTarget {
        schema: schema.to_string(),
        table: table.to_string(),
        columns: probed.iter().map(origin_of).collect(),
        keys,
        ..Default::default()
    })
}

/// One column of a table as `table_xinfo` describes it.
struct TableColumn {
    name: String,
    /// The type as the table declares it, possibly empty.
    declared: String,
    /// A generated column: matched, never set.
    generated: bool,
}

/// Whether `=` against a literal finds a column's values as the grid shows
/// them. Fail closed: only the affinities the apply was probed on are listed.
///
/// ponytail: INTEGER, TEXT and REAL, by SQLite's own rules for a declared
/// type; NUMERIC affinity (`numeric`, `decimal`, `date`, `boolean`) and a
/// column with no declared type are not, so a keyless table holding one is
/// read-only until its matching is probed. Nor is BLOB: a blob renders as
/// `x'…'`, which the writer quotes as that text, and a text is never equal to
/// a blob.
fn is_matchable(declared: &str) -> bool {
    let declared = declared.to_ascii_uppercase();
    !declared.is_empty()
        && ["INT", "CHAR", "CLOB", "TEXT", "REAL", "FLOA", "DOUB"]
            .iter()
            .any(|word| declared.contains(word))
}

/// The target of a result set over a table with no primary key: every column
/// of the table names the row, a NULL as `IS NULL`, the generated columns
/// matched but never set. Or the reason it cannot be, when the user can do
/// something about it.
///
/// Never a unique key and never the rowid (neither is in the result set the
/// grid reads its values from), and never some of the columns: a column left
/// out of the `WHERE` matches rows the user is not looking at, so a column that
/// cannot be matched by its value, or that the result omits, makes the whole
/// result read-only.
fn resolve_keyless_target(
    probed: &[ProbedColumn],
    schema: &str,
    table: &str,
    described: &[TableColumn],
) -> (Option<EditTarget>, Option<String>) {
    // A view, a virtual table or a table that is gone describes no columns.
    if described.is_empty() || !reads_each_column_once(probed) {
        return (None, None);
    }
    if probed.iter().any(|column| origin_of(column).is_none()) {
        return (None, None);
    }
    let refusal = |what: String| {
        Some(format!(
            "A table without a primary key is edited by matching every column, and {what}."
        ))
    };
    if let Some(column) = probed.iter().find(|column| column.blob) {
        return (
            None,
            refusal(format!(
                "{} holds a BLOB, which cannot be matched by its value",
                origin_of(column).unwrap_or_default()
            )),
        );
    }
    if let Some(column) = probed.iter().find(|column| column.infinite) {
        return (
            None,
            refusal(format!(
                "{} holds an infinite REAL, which cannot be matched by its value",
                origin_of(column).unwrap_or_default()
            )),
        );
    }
    if let Some(column) = described
        .iter()
        .find(|column| !is_matchable(&column.declared))
    {
        let declared = match column.declared.as_str() {
            "" => "no declared type",
            declared => declared,
        };
        return (
            None,
            refusal(format!(
                "{} ({declared}) cannot be matched by its value",
                column.name
            )),
        );
    }
    let mut keys = Vec::new();
    let mut fixed = Vec::new();
    for column in described {
        let Some(at) = probed
            .iter()
            .position(|probed| origin_of(probed).as_deref() == Some(column.name.as_str()))
        else {
            return (
                None,
                refusal(format!("{} is not in the result", column.name)),
            );
        };
        keys.push(at);
        if column.generated {
            fixed.push(at);
        }
    }

    let target = EditTarget {
        schema: schema.to_string(),
        table: table.to_string(),
        columns: probed.iter().map(origin_of).collect(),
        keys,
        row_match: RowMatch::EveryColumn { fixed },
        ..Default::default()
    };
    (Some(target), None)
}

/// An FK can match child values that their own unique index treats as distinct.
fn apply_graph_uniqueness(
    connection: &rusqlite::Connection,
    graph: &mut SchemaGraph,
    columns: &QueryResult,
    unique_keys: &QueryResult,
    foreign_keys: &QueryResult,
) -> Result<(), DbError> {
    let mut strict_any = HashSet::new();
    for row in &columns.rows {
        if optional_cell(columns, row, "strict_any") == Some("1") {
            strict_any.insert((
                required_cell(columns, row, "table_schema")?,
                required_cell(columns, row, "table_name")?,
                required_cell(columns, row, "column_name")?,
            ));
        }
    }

    let mut indexes: HashMap<_, HashMap<_, Vec<_>>> = HashMap::new();
    for row in &unique_keys.rows {
        let table = (
            required_cell(unique_keys, row, "table_schema")?,
            required_cell(unique_keys, row, "table_name")?,
        );
        indexes
            .entry(table)
            .or_default()
            .entry(required_cell(unique_keys, row, "constraint_name")?)
            .or_default()
            .push((
                required_cell(unique_keys, row, "column_name")?,
                required_cell(unique_keys, row, "collation")?,
            ));
    }

    let mut referenced_indexes: HashMap<_, Vec<_>> = HashMap::new();
    for row in &foreign_keys.rows {
        let key = (
            required_cell(foreign_keys, row, "table_schema")?,
            required_cell(foreign_keys, row, "table_name")?,
            required_cell(foreign_keys, row, "constraint_name")?,
        );
        referenced_indexes
            .entry(key)
            .or_default()
            .push(optional_cell(
                foreign_keys,
                row,
                "referenced_index_collation",
            ));
    }

    for key in &mut graph.keys {
        key.child_unique = Some(false);
        let child = &graph.tables[key.table as usize];
        let child_table = (child.schema.as_ref(), child.name.as_ref());
        let Some(indexes) = indexes.get(&child_table) else {
            continue;
        };
        let KeyTarget::Table { table, columns } = &key.referenced else {
            continue;
        };
        let parent = &graph.tables[*table as usize];
        let implicit_collations = referenced_indexes
            .get(&(child_table.0, child_table.1, key.name.as_ref()))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let comparisons: Vec<_> = key
            .columns
            .iter()
            .zip(columns.iter().zip(implicit_collations))
            .filter_map(|(&from, (&to, &index_collation))| {
                let from = &child.columns[from as usize];
                let to = &parent.columns[to as usize];
                let child_affinity = comparison_affinity(
                    &graph.types[from.type_label as usize],
                    strict_any.contains(&(child_table.0, child_table.1, from.name.as_ref())),
                );
                let parent_affinity = comparison_affinity(
                    &graph.types[to.type_label as usize],
                    strict_any.contains(&(
                        parent.schema.as_ref(),
                        parent.name.as_ref(),
                        to.name.as_ref(),
                    )),
                );
                if parent_affinity != ComparisonAffinity::None && parent_affinity != child_affinity
                {
                    return None;
                }

                // REFERENCES parent without a column list uses the parent's
                // primary-key index, including any collation on the index.
                let collation = if let Some(collation) = index_collation {
                    Cow::Borrowed(collation)
                } else {
                    let (_, collation, _, _, _) = connection
                        .column_metadata(
                            Some(parent.schema.as_ref()),
                            parent.name.as_ref(),
                            to.name.as_ref(),
                        )
                        .ok()?;
                    Cow::Owned(collation?.to_str().ok()?.to_owned())
                };
                Some((from.name.as_ref(), collation))
            })
            .collect();

        key.child_unique = Some(indexes.values().any(|index| {
            index.iter().all(|(column, collation)| {
                comparisons.iter().any(|(from, parent_collation)| {
                    column == from
                        && (collation.eq_ignore_ascii_case(parent_collation)
                            || (parent_collation.eq_ignore_ascii_case("BINARY")
                                && (collation.eq_ignore_ascii_case("NOCASE")
                                    || collation.eq_ignore_ascii_case("RTRIM"))))
                })
            })
        }));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum ComparisonAffinity {
    None,
    Text,
    Numeric,
}

fn comparison_affinity(declared: &str, strict_any: bool) -> ComparisonAffinity {
    // SQLite tests the substrings in this order. INTEGER, REAL and NUMERIC
    // all coerce numeric text before an FK lookup.
    let declared = declared.to_ascii_uppercase();
    if declared.contains("INT") {
        ComparisonAffinity::Numeric
    } else if ["CHAR", "CLOB", "TEXT"]
        .iter()
        .any(|part| declared.contains(part))
    {
        ComparisonAffinity::Text
    } else if declared.is_empty() || declared.contains("BLOB") || strict_any {
        ComparisonAffinity::None
    } else {
        ComparisonAffinity::Numeric
    }
}

/// One `sqlite_master` scan per schema, aliased to the column names
/// [`assemble_catalog`] reads rather than to SQLite's own.
fn hidden_prefixes(hidden: &[&str], column: &str) -> String {
    hidden
        .iter()
        .map(|prefix| {
            format!(
                "\n                   AND {column} NOT LIKE '{}%' ESCAPE '\\'",
                prefix.replace('_', "\\_")
            )
        })
        .collect()
}

fn relations_sql(engine: Engine, schemas: &[String], hidden: &[&str]) -> String {
    let hidden = hidden_prefixes(hidden, "name");
    let scans: Vec<String> = schemas
        .iter()
        .map(|schema| {
            format!(
                "SELECT {schema_literal} AS schema_name,
                        name AS relation_name,
                        CASE type
                            WHEN 'table' THEN 'table'
                            WHEN 'view' THEN 'view'
                        END AS relation_kind
                 FROM {schema_identifier}.sqlite_master
                 WHERE type IN ('table', 'view')
                   AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'{hidden}",
                schema_literal = engine.quote_literal(schema),
                schema_identifier = engine.quote_identifier(schema),
            )
        })
        .collect();

    format!(
        "{}\nORDER BY schema_name, relation_name",
        scans.join("\nUNION ALL\n")
    )
}

/// Every row's value for one column, for the pragmas that return a single
/// column and would otherwise each grow their own loop.
fn column_of(result: &QueryResult, column: &str) -> Result<Vec<String>, DbError> {
    result
        .rows
        .iter()
        .map(|row| required_cell(result, row, column).map(str::to_string))
        .collect()
}

/// The key list and the `WHERE` condition of a `CREATE INDEX` as it was
/// written. SQLite keeps neither in a catalog: `pragma_index_xinfo` gives an
/// expression no name, and a partial index's condition is only in this text.
/// A comment is stepped over like a quoted string, so a `)` or `,` inside one
/// ends nothing, and one before or after a key is left out of it.
fn written_index(sql: &str) -> (Vec<&str>, Option<&str>) {
    let (mut depth, mut start, mut end, mut at) = (0, 0, 0, 0);
    let mut keys = Vec::new();
    while let Some(c) = sql[at..].chars().next() {
        let rest = &sql[at..];
        if let Some(length) = comment_length(rest) {
            at += length;
            continue;
        }
        let step = match c {
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                rest[1..].find(close).map_or(rest.len(), |close| close + 2)
            }
            '(' => {
                depth += 1;
                if depth == 1 {
                    start = at + 1;
                }
                1
            }
            ',' if depth == 1 => {
                keys.push(past_comments(&sql[start..end.max(start)]));
                start = at + 1;
                1
            }
            ')' if depth == 1 => {
                keys.push(past_comments(&sql[start..end.max(start)]));
                let rest = past_comments(&sql[at + 1..]);
                let predicate = rest
                    .get(..5)
                    .filter(|word| word.eq_ignore_ascii_case("WHERE"))
                    .map(|_| rest[5..].trim());
                return (keys, predicate);
            }
            ')' => {
                depth -= 1;
                1
            }
            c => c.len_utf8(),
        };
        if !c.is_whitespace() {
            end = at + step;
        }
        at += step;
    }
    (Vec::new(), None)
}

/// `text` from its first character that is neither blank nor in a comment.
fn past_comments(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        match comment_length(text) {
            Some(length) => text = &text[length..],
            None => return text,
        }
    }
}

/// How long the comment `text` starts with is, an unclosed one running to
/// the end.
fn comment_length(text: &str) -> Option<usize> {
    if let Some(rest) = text.strip_prefix("/*") {
        Some(rest.find("*/").map_or(text.len(), |close| close + 4))
    } else if text.starts_with("--") {
        Some(text.find('\n').map_or(text.len(), |close| close + 1))
    } else {
        None
    }
}

fn quoted_list(names: &[String]) -> String {
    names
        .iter()
        .map(|name| Engine::Sqlite.quote_identifier(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A value as text.
///
/// Postgres has the server do this and hands dbdelve the result; here it is
/// dbdelve's decision, so each one is made to be reversible — what the grid shows
/// is something SQLite would accept back.
fn render<'a>(
    value: ValueRef<'a>,
    columns: &[Column],
    index: usize,
    row: usize,
) -> Result<Option<Cow<'a, str>>, DbError> {
    Ok(match value {
        ValueRef::Null => None,
        ValueRef::Integer(integer) => Some(integer.to_string().into()),
        ValueRef::Real(real) => Some(render_real(real).into()),
        // A database whose text was written as something other than UTF-8 can
        // return bytes that are not text at all. Postgres raises the same error
        // for the same reason, naming the column.
        ValueRef::Text(bytes) => Some(
            std::str::from_utf8(bytes)
                .map_err(|_| non_utf8_error(columns, index, row))?
                .into(),
        ),
        // SQLite's own literal syntax for a blob, rather than bare hex, so a
        // value copied out of the grid is a value that can be pasted into a
        // statement.
        ValueRef::Blob(bytes) => Some(format!("x'{}'", hex::encode_upper(bytes)).into()),
    })
}

/// A real keeps its point even when it is whole. Rust renders `1.0` as `1`,
/// which in a SQLite grid is the rendering of an integer, and the difference
/// between the two storage classes is one the user is entitled to see.
pub(super) fn render_real(real: f64) -> String {
    let rendered = real.to_string();
    match real.is_finite() && !rendered.contains(['.', 'e', 'E']) {
        true => format!("{rendered}.0"),
        false => rendered,
    }
}

/// `submission` is what the user ran, which is not what SQLite was parsing: a
/// statement after the first is prepared from a tail of it, and the offset in
/// the error is into that tail. The error carries the tail, so the prefix to add
/// back is what the two lengths differ by — and if it does not turn out to be a
/// tail, there is no offset rather than a wrong one.
fn query_error(error: &rusqlite::Error, submission: &str) -> DbError {
    match error {
        rusqlite::Error::SqlInputError {
            msg, sql, offset, ..
        } => DbError {
            message: msg.clone(),
            position: usize::try_from(*offset)
                .ok()
                .filter(|offset| submission.ends_with(sql.as_str()) && *offset <= sql.len())
                .map(|offset| submission.len() - sql.len() + offset),
        },
        other => DbError {
            message: describe(other),
            position: None,
        },
    }
}

/// Deliberately no `SQLITE_OPEN_CREATE`. With it, a mistyped path is an empty
/// database that opens successfully and then reports an empty catalog, which
/// reads as "this database has nothing in it" rather than "this is not the file
/// you meant". dbdelve would also have littered a file onto the user's disk to
/// tell them so.
///
/// `SQLITE_OPEN_URI` is off for the same reason: the path came out of the URL
/// already, and leaving URI parsing on would make a path containing `?` mean
/// something other than itself.
fn open_file(path: &std::path::Path, read_only: bool) -> Result<rusqlite::Connection, DbError> {
    let access = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    rusqlite::Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(
        |error| {
            plain_error(format!(
                "Cannot open {}: {}",
                path.display(),
                describe(&error)
            ))
        },
    )
}

/// Whether the file at `path` is in WAL journal mode, read from its header:
/// after the `SQLite format 3\0` magic, bytes 18 and 19 are the file format
/// write and read versions, 2 and 2 for WAL and 1 and 1 for a rollback journal.
/// `None` for a file that is missing, shorter than the fields, not a SQLite
/// database, or carrying any other pair (a version this reader does not know),
/// so a caller can tell "rollback" from "cannot say".
pub(super) fn journal_is_wal(path: &str) -> Option<bool> {
    use std::io::Read;

    let mut header = Vec::with_capacity(100);
    std::fs::File::open(crate::store::home_expanded(path))
        .ok()?
        .take(100)
        .read_to_end(&mut header)
        .ok()?;
    if header.len() < 20 || !header.starts_with(b"SQLite format 3\0") {
        return None;
    }
    match (header[18], header[19]) {
        (1, 1) => Some(false),
        (2, 2) => Some(true),
        _ => None,
    }
}

/// One submission run on a session already held: the statements, stepped as
/// SQLite splits them, and what `fetch` asks of the last one's rows, with the
/// columns that statement was read from. Everything [`Connection::run`] does
/// under its lock, which is not reentrant: a sequence that holds the lock for
/// itself ([`Connection::apply_verified`]) sends each statement through this.
fn ran(
    connection: &rusqlite::Connection,
    sql: &str,
    fetch: Fetch,
) -> Result<(QueryResult, Vec<ProbedColumn>), DbError> {
    let mut result = QueryResult::default();
    let mut probed = Vec::new();
    // How long the kept rows took, once there were as many as the limit.
    let mut filled = None;
    let mut past_limit = false;

    // Whether this submission is the one that opened a transaction, asked
    // before it runs: a transaction the user began in an earlier run is
    // theirs to finish, not dbdelve's to discard on their next typo.
    let outside_a_transaction = connection.is_autocommit();

    let outcome = (|| -> Result<(), DbError> {
        // SQLite splits the submission itself, using the tail its own
        // parser reports. dbdelve's tree-sitter grammar could have done it,
        // but then a statement SQLite accepts and the grammar does not
        // would become a statement dbdelve refuses to send — and what the
        // user types goes to the engine verbatim.
        let mut batch = Batch::new(connection, sql);

        // Timed from here, not from the call: one connection serialises a
        // profile's queries, and time spent waiting behind the catalog load
        // is not time spent on this statement.
        let started = Instant::now();
        let mut builder = RowBuilder::default();
        while let Some(mut statement) = batch.next().map_err(|error| query_error(&error, sql))? {
            // Both borrow the statement, and running it needs it mutably,
            // so everything the description says is taken first.
            let columns: Vec<Column> = statement
                .columns()
                .iter()
                .map(|column| Column {
                    name: column.name().to_string(),
                    // Lowercased because Postgres names its types in lower
                    // case and both engines' tags appear in the same grid;
                    // SQLite's is whatever case the `CREATE TABLE` used.
                    data_type: column.decl_type().map(str::to_lowercase),
                })
                .collect();
            // The exporter selects literal syntax from the declared type,
            // but SQLite can store a different class in every row. Check
            // before rendering loses the distinction between 42 and '42'.
            let copy_types = fetch
                .feed
                .and_then(|feed| feed.0.copy_computed.as_ref())
                .map(|computed| {
                    columns
                        .iter()
                        .map(|column| {
                            if computed.contains(&column.name) {
                                return None;
                            }
                            let ty = column.data_type.as_deref().unwrap_or_default();
                            Some((
                                Engine::Sqlite.is_binary_type(ty),
                                Engine::Sqlite.is_numeric_type(ty),
                            ))
                        })
                        .collect::<Vec<_>>()
                });
            let mut described: Vec<ProbedColumn> = if fetch.skip_edit_target {
                Vec::new()
            } else {
                statement
                    .columns_with_metadata()
                    .iter()
                    .map(|column| ProbedColumn {
                        schema: column.database_name().map(str::to_string),
                        table: column.table_name().map(str::to_string),
                        column: column.origin_name().map(str::to_string),
                        blob: false,
                        infinite: false,
                    })
                    .collect()
            };

            // No columns is a command rather than a query, and only a
            // command has rows to have affected.
            if columns.is_empty() {
                statement
                    .execute([])
                    .map_err(|error| query_error(&error, sql))?;
                result.rows_affected = Some(connection.changes());
                continue;
            }

            // One selection can carry several statements, and the grid shows
            // one result set, so each new description starts the kept set
            // over and the last statement wins. The declared types came
            // with the description, so the rows are shown by type from the
            // first.
            if let Some(feed) = fetch.feed {
                feed.begin(columns.clone());
            }
            let typed = fetch.keeps_storage_classes();
            result.cell_types.clear();
            let mut rows = Vec::new();
            let mut bytes = 0;
            // This set's rows, kept or not, and kept: a fed row is not in
            // `rows` to be counted.
            let (mut returned, mut kept) = (0, 0);
            filled = None;
            let mut stepped = statement
                .query([])
                .map_err(|error| query_error(&error, sql))?;
            while let Some(row) = stepped.next().map_err(|error| query_error(&error, sql))? {
                returned += 1;
                if fetch.full(kept, bytes, columns.len()) {
                    // There is no server to tell: a read is stopped by
                    // stepping it no further. Dropping `stepped` resets the
                    // statement, which ends the read transaction it opened
                    // and leaves one the user began as it was.
                    if fetch.reads_only {
                        result.stopped = Some(Stopped::AtLimit);
                        break;
                    }
                    continue;
                }
                kept += 1;
                if fetch.limit == Some(kept) {
                    filled = Some(started.elapsed());
                    if let Some(feed) = fetch.feed {
                        feed.fill();
                    }
                }
                let mut types = typed.then(|| Vec::with_capacity(columns.len()));
                for index in 0..columns.len() {
                    let value = row
                        .get_ref(index)
                        .map_err(|error| query_error(&error, sql))?;
                    if let Some(types) = &mut types {
                        types.push(match value {
                            ValueRef::Null => "null",
                            ValueRef::Integer(_) => "integer",
                            ValueRef::Real(_) => "real",
                            ValueRef::Text(_) => "text",
                            ValueRef::Blob(_) => "blob",
                        });
                    }
                    if let Some((binary, numeric)) =
                        copy_types.as_ref().and_then(|types| types[index])
                    {
                        let safe = match value {
                            ValueRef::Null => true,
                            ValueRef::Blob(_) => binary,
                            ValueRef::Integer(_) => numeric && !binary,
                            ValueRef::Real(real) => numeric && !binary && real.is_finite(),
                            ValueRef::Text(text) => {
                                !(binary
                                    || numeric
                                        && std::str::from_utf8(text)
                                            .ok()
                                            .and_then(|s| s.parse::<f64>().ok())
                                            .is_some_and(f64::is_finite))
                            }
                        };
                        if !safe {
                            return Err(plain_error("A value's storage class cannot be preserved by the column's SQL literal. Copy just the structure or duplicate the database.".into()));
                        }
                    }
                    if let Some(column) = described.get_mut(index) {
                        match value {
                            ValueRef::Blob(_) => column.blob = true,
                            ValueRef::Real(real) if !real.is_finite() => column.infinite = true,
                            _ => {}
                        }
                    }
                    let cell = render(value, &columns, index, returned)?;
                    builder.push(cell.as_deref());
                }
                if let Some(types) = types {
                    result.cell_types.push(types);
                }
                let cells = builder.finish()?;
                bytes += cells.text_len();
                match fetch.feed {
                    Some(feed) => feed.push(cells),
                    None => rows.push(cells),
                }
            }

            // A query's count is the rows it returned. `changes()` would
            // report whatever the statement before it modified, since
            // SQLite does not reset it for a select.
            result.rows_affected = Some(returned as u64);
            result.capped_from = (result.stopped.is_none() && returned > kept).then_some(returned);
            past_limit = returned > kept;
            result.columns = columns;
            result.rows = rows;
            result.bytes = bytes;
            probed = described;
            if result.stopped.is_some() {
                break;
            }
        }
        // Timed to the last kept row when rows past the limit came after
        // it: draining the statement is not the wait for these.
        result.elapsed = match filled {
            Some(filled) if past_limit => filled,
            _ => started.elapsed(),
        };
        Ok(())
    })();

    if let Err(error) = outcome {
        return Err(rolled_back(connection, outside_a_transaction, error));
    }

    Ok((result, probed))
}

/// End the transaction a failed batch left open, and say so in the error.
///
/// SQLite stops the batch at the failing statement, so the `COMMIT` dbdelve wrote
/// into the text never runs and the transaction stays open on a connection that
/// outlives the statement: the refresh that follows reads the uncommitted rows
/// back as though the apply had succeeded, and the next batch's `BEGIN` fails
/// inside it. The brackets are there to make the batch all-or-nothing; without
/// this they produce a third state instead, and one rendered as success.
///
/// Only a transaction *this* submission opened is rolled back, so one the user
/// began in an earlier run is theirs to finish. Which state the data is in is
/// the part the user cannot see for themselves, so the notice carries it rather
/// than the log.
fn rolled_back(
    connection: &rusqlite::Connection,
    outside_a_transaction: bool,
    error: DbError,
) -> DbError {
    if !outside_a_transaction || connection.is_autocommit() {
        return error;
    }

    let outcome = match connection.execute_batch("ROLLBACK") {
        Ok(()) => "The transaction the batch opened was rolled back; nothing it wrote remains."
            .to_string(),
        Err(failure) => format!(
            "The transaction the batch opened is still open: the rollback failed too. {}",
            describe(&failure)
        ),
    };
    DbError {
        message: format!("{}\n\n{outcome}", error.message),
        position: error.position,
    }
}

/// Prefer SQLite's own message. The driver wraps it in a variant name that adds
/// nothing a user would read.
fn describe(error: &rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
pub(super) mod graph_fixture {
    use super::*;

    /// Tables written to trip the graph read: names that differ in case from
    /// what refers to them, a key that names no parent column, a key into the
    /// table itself, and unique indexes that make nothing unique.
    pub const GRAPH_FIXTURE: &str = "
        CREATE TABLE parent (
            id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, a INT, b INT, UNIQUE (a, b)
        );
        CREATE TABLE node (id INTEGER PRIMARY KEY, parent_id INT REFERENCES node, label TEXT);
        CREATE TABLE child (
            x INT, y INT, parent_code TEXT, note TEXT,
            FOREIGN KEY (x, y) REFERENCES PARENT (A, B),
            FOREIGN KEY (parent_code) REFERENCES parent (code)
        );
        CREATE UNIQUE INDEX child_noted ON child (note) WHERE note IS NOT NULL;
        CREATE UNIQUE INDEX child_lowered ON child (lower(parent_code));
        CREATE TABLE lines (
            order_id INT NOT NULL, n INT NOT NULL, PRIMARY KEY (order_id, n)
        );
        CREATE VIEW seen AS SELECT 1 AS one;
    ";

    /// A rowid alias in its one disguise that is not one, and an index named
    /// like the primary key.
    pub const EDGE_FIXTURE: &str = "
        CREATE TABLE desc_key (id INTEGER PRIMARY KEY DESC);
        CREATE TABLE named (id INTEGER PRIMARY KEY, code TEXT);
        CREATE UNIQUE INDEX \"PRIMARY KEY\" ON named (code);
    ";

    /// One table's keys into a parent column named empty, into a primary key
    /// left implied (one composite, in key order unlike table order), and into
    /// a table with no primary key but a column named empty, which must pair
    /// with nothing, and into a primary key shorter than the key, which pairs
    /// its first column but not its second and so is left out whole. Column
    /// and table constraints are mixed, so a key read as another's would
    /// point elsewhere.
    pub const TARGET_FIXTURE: &str = "
        CREATE TABLE p (id INTEGER PRIMARY KEY, \"\" TEXT UNIQUE);
        CREATE TABLE pair (a INT, b INT, PRIMARY KEY (b, a));
        CREATE TABLE keyless (\"\" TEXT, z INT);
        CREATE TABLE short (k INT PRIMARY KEY);
        CREATE TABLE child (
            named TEXT REFERENCES p (\"\"),
            implied INT REFERENCES p,
            stray INT REFERENCES keyless,
            x INT, y INT, m INT, n INT,
            FOREIGN KEY (x, y) REFERENCES pair,
            FOREIGN KEY (m, n) REFERENCES short
        );
    ";

    pub fn assert_target_fixture(graph: &SchemaGraph) {
        use crate::db::graph::{KeyTarget, seed};

        let mut keys: Vec<_> = (graph.keys.iter())
            .map(|key| {
                let KeyTarget::Table { table, columns } = &key.referenced else {
                    panic!("{:?}", key.referenced);
                };
                (
                    seed::names(graph, key.table, &key.columns),
                    graph.tables[*table as usize].name.to_string(),
                    seed::names(graph, *table, columns),
                )
            })
            .collect();
        keys.sort();
        let key = |from: &[&str], table: &str, to: &[&str]| {
            let owned = |names: &[&str]| -> Vec<String> {
                names.iter().map(|name| name.to_string()).collect()
            };
            (owned(from), table.to_string(), owned(to))
        };
        assert_eq!(
            keys,
            [
                key(&["implied"], "p", &["id"]),
                key(&["named"], "p", &[""]),
                key(&["x", "y"], "pair", &["b", "a"]),
            ]
        );
    }

    pub fn assert_edge_fixture(graph: &SchemaGraph) {
        use crate::db::graph::seed;

        assert!(seed::column(graph, "desc_key", "id").nullable);
        let id = seed::column(graph, "named", "id");
        assert!(id.primary && id.unique);
        assert!(seed::column(graph, "named", "code").unique);
    }

    pub fn assert_graph_fixture(graph: &SchemaGraph) {
        use crate::db::graph::{KeyTarget, seed};

        let mut tables: Vec<&str> = graph.tables.iter().map(|t| t.name.as_ref()).collect();
        tables.sort();
        assert_eq!(tables, ["child", "lines", "node", "parent"]);

        let key_of = |table: &str| {
            graph
                .keys
                .iter()
                .filter(|key| key.table == seed::table_index(graph, table))
                .collect::<Vec<_>>()
        };
        let child = key_of("child");
        assert_eq!(child.len(), 2);
        let [composite, single] = if child[0].columns.len() == 2 {
            [child[0], child[1]]
        } else {
            [child[1], child[0]]
        };
        let parent = seed::table_index(graph, "parent");
        assert_eq!(
            seed::names(graph, composite.table, &composite.columns),
            ["x", "y"]
        );
        let KeyTarget::Table { table, columns } = &composite.referenced else {
            panic!("{:?}", composite.referenced);
        };
        assert_eq!(*table, parent);
        assert_eq!(seed::names(graph, parent, columns), ["a", "b"]);
        assert_eq!(
            seed::names(graph, single.table, &single.columns),
            ["parent_code"]
        );
        let KeyTarget::Table { columns, .. } = &single.referenced else {
            panic!("{:?}", single.referenced);
        };
        assert_eq!(seed::names(graph, parent, columns), ["code"]);

        let [own] = key_of("node")[..] else {
            panic!("node references itself once");
        };
        let KeyTarget::Table { table, columns } = &own.referenced else {
            panic!("{:?}", own.referenced);
        };
        assert_eq!(*table, own.table);
        assert_eq!(seed::names(graph, *table, columns), ["id"]);

        let id = seed::column(graph, "parent", "id");
        assert!(id.primary && id.unique && !id.nullable);
        assert!(seed::column(graph, "parent", "code").unique);
        assert!(!seed::column(graph, "parent", "a").unique);
        assert!(!seed::column(graph, "child", "note").unique);
        assert!(!seed::column(graph, "child", "parent_code").unique);
        let order = seed::column(graph, "lines", "order_id");
        assert!(order.primary && !order.unique && !order.nullable);
        assert!(seed::column(graph, "child", "x").foreign);
    }
}

/// Whether a verified apply's `COMMIT` error means the session went before it
/// answered. Never on a file, but for the one a test stages
/// (`tests::COMMIT_ANSWER_LOST`), so an unknown outcome can be driven through
/// the workspace's landing.
fn answer_lost(error: &DbError) -> bool {
    #[cfg(test)]
    return error.message == tests::LOST_ANSWER;
    #[cfg(not(test))]
    {
        let _ = error;
        false
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::db::{ColumnDefinition, RelationKind};

    thread_local! {
        /// Set, the next verified apply's `COMMIT` on this thread commits and
        /// then answers as a connection lost before its answer would:
        /// whether the draft landed is then not known to the workspace.
        pub(crate) static COMMIT_ANSWER_LOST: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// What that `COMMIT` answers.
    pub(super) const LOST_ANSWER: &str = "The connection was lost.";

    /// A connection over a database built in memory. Needs nothing external, so
    /// unlike the `live_` tests below these run everywhere.
    fn memory(setup: &str) -> Connection {
        memory_with_timeout(setup, 0)
    }

    fn memory_with_timeout(setup: &str, statement_timeout: u32) -> Connection {
        let connection = rusqlite::Connection::open_in_memory().expect("in-memory should open");
        connection.execute_batch(setup).expect("setup should apply");
        Connection::wrap(connection, statement_timeout, false)
    }

    /// The built-in list as the bundled build answers it: every built-in
    /// function, the grammar-defined names, minus the engine's own deny and
    /// egress names.
    fn built_in_list() -> String {
        let connection = rusqlite::Connection::open_in_memory().expect("in-memory should open");
        let mut statement = connection
            .prepare("SELECT DISTINCT lower(name) FROM pragma_function_list WHERE builtin = 1")
            .expect("the catalog answers");
        let mut names: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("the catalog answers")
            .collect::<Result<_, _>>()
            .expect("every name is text");
        let version: String = connection
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .expect("the version answers");
        assert!(
            names.iter().any(|name| name == "lower"),
            "the catalog answered nothing"
        );
        let spec = &crate::db::Engine::Sqlite.spec().sql;
        names.extend(
            crate::db::spec::GRAMMAR_FUNCTIONS
                .iter()
                .map(|name| name.to_string()),
        );
        // Operators and multi-word forms (`+`, `->>`, `is distinct from`) are
        // answered as functions but are never a call's bare name.
        names.retain(|name| {
            name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !spec.denied_functions.contains(&name.as_str())
                && !spec.egress_functions.contains(&name.as_str())
        });
        names.sort();
        names.dedup();
        let mut list = format!(
            "# SQLite {version} pragma_function_list WHERE builtin = 1, plus grammar-defined names, minus denied_functions and egress_functions.\n\
             # Written by the_built_in_list_is_written_from_the_bundled_catalog.\n"
        );
        for name in names {
            list.push_str(&name);
            list.push('\n');
        }
        list
    }

    #[test]
    fn the_built_in_list_is_the_bundled_catalogs_answer() {
        let committed: Vec<&str> = include_str!("functions/sqlite.txt").lines().collect();
        let fresh = built_in_list();
        assert_eq!(
            committed,
            fresh.lines().collect::<Vec<&str>>(),
            "src/db/functions/sqlite.txt is not what the bundled build answers; if the \
             sqlite pin moved, run the_built_in_list_is_written_from_the_bundled_catalog"
        );
    }

    #[test]
    #[ignore = "writes src/db/functions/sqlite.txt from the bundled build; run when the sqlite pin moves"]
    fn the_built_in_list_is_written_from_the_bundled_catalog() {
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/db/functions/sqlite.txt"),
            built_in_list(),
        )
        .expect("the list is written");
    }

    /// A step of a verified apply as `sql::draft_batch` writes it, over `birds`.
    fn step(
        kind: crate::db::StepKind,
        sql: &str,
        id: &str,
        before: &[(&str, Option<&str>)],
    ) -> crate::db::VerifiedStep {
        crate::db::VerifiedStep {
            sql: sql.into(),
            kind,
            reread: Some(format!(
                r#"SELECT * FROM "main"."birds" WHERE "id" = '{id}' LIMIT 2"#
            )),
            before: before
                .iter()
                .map(|(column, text)| crate::db::FetchedCell {
                    column: (*column).into(),
                    text: text.map(Into::into),
                    cell_type: None,
                    column_type: None,
                })
                .collect(),
            read_back: None,
            by_key: true,
        }
    }

    fn insert(id: &str, name: &str) -> crate::db::VerifiedStep {
        crate::db::VerifiedStep {
            sql: format!(r#"INSERT INTO "main"."birds" ("id", "name") VALUES ('{id}', '{name}')"#),
            kind: crate::db::StepKind::Insert,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        }
    }

    /// A keyless draft that deletes position 1 and then edits the row read at
    /// position 2: the delete's trigger closes the gap, which moves the row
    /// read at position 3 onto exactly the values the edit names, and the edit
    /// would count that row as its one. Refused before anything is written,
    /// while the same draft on a table no trigger rewrites applies.
    #[test]
    fn a_keyless_edit_after_a_write_a_trigger_follows_is_refused_unwritten() {
        use crate::db::{ApplyOutcome, ApplyStage, FetchedCell, StepKind, VerifiedStep};

        let keyless = |kind, sql: &str, pos: &str, name: &str| VerifiedStep {
            reread: crate::sql::row_reread(Engine::Sqlite, sql),
            sql: sql.into(),
            kind,
            before: [("pos", pos), ("name", name)]
                .iter()
                .map(|(column, text)| FetchedCell {
                    column: (*column).into(),
                    text: Some((*text).into()),
                    cell_type: None,
                    column_type: None,
                })
                .collect(),
            read_back: None,
            by_key: false,
        };
        let steps = [
            keyless(
                StepKind::Delete,
                r#"DELETE FROM "main"."queue" WHERE "pos" = '1' AND "name" = 'a'"#,
                "1",
                "a",
            ),
            keyless(
                StepKind::Update,
                r#"UPDATE "main"."queue" SET "name" = 'c' WHERE "pos" = '2' AND "name" = 'b'"#,
                "2",
                "b",
            ),
        ];
        assert!(steps.iter().all(|step| step.reread.is_some()));
        let table = "create table queue (pos integer, name text); \
                     insert into queue values (1, 'a'), (2, 'b'), (3, 'b');";
        let rows = |connection: &Connection| {
            let read = connection
                .query("select pos, name from queue order by pos", Fetch::default())
                .unwrap();
            read.rows
                .iter()
                .map(|row| format!("{}:{}", row.get(0).unwrap(), row.get(1).unwrap()))
                .collect::<Vec<_>>()
        };

        let compacted = memory(&format!(
            "{table} create trigger compact after delete on queue \
             begin update queue set pos = pos - 1 where pos > old.pos; end;"
        ));
        assert_eq!(
            compacted.apply_verified(&steps, &|| true),
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: plain_error(crate::db::KEYLESS_AFTER_A_WRITE.into()),
            }
        );
        assert_eq!(
            rows(&compacted),
            ["1:a", "2:b", "3:b"],
            "nothing was written"
        );
        assert!(compacted.connection.lock().unwrap().is_autocommit());

        let plain = memory(table);
        assert!(matches!(
            plain.apply_verified(&steps, &|| true),
            ApplyOutcome::Applied { affected: 2, .. }
        ));
        assert_eq!(rows(&plain), ["2:c", "3:b"]);
    }

    /// A foreign key that cascades from a table an earlier step wrote can
    /// rewrite the keyless table too; one that does nothing cannot.
    #[test]
    fn a_keyless_edit_under_a_cascade_from_an_earlier_write_is_refused() {
        use crate::db::{ApplyOutcome, StepKind, VerifiedStep};

        let insert = VerifiedStep {
            sql: r#"INSERT INTO "main"."nests" ("id") VALUES ('2')"#.into(),
            kind: StepKind::Insert,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        };
        let update = r#"UPDATE "main"."eggs" SET "n" = '5' WHERE "nest" = '1' AND "n" = '1'"#;
        let edit = VerifiedStep {
            reread: crate::sql::row_reread(Engine::Sqlite, update),
            sql: update.into(),
            kind: StepKind::Update,
            before: vec![
                crate::db::FetchedCell {
                    column: "nest".into(),
                    text: Some("1".into()),
                    cell_type: None,
                    column_type: None,
                },
                crate::db::FetchedCell {
                    column: "n".into(),
                    text: Some("1".into()),
                    cell_type: None,
                    column_type: None,
                },
            ],
            read_back: None,
            by_key: false,
        };
        let steps = [insert, edit];
        let with = |action: &str| {
            memory(&format!(
                "create table nests (id integer primary key); insert into nests values (1); \
                 create table eggs (nest integer references nests (id) {action}, n integer); \
                 insert into eggs values (1, 1);"
            ))
        };
        assert!(matches!(
            with("on delete cascade").apply_verified(&steps, &|| true),
            ApplyOutcome::Failed { .. }
        ));
        assert!(matches!(
            with("").apply_verified(&steps, &|| true),
            ApplyOutcome::Applied { affected: 2, .. }
        ));
    }

    /// A transaction the user opened on the connection, whatever the workspace
    /// read off their statements, is seen by the apply before it sends its
    /// own `BEGIN`, and left open: nothing is written and nothing ended.
    #[test]
    fn an_apply_inside_the_users_transaction_is_refused_and_leaves_it_open() {
        use crate::db::{ApplyOutcome, ApplyStage, StepKind};

        let connection = memory(
            "create table birds (id integer primary key, name text not null); \
             insert into birds values (1, 'wren');",
        );
        connection
            .query("BEGIN", Fetch::default())
            .expect("the user's BEGIN");
        let update = step(
            StepKind::Update,
            r#"UPDATE "main"."birds" SET "name" = 'robin' WHERE "id" = '1'"#,
            "1",
            &[("id", Some("1")), ("name", Some("wren"))],
        );
        assert_eq!(
            connection.apply_verified(&[update], &|| true),
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: crate::db::in_a_transaction(),
            }
        );
        let inner = connection.connection.lock().unwrap();
        assert!(
            !inner.is_autocommit(),
            "the user's transaction is still open"
        );
        drop(inner);
        assert_eq!(name_of(&connection, 1).as_deref(), Some("wren"));
    }

    fn name_of(connection: &Connection, id: i64) -> Option<String> {
        connection
            .connection
            .lock()
            .unwrap()
            .query_row("select name from birds where id = ?1", [id], |row| {
                row.get(0)
            })
            .ok()
    }

    #[test]
    fn an_update_or_insert_must_count_one_and_a_zero_delete_must_find_its_row_gone() {
        use crate::db::{ApplyOutcome, StepKind};

        let birds = "create table birds (id integer primary key, name text not null, label text); \
                     insert into birds values (1, 'wren', 'a'), (2, 'tit', 'a'), (3, 'jay', 'b');";
        let delete = |id: &str, name: &str| {
            step(
                StepKind::Delete,
                &format!(r#"DELETE FROM "main"."birds" WHERE "id" = '{id}'"#),
                id,
                &[("id", Some(id)), ("name", Some(name))],
            )
        };
        let update = |id: &str, name: &str| {
            step(
                StepKind::Update,
                &format!(r#"UPDATE "main"."birds" SET "name" = 'robin' WHERE "id" = '{id}'"#),
                id,
                &[("id", Some(id)), ("name", Some(name))],
            )
        };
        let apply = |connection: &Connection, steps: &[crate::db::VerifiedStep]| {
            connection.apply_verified(steps, &|| true)
        };
        let rows_of = |connection: &Connection| -> i64 {
            connection
                .connection
                .lock()
                .unwrap()
                .query_row("select count(*) from birds", [], |row| row.get(0))
                .unwrap()
        };

        // An UPDATE a trigger skipped counts none: the whole sequence, the
        // DELETE before it included, is rolled back.
        let connection = memory(&format!(
            "{birds} create trigger skips before update on birds when old.id = 2 \
             begin select raise(ignore); end;"
        ));
        assert_eq!(
            apply(&connection, &[delete("1", "wren"), update("2", "tit")]),
            ApplyOutcome::Miscounted {
                step: 1,
                count: Some(0)
            }
        );
        assert_eq!(rows_of(&connection), 3);
        assert_eq!(name_of(&connection, 2).as_deref(), Some("tit"));
        assert!(connection.connection.lock().unwrap().is_autocommit());

        // An UPDATE that reaches two rows is read again by its own predicate,
        // which finds both: nothing is written, and both keep their values.
        let connection = memory(birds);
        let mut both = update("1", "wren");
        both.sql = r#"UPDATE "main"."birds" SET "name" = 'robin' WHERE "label" = 'a'"#.into();
        both.reread = crate::sql::row_reread(Engine::Sqlite, &both.sql);
        assert_eq!(
            apply(&connection, &[both]),
            ApplyOutcome::Drifted(vec![(0, crate::db::Drift::Ambiguous(2))])
        );
        assert_eq!(name_of(&connection, 1).as_deref(), Some("wren"));
        assert_eq!(name_of(&connection, 2).as_deref(), Some("tit"));

        // One that counts one applies.
        let connection = memory(birds);
        assert_eq!(
            apply(&connection, &[update("1", "wren")]),
            ApplyOutcome::Applied {
                affected: 1,
                read_backs: Vec::new()
            }
        );
        assert_eq!(name_of(&connection, 1).as_deref(), Some("robin"));

        // A DELETE that counts none is a row an earlier DELETE took with it,
        // which the second read of its row finds gone.
        let connection = memory(&format!(
            "{birds} create trigger cascades after delete on birds when old.id = 1 \
             begin delete from birds where id = 2; end;"
        ));
        assert_eq!(
            apply(&connection, &[delete("1", "wren"), delete("2", "tit")]),
            ApplyOutcome::Applied {
                affected: 1,
                read_backs: Vec::new()
            }
        );
        assert_eq!(rows_of(&connection), 1);

        // One that counts none with its row still there was skipped, and is
        // refused.
        let connection = memory(&format!(
            "{birds} create trigger keeps before delete on birds when old.id = 2 \
             begin select raise(ignore); end;"
        ));
        assert_eq!(
            apply(&connection, &[delete("2", "tit")]),
            ApplyOutcome::Miscounted {
                step: 0,
                count: Some(0)
            }
        );
        assert_eq!(rows_of(&connection), 3);

        // An INSERT counts one, or is refused when a trigger skipped it.
        let connection = memory(&format!(
            "{birds} create trigger skips before insert on birds when new.id = 5 \
             begin select raise(ignore); end;"
        ));
        assert_eq!(
            apply(&connection, &[insert("4", "owl")]),
            ApplyOutcome::Applied {
                affected: 1,
                read_backs: Vec::new()
            }
        );
        assert_eq!(
            apply(&connection, &[delete("1", "wren"), insert("5", "kite")]),
            ApplyOutcome::Miscounted {
                step: 1,
                count: Some(0)
            }
        );
        assert_eq!(rows_of(&connection), 4, "the DELETE before it is undone");
        assert_eq!(name_of(&connection, 5), None);
    }

    #[test]
    fn a_verified_step_reads_its_row_back_inside_the_transaction() {
        use crate::db::{ApplyOutcome, StepKind};

        let setup = "create table birds (id integer primary key, name text not null); \
                     insert into birds values (1, 'wren');";
        let mut update = step(
            StepKind::Update,
            r#"UPDATE "main"."birds" SET "name" = 'robin' WHERE "id" = '1'"#,
            "1",
            &[("id", Some("1")), ("name", Some("wren"))],
        );
        update.read_back = crate::sql::row_read(Engine::Sqlite, &update.sql);
        let named = |outcome: ApplyOutcome| {
            let ApplyOutcome::Applied {
                affected,
                mut read_backs,
            } = outcome
            else {
                panic!("applied with its row read back, not {outcome:?}");
            };
            let (_, read) = read_backs.pop().expect("its row is read back");
            let name = read.columns.iter().position(|c| c.name == "name").unwrap();
            assert_eq!(read.rows.len(), 1);
            (affected, read.rows[0].get(name).map(str::to_owned))
        };

        let connection = memory(setup);
        assert_eq!(
            named(connection.apply_verified(std::slice::from_ref(&update), &|| true)),
            (1, Some("robin".to_string()))
        );
        assert!(connection.connection.lock().unwrap().is_autocommit());
    }

    #[test]
    fn a_verified_sequence_reads_every_row_before_it_writes_any() {
        use crate::db::{ApplyOutcome, Drift, StepKind};

        // The delete of row 1 rewrites row 2 behind it: a row read after that
        // write would be called changed, which is the draft's own cascade and
        // not a drift.
        let setup = "create table birds (id integer primary key, name text not null); \
                     insert into birds values (1, 'wren'), (2, 'tit'); \
                     create trigger cascades after delete on birds \
                     begin update birds set name = 'cascaded' where id = 2; end;";
        let delete = r#"DELETE FROM "main"."birds" WHERE "id" = '1'"#;
        let update = r#"UPDATE "main"."birds" SET "name" = 'robin' WHERE "id" = '2'"#;
        // The manifest of row 2 lists its columns in another order than the table.
        let steps = |second: &str| {
            [
                step(
                    StepKind::Delete,
                    delete,
                    "1",
                    &[("id", Some("1")), ("name", Some("wren"))],
                ),
                step(
                    StepKind::Update,
                    update,
                    "2",
                    &[("name", Some(second)), ("id", Some("2"))],
                ),
            ]
        };

        let connection = memory(setup);
        assert_eq!(
            connection.apply_verified(&steps("tit"), &|| true),
            ApplyOutcome::Applied {
                affected: 2,
                read_backs: Vec::new()
            }
        );
        assert_eq!(name_of(&connection, 1), None);
        assert_eq!(name_of(&connection, 2).as_deref(), Some("robin"));

        // The second row was changed after it was read: nothing is written, the
        // first row stays, and the session is left outside a transaction.
        let connection = memory(setup);
        assert_eq!(
            connection.apply_verified(&steps("tit, changed"), &|| true),
            ApplyOutcome::Drifted(vec![(1, Drift::Changed)])
        );
        assert_eq!(name_of(&connection, 1).as_deref(), Some("wren"));
        assert_eq!(name_of(&connection, 2).as_deref(), Some("tit"));
        assert!(connection.connection.lock().unwrap().is_autocommit());

        // Every drifted row is named, not the first alone.
        let connection = memory(setup);
        let mut both = steps("tit, changed");
        both[0].before[1].text = Some("wren, changed".into());
        assert_eq!(
            connection.apply_verified(&both, &|| true),
            ApplyOutcome::Drifted(vec![(0, Drift::Changed), (1, Drift::Changed)])
        );

        // A row another session deleted is gone, not changed.
        let connection = memory(setup);
        connection
            .connection
            .lock()
            .unwrap()
            .execute_batch("delete from birds where id = 2")
            .unwrap();
        assert_eq!(
            connection.apply_verified(&steps("tit"), &|| true),
            ApplyOutcome::Drifted(vec![(1, Drift::Gone)])
        );
        assert_eq!(name_of(&connection, 1).as_deref(), Some("wren"));
    }

    /// Runs until something stops it. The recursion has no termination
    /// condition, which is the shape of the runaway both of these are about.
    const FOREVER: &str = "
WITH RECURSIVE forever(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM forever)
SELECT count(*) FROM forever
";

    #[test]
    fn a_cancel_reaches_a_statement_run_alongside_on_the_profiles_own_connection() {
        // An in-memory database cannot be opened again, so the statement falls
        // back to the connection it was asked on.
        let connection = crate::db::Connection::Sqlite(memory(ACCOUNTS));
        let cancel = crate::db::CancelToken::alongside();
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                connection.cancel(&cancel).expect("cancelling cannot fail");
            });
            connection.query_alongside(FOREVER, &cancel, Fetch::default(), false)
        })
        .expect_err("the statement should be interrupted");
        assert!(
            crate::db::is_cancel(crate::db::Target::built_in(Engine::Sqlite), &error),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_cancel_that_found_a_statement_on_a_shared_session_is_sent_before_the_statement_lets_go() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let connection = crate::db::Connection::Sqlite(memory(""));
        let cancel = crate::db::CancelToken::alongside();
        let sent = AtomicBool::new(false);
        std::thread::scope(|scope| {
            crate::db::running_on(&cancel, &connection, |held, let_go| {
                assert!(held());
                let (found, finding) = std::sync::mpsc::channel();
                let (cancel, sent) = (&cancel, &sent);
                let sender = scope.spawn(move || {
                    cancel.stop_alongside(|alongside| {
                        found
                            .send(alongside.len())
                            .expect("the statement is listening");
                        // Long enough for a statement that did not wait to
                        // have let go and its session to have been taken.
                        std::thread::sleep(Duration::from_millis(100));
                        sent.store(true, Ordering::SeqCst);
                    })
                });
                assert_eq!(
                    finding.recv().ok(),
                    Some(1),
                    "the Cancel found the statement"
                );
                let_go();
                assert!(
                    sent.load(Ordering::SeqCst),
                    "the Cancel reached the session while the statement still held it"
                );
                assert!(sender.join().is_ok());
            });
        });
        assert_eq!(
            cancel.stop_alongside(|alongside| alongside.len()),
            Some(0),
            "a later Cancel reaches nothing"
        );
    }

    #[test]
    fn a_cancel_while_the_fallback_waits_drops_it_and_spares_the_statement_ahead() {
        let connection = crate::db::Connection::Sqlite(memory(""));
        let cancel = crate::db::CancelToken::alongside();
        let counted = "
WITH RECURSIVE counting(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM counting WHERE n < 10000000)
SELECT count(*) FROM counting
";
        let (ahead, lane) = std::thread::scope(|scope| {
            let ahead = scope.spawn(|| {
                connection.query(
                    counted,
                    &crate::db::CancelToken::default(),
                    Fetch::default(),
                )
            });
            std::thread::sleep(Duration::from_millis(100));
            let lane = scope
                .spawn(|| connection.query_alongside("SELECT 1", &cancel, Fetch::default(), false));
            std::thread::sleep(Duration::from_millis(100));
            connection.cancel(&cancel).expect("cancelling cannot fail");
            (ahead.join().unwrap(), lane.join().unwrap())
        });
        let ahead = ahead.expect("the statement ahead should not be stopped");
        assert_eq!(ahead.rows, vec![vec![Some("10000000".to_string())]]);
        let lane = lane.expect_err("the waiting statement should be dropped");
        assert_eq!(lane.message, "Cancelled before it was sent.");
    }

    #[test]
    fn a_schema_graph_reads_keys_through_the_pragma_functions() {
        let graph = memory(graph_fixture::GRAPH_FIXTURE)
            .schema_graph(&["main".into()])
            .expect("the graph should read");
        graph_fixture::assert_graph_fixture(&graph);
    }

    #[test]
    fn a_diagram_counts_the_whole_composite_unique_key() {
        use crate::diagram::{geometry::ChildMark, layout::schema};

        let graph = memory(
            "CREATE TABLE parent (tenant_id INTEGER, code INTEGER, PRIMARY KEY (tenant_id, code));
             CREATE TABLE child (
                id INTEGER PRIMARY KEY, tenant_id INTEGER NOT NULL, code INTEGER NOT NULL,
                UNIQUE (code, tenant_id),
                FOREIGN KEY (tenant_id, code) REFERENCES parent (tenant_id, code)
             );
             CREATE TABLE many_child (
                id INTEGER PRIMARY KEY, tenant_id INTEGER NOT NULL, code INTEGER NOT NULL,
                local_id INTEGER NOT NULL, UNIQUE (tenant_id, local_id),
                FOREIGN KEY (tenant_id, code) REFERENCES parent (tenant_id, code)
             );",
        )
        .schema_graph(&["main".into()])
        .unwrap();
        let layout = schema(&graph, false);
        let child_mark = |name| {
            let table = crate::db::graph::seed::table_index(&graph, name);
            layout
                .edges
                .iter()
                .find(|edge| graph.keys[edge.key as usize].table == table)
                .unwrap()
                .child_mark
        };
        assert_eq!(child_mark("child"), ChildMark::One);
        assert_eq!(child_mark("many_child"), ChildMark::Many);
    }

    #[test]
    fn a_diagram_compares_foreign_keys_like_sqlite() {
        use crate::diagram::{geometry::ChildMark, layout::schema};

        let graph = memory(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE parent (tenant INTEGER, code TEXT COLLATE NOCASE,
                                  PRIMARY KEY (tenant, code));
             CREATE TABLE binary_child (
                tenant INTEGER, code TEXT COLLATE NOCASE,
                FOREIGN KEY (tenant, code) REFERENCES parent (tenant, code)
             );
             CREATE UNIQUE INDEX binary_key ON binary_child (tenant, code COLLATE BINARY);
             CREATE TABLE nocase_child (
                tenant INTEGER, code TEXT,
                FOREIGN KEY (tenant, code) REFERENCES parent (tenant, code)
             );
             CREATE UNIQUE INDEX nocase_key ON nocase_child (code COLLATE NOCASE, tenant);
             CREATE TABLE implicit_parent (tenant INTEGER, code TEXT,
                                           PRIMARY KEY (tenant, code COLLATE NOCASE));
             CREATE TABLE implicit_child (
                tenant INTEGER, code TEXT, UNIQUE (tenant, code),
                FOREIGN KEY (tenant, code) REFERENCES implicit_parent
             );
             CREATE TABLE number_parent (tenant INTEGER, code INTEGER, PRIMARY KEY (tenant, code));
             CREATE TABLE text_child (
                tenant INTEGER, code TEXT, UNIQUE (tenant, code),
                FOREIGN KEY (tenant, code) REFERENCES number_parent
             );
             CREATE TABLE any_child (
                tenant INTEGER, code ANY, UNIQUE (tenant, code),
                FOREIGN KEY (tenant, code) REFERENCES number_parent
             ) STRICT;
             INSERT INTO parent VALUES (1, 'a');
             INSERT INTO binary_child VALUES (1, 'a'), (1, 'A');
             INSERT INTO implicit_parent VALUES (1, 'a');
             INSERT INTO implicit_child VALUES (1, 'a'), (1, 'A');
             INSERT INTO number_parent VALUES (1, 1);
             INSERT INTO text_child VALUES (1, '1'), (1, '01');
             INSERT INTO any_child VALUES (1, 1), (1, '01');",
        )
        .schema_graph(&["main".into()])
        .unwrap();
        let layout = schema(&graph, false);
        let mark = |name| {
            let table = crate::db::graph::seed::table_index(&graph, name);
            layout
                .edges
                .iter()
                .find(|edge| graph.keys[edge.key as usize].table == table)
                .unwrap()
                .child_mark
        };
        assert_eq!(mark("binary_child"), ChildMark::Many);
        assert_eq!(mark("nocase_child"), ChildMark::One);
        assert_eq!(mark("implicit_child"), ChildMark::Many);
        assert_eq!(mark("text_child"), ChildMark::Many);
        assert_eq!(mark("any_child"), ChildMark::Many);
    }

    /// An attached database is read on its own and its rows put beside
    /// `main`'s, so like-named tables stay apart and keep their own keys.
    #[test]
    fn a_graph_of_two_schemas_reads_each_through_its_own_pragmas() {
        let graph = memory(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT);
             ATTACH ':memory:' AS other;
             CREATE TABLE other.t (id INTEGER PRIMARY KEY, code TEXT UNIQUE);
             CREATE TABLE other.c (t_id INT REFERENCES T (id));",
        )
        .schema_graph(&["main".into(), "other".into()])
        .expect("the graph should read");
        let tables: Vec<_> = (graph.tables.iter())
            .map(|t| format!("{}.{}", t.schema, t.name))
            .collect();
        assert_eq!(tables, ["main.t", "other.c", "other.t"]);
        assert!(!graph.tables[0].columns[1].unique);
        assert!(graph.tables[2].columns[1].unique);
        assert_eq!(
            graph.keys[0].referenced,
            crate::db::KeyTarget::Table {
                table: 2,
                columns: vec![0]
            }
        );
    }

    #[test]
    fn strict_any_is_specific_to_the_schema_and_column() {
        let connection = memory(
            "CREATE TABLE t (a ANY, b TEXT);
             ATTACH ':memory:' AS other;
             CREATE TABLE other.t (a ANY, b TEXT) STRICT;",
        );
        let [columns, _, _] = connection
            .schema()
            .graph_results(&["main".into(), "other".into()])
            .unwrap();
        assert_eq!(
            column_of(&columns, "strict_any").unwrap(),
            ["0", "0", "1", "0"]
        );
    }

    #[test]
    fn a_graph_folds_only_ascii_and_only_within_the_parent_schema() {
        let graph = memory(
            r#"CREATE TABLE missing (id INTEGER PRIMARY KEY);
               ATTACH ':memory:' AS "team's.db";
               CREATE TABLE "team's.db"."Équipe" (id INTEGER PRIMARY KEY AUTOINCREMENT);
               CREATE TABLE "team's.db".child (
                   local_id INT REFERENCES "ÉQUIPE" (id),
                   other_case INT REFERENCES "équipe" (id),
                   other_schema INT REFERENCES missing (id),
                   hidden INT REFERENCES SQLITE_SEQUENCE (seq)
               );"#,
        )
        .schema_graph(&["main".into(), "team's.db".into()])
        .unwrap();
        assert_eq!(graph.tables.len(), 3);
        assert_eq!(graph.keys.len(), 1);
        assert_eq!(graph.keys[0].columns, [0]);
        let crate::db::KeyTarget::Table { table, .. } = graph.keys[0].referenced else {
            panic!("expected the local parent");
        };
        let parent = &graph.tables[table as usize];
        assert_eq!(parent.schema.as_ref(), "team's.db");
        assert_eq!(parent.name.as_ref(), "Équipe");
    }

    #[test]
    fn a_key_names_an_empty_parent_column_or_implies_the_primary_key() {
        let graph = memory(graph_fixture::TARGET_FIXTURE)
            .schema_graph(&["main".into()])
            .expect("the graph should read");
        graph_fixture::assert_target_fixture(&graph);
    }

    /// Through the dispatcher, which is where a repeat is dropped: read twice,
    /// a schema's keys would pair twice and `tag` would not be unique.
    #[test]
    fn a_schema_named_twice_is_read_once() {
        let connection = crate::db::Connection::Sqlite(memory(
            "CREATE TABLE p (id INTEGER PRIMARY KEY, code TEXT UNIQUE);
             CREATE TABLE c (p_id INT REFERENCES p (id));
             ATTACH ':memory:' AS other;
             CREATE TABLE other.q (id INTEGER PRIMARY KEY, tag TEXT UNIQUE);
             CREATE TABLE other.r (q_id INT REFERENCES q);",
        ));
        let read = |schemas: &[&str]| {
            let schemas: Vec<String> = schemas.iter().map(|schema| schema.to_string()).collect();
            connection
                .schema_graph(&schemas)
                .expect("the graph should read")
        };
        let once = read(&["other", "main"]);
        assert_eq!(read(&["other", "main", "other"]), once);
        let schemas: Vec<&str> = once.schemas.iter().map(AsRef::as_ref).collect();
        assert_eq!(schemas, ["other", "main"]);
        assert_eq!(once.keys.len(), 2);
        assert!(crate::db::graph::seed::column(&once, "q", "tag").unique);
    }

    #[test]
    fn a_without_rowid_primary_key_is_read_once() {
        let graph = memory(
            "CREATE TABLE kept (a INT NOT NULL, b INT NOT NULL, PRIMARY KEY (a, b)) WITHOUT ROWID;
             CREATE TABLE alone (a INT NOT NULL PRIMARY KEY) WITHOUT ROWID;",
        )
        .schema_graph(&["main".into()])
        .expect("the graph should read");
        let kept = crate::db::graph::seed::column(&graph, "kept", "a");
        assert!(kept.primary && !kept.unique);
        assert!(crate::db::graph::seed::column(&graph, "alone", "a").unique);
    }

    #[test]
    fn a_graph_reads_a_descending_integer_key_as_nullable_and_a_key_beside_an_index_named_alike() {
        let graph = memory(graph_fixture::EDGE_FIXTURE)
            .schema_graph(&["main".into()])
            .expect("the graph should read");
        graph_fixture::assert_edge_fixture(&graph);
    }

    #[test]
    fn a_key_on_a_generated_column_survives_a_difference_in_case() {
        let graph = memory(
            "CREATE TABLE owner (
                 id INTEGER PRIMARY KEY, base TEXT,
                 code TEXT GENERATED ALWAYS AS (lower(base)) VIRTUAL UNIQUE
             );
             CREATE TABLE owned (owner_code TEXT REFERENCES owner (CODE));",
        )
        .schema_graph(&["main".into()])
        .expect("the graph should read");
        assert_eq!(graph.keys.len(), 1);
    }

    #[test]
    fn a_cancel_from_another_thread_stops_a_statement_and_leaves_the_connection_usable() {
        let connection = memory(ACCOUNTS);
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            canceller.cancel().expect("cancelling cannot fail");
        });

        let error = connection
            .query(FOREVER, Fetch::default())
            .expect_err("the statement should be interrupted");
        assert!(error.message.contains("interrupt"), "{}", error.message);

        // The interrupt ends the statement, not the connection. A cancel that
        // left the profile dead would be worse than the runaway.
        let rows = connection
            .query("SELECT count(*) FROM accounts", Fetch::default())
            .expect("the connection should still work")
            .rows;
        assert_eq!(rows, vec![vec![Some("2".to_string())]]);
    }

    #[test]
    fn a_statement_timeout_stops_a_runaway_on_its_own() {
        let connection = memory_with_timeout(ACCOUNTS, 1);
        let error = connection
            .query(FOREVER, Fetch::default())
            .expect_err("the statement should time out");
        assert!(error.message.contains("interrupt"), "{}", error.message);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    /// Every whole number from 1, for as long as it is stepped.
    const ENDLESS: &str = "
WITH RECURSIVE counting(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM counting)
SELECT n FROM counting
";

    fn limited(limit: usize, reads_only: bool) -> Fetch<'static> {
        Fetch {
            limit: Some(limit),
            reads_only,
            ..Fetch::default()
        }
    }

    /// Why SQLite's `egress_functions` is empty: `readfile` and `writefile` are
    /// the command-line shell's functions, not the library's, so the bundled
    /// library has no function that reaches a file.
    #[test]
    fn the_bundled_library_reads_and_writes_no_files() {
        let connection = memory("");
        // Not registered at all, which a failing call alone would not show: a
        // registered function can fail on a missing file too.
        let registered = connection
            .query(
                "SELECT count(*) FROM pragma_function_list \
                 WHERE name IN ('readfile', 'writefile')",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(registered.rows[0].get(0), Some("0"));
        // And a call fails as SQLite prepares it, before anything runs.
        for sql in ["SELECT readfile('x')", "SELECT writefile('x', 'y')"] {
            let error = connection.query(sql, Fetch::default()).unwrap_err();
            assert!(
                error.message.contains("no such function"),
                "{sql}: {}",
                error.message
            );
        }
    }

    #[test]
    fn a_row_limit_keeps_the_first_rows_and_counts_the_rest() {
        let connection = memory("");
        let ten = "
WITH RECURSIVE counting(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM counting WHERE n < 10)
SELECT n FROM counting
";

        let capped = connection
            .query(ten, limited(3, false))
            .expect("query should succeed");
        assert_eq!(
            capped.rows,
            vec![
                vec![Some("1".to_string())],
                vec![Some("2".to_string())],
                vec![Some("3".to_string())],
            ]
        );
        assert_eq!(capped.capped_from, Some(10));
        assert_eq!(capped.total_rows(), 10);
        assert_eq!(capped.rows_affected, Some(10));
        assert_eq!(capped.stopped, None);

        let whole = connection
            .query(ten, limited(10, true))
            .expect("query should succeed");
        assert_eq!(whole.rows.len(), 10);
        assert_eq!(whole.capped_from, None);
        assert_eq!(whole.stopped, None);
    }

    #[test]
    fn a_fed_query_hands_its_typed_rows_to_the_feed() {
        let connection = memory(ACCOUNTS);
        let feed = crate::db::Feed::default();
        let result = connection
            .query(
                "SELECT id, name FROM accounts ORDER BY id",
                Fetch {
                    limit: Some(1),
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        let fed = feed.take();

        assert!(result.rows.is_empty());
        assert_eq!(result.capped_from, Some(2));
        assert_eq!(fed.rows, vec![vec![Some("1".into()), Some("Ada".into())]]);
        assert!(fed.filled.is_some());
        assert_eq!(result.cell_types, [["integer", "text"]]);
        let fed_types: Vec<_> = fed
            .columns
            .iter()
            .map(|column| column.data_type.as_deref())
            .collect();
        assert_eq!(fed_types, vec![Some("integer"), Some("text")]);
    }

    #[test]
    fn bounded_exports_do_not_accumulate_storage_classes() {
        let feed = crate::db::Feed::bounded(3);
        let result = memory(ACCOUNTS)
            .query(
                "SELECT * FROM accounts",
                Fetch {
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            )
            .unwrap();
        assert_eq!(feed.take().rows.len(), 2);
        assert!(result.cell_types.is_empty());
    }

    #[test]
    fn a_read_past_the_limit_is_stopped_and_lets_go_of_the_database() {
        let path = std::env::temp_dir().join(format!("dbdelve-stopped-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let writer = rusqlite::Connection::open(&path).expect("the file should open");
        writer.execute_batch(ACCOUNTS).unwrap();
        // The timeout turns a read that was never stopped into a failure
        // rather than a test that never ends.
        let connection = Connection::wrap(rusqlite::Connection::open(&path).unwrap(), 10, false);

        let started = Instant::now();
        let result = connection
            .query(ENDLESS, limited(3, true))
            .expect("a stopped read is not an error");

        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(result.stopped, Some(Stopped::AtLimit));
        assert_eq!(result.capped_from, None);
        assert_eq!(result.rows.len(), 3);
        // A read left open would still hold its shared lock, and this would
        // be refused as busy.
        writer
            .execute("INSERT INTO accounts (id, name) VALUES (3, 'Edsger')", [])
            .expect("the stopped read should have let go of the database");
        drop(connection);
        drop(writer);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_read_inside_the_users_transaction_is_stopped_and_the_transaction_kept() {
        let connection = memory_with_timeout(ACCOUNTS, 10);
        connection.query("BEGIN", Fetch::default()).unwrap();
        connection
            .query(
                "INSERT INTO accounts (id, name) VALUES (3, 'Edsger')",
                Fetch::default(),
            )
            .unwrap();

        let result = connection.query(ENDLESS, limited(3, true)).unwrap();
        assert_eq!(result.stopped, Some(Stopped::AtLimit));

        let count = "SELECT count(*) FROM accounts";
        let inside = connection.query(count, Fetch::default()).unwrap();
        assert_eq!(inside.rows, vec![vec![Some("3".to_string())]]);
        connection.query("ROLLBACK", Fetch::default()).unwrap();
        let after = connection.query(count, Fetch::default()).unwrap();
        assert_eq!(after.rows, vec![vec![Some("2".to_string())]]);
    }

    #[test]
    fn a_write_past_the_limit_runs_to_the_end() {
        let connection = memory("CREATE TABLE counted (n INTEGER)");
        let result = connection
            .query(
                "
INSERT INTO counted
WITH RECURSIVE counting(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM counting WHERE n < 100)
SELECT n FROM counting
RETURNING n
",
                limited(3, false),
            )
            .expect("the insert should succeed");

        assert_eq!(result.stopped, None);
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.capped_from, Some(100));
        let count = connection
            .query("SELECT count(*) FROM counted", Fetch::default())
            .unwrap();
        assert_eq!(count.rows, vec![vec![Some("100".to_string())]]);
    }

    /// The database the `live_` tests talk to, seeded from
    /// `dev/sqlite/001-dbdelve-demo.sql`.
    fn live() -> Connection {
        let path = std::env::var("dbdelve_SQLITE_PATH").expect("dbdelve_SQLITE_PATH is required");
        Connection::open(&path, 0).expect("connection should open")
    }

    fn names(result: &QueryResult) -> Vec<&str> {
        result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect()
    }

    fn types(result: &QueryResult) -> Vec<Option<&str>> {
        result
            .columns
            .iter()
            .map(|column| column.data_type.as_deref())
            .collect()
    }

    fn probed(columns: &[(Option<&str>, Option<&str>)]) -> Vec<ProbedColumn> {
        columns
            .iter()
            .map(|(table, column)| ProbedColumn {
                schema: table.map(|_| "main".to_string()),
                table: table.map(str::to_string),
                column: column.map(str::to_string),
                blob: false,
                infinite: false,
            })
            .collect()
    }

    const ACCOUNTS: &str = "
        CREATE TABLE accounts (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            email TEXT
        );
        INSERT INTO accounts (id, name, email) VALUES (1, 'Ada', 'ada@example.test');
        INSERT INTO accounts (id, name, email) VALUES (2, 'Grace', NULL);
    ";

    #[test]
    fn the_ddl_is_the_table_then_what_was_made_on_it_and_not_its_neighbours() {
        let connection = memory(&format!(
            "{ACCOUNTS}
             CREATE INDEX accounts_email ON accounts (email);
             CREATE TRIGGER accounts_touch AFTER INSERT ON Accounts BEGIN SELECT 1; END;
             CREATE TABLE other (id INTEGER);
             CREATE INDEX other_id ON other (id);"
        ));

        assert_eq!(
            connection
                .ddl("main", "accounts")
                .expect("the DDL should load"),
            "CREATE TABLE accounts (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            email TEXT
        );
CREATE INDEX accounts_email ON accounts (email);
CREATE TRIGGER accounts_touch AFTER INSERT ON Accounts BEGIN SELECT 1; END;"
        );
    }

    #[test]
    fn a_url_names_a_file_however_many_slashes_it_uses() {
        for (url, expected) in [
            ("sqlite:///tmp/dbdelve.db", "/tmp/dbdelve.db"),
            ("sqlite:/tmp/dbdelve.db", "/tmp/dbdelve.db"),
            ("sqlite://./dev/dbdelve_dev.db", "./dev/dbdelve_dev.db"),
            ("sqlite:./dev/dbdelve_dev.db", "./dev/dbdelve_dev.db"),
            ("file:///tmp/dbdelve.db", "/tmp/dbdelve.db"),
            ("sqlite:///tmp/my%20dbdelve.db", "/tmp/my dbdelve.db"),
            ("sqlite:///C:/Users/me/dbdelve.db", "C:/Users/me/dbdelve.db"),
            ("sqlite://C:/Users/me/dbdelve.db", "C:/Users/me/dbdelve.db"),
            ("file:///c:/dbdelve.db", "c:/dbdelve.db"),
        ] {
            assert_eq!(path_from_url(url).unwrap(), expected, "{url}");
        }
    }

    #[test]
    fn a_url_naming_no_file_says_so() {
        for url in ["sqlite://", "sqlite:", "sqlite:///"] {
            // The last one decodes to "/", which is a directory and not a
            // database -- but that is `open`'s answer to give, not the parser's.
            let parsed = path_from_url(url);
            assert!(
                parsed.is_err() || parsed.as_deref() == Ok("/"),
                "{url} parsed as {parsed:?}"
            );
        }
        assert!(path_from_url("sqlite:///tmp/%zz.db").is_err());
    }

    #[test]
    fn opening_a_path_that_is_not_there_names_it_and_creates_nothing() {
        let path = std::env::temp_dir().join("dbdelve-absent-database.db");
        let _ = std::fs::remove_file(&path);

        let Err(error) = Connection::open(path.to_str().unwrap(), 0) else {
            panic!("opening a path that is not there must fail");
        };

        assert!(error.message.contains("dbdelve-absent-database.db"));
        assert!(!path.exists(), "opening must not create the file");
    }

    #[test]
    fn every_storage_class_renders_as_something_sqlite_would_accept_back() {
        let connection = memory("");
        let result = connection
            .query(
                "SELECT NULL AS empty,
                        42 AS whole,
                        1.0 AS rounded,
                        2.5 AS fractional,
                        'text' AS words,
                        x'00FF' AS bytes",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(
            result.rows[0],
            vec![
                None,
                Some("42".into()),
                Some("1.0".into()),
                Some("2.5".into()),
                Some("text".into()),
                Some("x'00FF'".into()),
            ]
        );
        assert_eq!(
            result.cell_types,
            [["null", "integer", "real", "real", "text", "blob"]]
        );
        // NULL is not counted, and the blob is counted as what it renders to.
        assert_eq!(result.bytes, 2 + 3 + 3 + 4 + 7);
    }

    #[test]
    fn a_declared_type_is_a_tag_and_an_expression_has_none() {
        let connection = memory(ACCOUNTS);
        let result = connection
            .query(
                "SELECT id, name, id + 1 AS next FROM accounts",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["id", "name", "next"]);
        // Lowercased: the DDL said INTEGER, and Postgres would have said int4.
        assert_eq!(types(&result), vec![Some("integer"), Some("text"), None]);
    }

    #[test]
    fn a_multi_statement_selection_keeps_one_result_shape() {
        let connection = memory(ACCOUNTS);

        let result = connection
            .query("SELECT 1 AS a, 2 AS b; SELECT 4 AS d", Fetch::default())
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["d"]);
        assert_eq!(result.rows, vec![vec![Some("4".into())]]);

        // A valid empty result still has to carry its headers.
        let empty = connection
            .query("SELECT id FROM accounts WHERE 0", Fetch::default())
            .expect("query should succeed");
        assert_eq!(names(&empty), vec!["id"]);
        assert!(empty.rows.is_empty());
    }

    #[test]
    fn a_query_counts_its_rows_and_a_command_counts_what_it_changed() {
        let connection = memory(ACCOUNTS);

        assert_eq!(
            connection
                .query("SELECT id FROM accounts", Fetch::default())
                .unwrap()
                .rows_affected,
            Some(2)
        );
        assert_eq!(
            connection
                .query(
                    "UPDATE accounts SET name = 'Ada L' WHERE id = 1",
                    Fetch::default()
                )
                .unwrap()
                .rows_affected,
            Some(1)
        );
    }

    #[test]
    fn a_statement_the_engine_refuses_reports_the_engines_own_words() {
        let error = memory(ACCOUNTS)
            .query("SELECT * FROM no_such_relation", Fetch::default())
            .unwrap_err();

        assert!(error.message.contains("no_such_relation"), "{error}");
        assert_eq!(error.position, None);
    }

    #[test]
    fn a_bracketed_batch_that_fails_part_way_rolls_back_and_says_so() {
        // The brackets make the batch all-or-nothing; without the rollback they
        // make a third state instead — the write uncommitted but visible to the
        // next statement on the same connection, which is the refresh that
        // renders the failure as a success.
        let connection = memory(ACCOUNTS);
        let error = connection
            .query(
                "BEGIN;\n                 UPDATE accounts SET name = 'Changed' WHERE id = 1;\n                 UPDATE no_such_relation SET name = 'Changed';\n                 COMMIT;", Fetch::default())
            .unwrap_err();

        assert!(error.message.contains("no_such_relation"), "{error}");
        assert!(error.message.contains("rolled back"), "{error}");
        assert!(
            connection
                .connection
                .lock()
                .expect("the connection should not be poisoned")
                .is_autocommit()
        );

        let after = connection
            .query("SELECT name FROM accounts WHERE id = 1", Fetch::default())
            .expect("the connection should still be usable");
        assert_eq!(after.rows, vec![vec![Some("Ada".to_string())]]);
    }

    #[test]
    fn overwide_previews_keep_only_the_sample_even_with_null_values() {
        let result = memory("")
            .query(
                "SELECT NULL, NULL UNION ALL SELECT NULL, NULL",
                Fetch {
                    preview: Some(super::super::PreviewBudget {
                        bytes: 1024,
                        columns: 1,
                        sample_rows: 1,
                    }),
                    reads_only: true,
                    skip_edit_target: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.stopped, Some(Stopped::AtLimit));
    }

    #[test]
    fn a_single_table_select_is_editable_by_its_primary_key() {
        let connection = memory(ACCOUNTS);
        let sql = "SELECT name, id FROM accounts";
        let preview = connection
            .query(
                sql,
                Fetch {
                    skip_edit_target: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(preview.edit.is_none());
        let result = connection.query(sql, Fetch::default()).unwrap();
        assert_eq!(preview.rows, result.rows);
        let edit = result.edit.expect("accounts has a primary key");

        assert_eq!(edit.schema, "main");
        assert_eq!(edit.table, "accounts");
        assert_eq!(
            edit.columns,
            vec![Some("name".to_string()), Some("id".to_string())]
        );
        assert_eq!(edit.keys, vec![1]);
    }

    #[test]
    fn an_aliased_or_computed_column_reports_what_the_table_calls_it() {
        let result = memory(ACCOUNTS)
            .query(
                "SELECT id AS ident, upper(name) AS shouted, name FROM accounts",
                Fetch::default(),
            )
            .expect("query should succeed");
        let edit = result.edit.expect("accounts has a primary key");

        assert_eq!(
            edit.columns,
            vec![Some("id".to_string()), None, Some("name".to_string())]
        );
        assert_eq!(edit.keys, vec![0]);
    }

    #[test]
    fn a_join_an_aggregate_or_a_missing_key_is_not_editable() {
        let connection = memory(&format!(
            "{ACCOUNTS}
             CREATE TABLE locations (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO locations VALUES (1, 'London');"
        ));

        for sql in [
            "SELECT accounts.id, locations.name
             FROM accounts JOIN locations ON locations.id = accounts.id",
            "SELECT name, count(*) FROM accounts GROUP BY name",
            "SELECT 1 AS one",
            // Nothing in this result set identifies which account a row is.
            "SELECT name, email FROM accounts",
        ] {
            assert!(
                connection
                    .query(sql, Fetch::default())
                    .expect("query should succeed")
                    .edit
                    .is_none(),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_self_join_is_not_editable() {
        // Both sides report the same origin table and column, so `sole_table`
        // sees one table and the key resolves to the first side -- an edit
        // typed on b.name would be written at a's id.
        let result = memory(ACCOUNTS)
            .query(
                "SELECT a.id, a.name, b.name
             FROM accounts a JOIN accounts b ON b.id = a.id",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert!(result.edit.is_none());
    }

    #[test]
    fn a_table_without_a_primary_key_is_matched_by_every_column_or_read_only_with_a_reason() {
        use crate::db::RowMatch;

        let connection = memory(
            "create table sightings (bird text, place text, seen integer, weight real);
             create table pictured (bird text, photo blob);
             create table tagged (bird text, place text,
                 label text generated always as (bird || place) virtual);
             create table measured (bird text, amount numeric);
             create table untyped (bird text, anything);",
        );
        let edit = |sql: &str| connection.query(sql, Fetch::default()).expect("a read");

        let sightings = edit("SELECT * FROM sightings");
        let target = sightings.edit.expect("every column is of a matchable type");
        assert_eq!(target.keys, vec![0, 1, 2, 3]);
        assert_eq!(target.row_match, RowMatch::EveryColumn { fixed: vec![] });
        assert_eq!(sightings.read_only_reason, None);

        let tagged = edit("SELECT * FROM tagged")
            .edit
            .expect("a generated column is matched");
        assert_eq!(tagged.keys, vec![0, 1, 2]);
        assert_eq!(tagged.row_match, RowMatch::EveryColumn { fixed: vec![2] });

        for (sql, column) in [
            ("SELECT * FROM measured", "amount (numeric)"),
            ("SELECT bird FROM measured", "amount (numeric)"),
            ("SELECT * FROM untyped", "anything (no declared type)"),
            ("SELECT * FROM pictured", "photo (BLOB)"),
        ] {
            let read = edit(sql);
            assert!(read.edit.is_none(), "{sql}");
            assert_eq!(
                read.read_only_reason,
                Some(format!(
                    "A table without a primary key is edited by matching every column, \
                     and {column} cannot be matched by its value."
                )),
                "{sql}"
            );
        }

        // A column the result leaves out would be left out of the WHERE.
        let partial = edit("SELECT bird FROM sightings");
        assert!(partial.edit.is_none());
        assert_eq!(
            partial.read_only_reason.as_deref(),
            Some(
                "A table without a primary key is edited by matching every column, \
                 and place is not in the result."
            )
        );
        // A disjoint self-join reads each column once, from two rows: the
        // origins cannot tell the instances apart, so the statement must.
        let disjoint = edit(
            "SELECT x.bird, y.place, x.seen, y.weight FROM sightings x JOIN sightings y \
             ON x.bird = 'a' AND y.bird = 'b'",
        );
        assert!(disjoint.edit.is_none());
        assert_eq!(
            disjoint.read_only_reason.as_deref(),
            Some(crate::sql::Unread::Join.reason())
        );
        let reordered = edit("SELECT weight, bird, seen, place FROM sightings");
        assert!(reordered.edit.is_some(), "a reordered projection is edited");
        // Computed beside real columns, and a self-join, are no table's rows.
        assert!(edit("SELECT *, 1 AS one FROM sightings").edit.is_none());
        assert!(
            edit("SELECT a.bird, a.place, a.seen, a.weight, b.bird FROM sightings a, sightings b")
                .edit
                .is_none()
        );

        let keyed = memory(ACCOUNTS)
            .query("SELECT * FROM accounts", Fetch::default())
            .expect("a read");
        assert_eq!(keyed.edit.expect("keyed").row_match, RowMatch::Key);
        assert_eq!(keyed.read_only_reason, None);
    }

    /// A BLOB stored in a column declared as text renders as `x'…'`, which is
    /// also a text the column can hold: the predicate spelled from it would
    /// name that text row, so a result holding one is not edited by value.
    #[test]
    fn a_blob_in_a_text_column_leaves_a_keyless_result_read_only() {
        let connection = memory(
            "create table marks (c text, label text);
             insert into marks values (x'68', 'old'), ('x''68''', 'old');",
        );
        let blob = connection
            .query(
                "SELECT c, label FROM marks WHERE typeof(c) = 'blob'",
                Fetch::default(),
            )
            .expect("a read");
        assert_eq!(blob.rows[0].get(0), Some("x'68'"));
        assert!(blob.edit.is_none());
        assert_eq!(
            blob.read_only_reason.as_deref(),
            Some(
                "A table without a primary key is edited by matching every column, \
                 and c holds a BLOB, which cannot be matched by its value."
            )
        );
        let text = connection
            .query(
                "SELECT c, label FROM marks WHERE typeof(c) = 'text'",
                Fetch::default(),
            )
            .expect("a read");
        assert!(text.edit.is_some(), "the text row is still edited");
    }

    /// SQLite stores text in whatever encoding it was handed, and the error
    /// says which row holds the value that is not UTF-8, so it can be found.
    #[test]
    fn text_that_is_not_utf8_names_its_row() {
        let connection = memory(
            "create table notes (id integer primary key, note text);
             insert into notes values (1, 'fine'), (2, CAST(x'636166E8' AS TEXT));",
        );
        let error = connection
            .query("SELECT id, note FROM notes ORDER BY id", Fetch::default())
            .expect_err("bytes that are not UTF-8");
        assert_eq!(
            error.message,
            "The value in column note, row 2 of the rows this statement returned, is not \
             valid UTF-8 text and cannot be displayed."
        );
    }

    /// An infinite REAL renders as `inf`, which is also a text a REAL column
    /// can hold: the predicate spelled from it would name the text row, so a
    /// result holding one is not edited by value.
    #[test]
    fn an_infinite_real_leaves_a_keyless_result_read_only() {
        let connection = memory(
            "create table marks (n real, label text);
             insert into marks values (1e999, 'old'), ('inf', 'old'), (1.5, 'old');",
        );
        let infinite = connection
            .query(
                "SELECT n, label FROM marks WHERE typeof(n) = 'real' AND n > 2",
                Fetch::default(),
            )
            .expect("a read");
        assert_eq!(infinite.rows[0].get(0), Some("inf"));
        assert!(infinite.edit.is_none());
        assert_eq!(
            infinite.read_only_reason.as_deref(),
            Some(
                "A table without a primary key is edited by matching every column, \
                 and n holds an infinite REAL, which cannot be matched by its value."
            )
        );
        let finite = connection
            .query("SELECT n, label FROM marks WHERE n = 1.5", Fetch::default())
            .expect("a read");
        assert!(finite.edit.is_some(), "a finite row is still edited");
    }

    /// Why a blob makes a keyless table read-only: the every-column predicate
    /// the writer spells from the row as read finds no row by its blob.
    #[test]
    fn a_blob_is_not_found_by_the_predicate_written_from_its_rendering() {
        let connection = memory(
            "create table pictured (bird text, photo blob);
             insert into pictured values ('wren', x'68');",
        );
        let read = connection
            .query("SELECT bird, photo FROM pictured", Fetch::default())
            .expect("a read");
        let rendered: Vec<&str> = (0..2)
            .map(|index| read.rows[0].get(index).expect("a value"))
            .collect();
        assert_eq!(rendered, ["wren", "x'68'"]);
        let types = [
            ("bird".to_string(), "text".to_string()),
            ("photo".to_string(), "blob".to_string()),
        ];
        let delete = crate::sql::delete_row_matching(
            Engine::Sqlite,
            "main",
            "pictured",
            &[("bird", rendered[0]), ("photo", rendered[1])],
            &[],
            &types,
        )
        .expect("the predicate is written");
        assert!(crate::sql::is_generated_write_on(Engine::Sqlite, &delete));

        let deleted = connection
            .query(&delete, Fetch::default())
            .expect("the delete runs");
        assert_eq!(deleted.rows_affected, Some(0), "{delete}");
    }

    #[test]
    fn a_composite_primary_key_reports_every_column_it_is_made_of() {
        let edit = memory(
            "CREATE TABLE composite (
                left_id INTEGER,
                right_id INTEGER,
                label TEXT,
                PRIMARY KEY (left_id, right_id)
            );",
        )
        .query(
            "SELECT label, right_id, left_id FROM composite",
            Fetch::default(),
        )
        .expect("query should succeed")
        .edit
        .expect("both key columns are in the result set");

        assert_eq!(edit.table, "composite");
        // Result positions, in the key's own column order.
        assert_eq!(edit.keys, vec![2, 1]);
    }

    #[test]
    fn half_a_composite_key_is_not_enough() {
        assert!(
            memory(
                "CREATE TABLE composite (
                    left_id INTEGER,
                    right_id INTEGER,
                    label TEXT,
                    PRIMARY KEY (left_id, right_id)
                );",
            )
            .query("SELECT label, left_id FROM composite", Fetch::default())
            .expect("query should succeed")
            .edit
            .is_none()
        );
    }

    #[test]
    fn sole_table_needs_one_table_and_at_least_one() {
        assert_eq!(
            sole_table(&probed(&[(Some("accounts"), Some("id")), (None, None),])),
            Some(("main".into(), "accounts".into()))
        );
        assert_eq!(
            sole_table(&probed(&[
                (Some("accounts"), Some("id")),
                (Some("locations"), Some("id")),
            ])),
            None
        );
        assert_eq!(sole_table(&probed(&[(None, None)])), None);
        assert_eq!(sole_table(&[]), None);
    }

    #[test]
    fn the_catalog_lists_tables_and_views_and_no_routines() {
        let catalog = memory(&format!(
            "{ACCOUNTS} CREATE VIEW account_overview AS SELECT id, name FROM accounts;"
        ))
        .catalog()
        .expect("catalog should load");

        let main = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "main")
            .expect("main should exist");

        assert!(
            main.relations
                .iter()
                .any(|relation| relation.name == "accounts" && relation.kind == RelationKind::Table)
        );
        assert!(
            main.relations
                .iter()
                .any(|relation| relation.name == "account_overview"
                    && relation.kind == RelationKind::View)
        );
        // SQLite has none, and that is an answer rather than a gap.
        assert!(main.routines.is_empty());
    }

    #[test]
    fn the_catalog_hides_sqlites_own_tables() {
        let catalog = memory("CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT);")
            .catalog()
            .expect("catalog should load");

        assert!(
            !catalog.schemas.iter().any(|schema| schema
                .relations
                .iter()
                .any(|relation| relation.name.starts_with("sqlite_"))),
            "AUTOINCREMENT creates sqlite_sequence, which is not the user's table"
        );
    }

    #[test]
    fn structure_reads_columns_nullability_and_defaults() {
        let structure = memory(
            "CREATE TABLE t (
                id INTEGER PRIMARY KEY,
                label TEXT NOT NULL DEFAULT 'none',
                note TEXT
            );",
        )
        .structure("main", "t")
        .expect("structure should load");

        assert_eq!(
            structure.columns,
            vec![
                // Not nullable, though the pragma reports it as such: this is
                // the rowid alias, and the query knows it.
                ColumnDefinition {
                    choices: Vec::new(),
                    name: "id".into(),
                    data_type: "INTEGER".into(),
                    nullable: false,
                    default: None,
                    comment: None,
                },
                ColumnDefinition {
                    choices: Vec::new(),
                    name: "label".into(),
                    data_type: "TEXT".into(),
                    nullable: false,
                    default: Some("'none'".into()),
                    comment: None,
                },
                ColumnDefinition {
                    choices: Vec::new(),
                    name: "note".into(),
                    data_type: "TEXT".into(),
                    nullable: true,
                    default: None,
                    comment: None,
                },
            ]
        );
    }

    #[test]
    fn a_descending_integer_primary_key_is_not_a_rowid_alias_and_stays_nullable() {
        let structure = memory("CREATE TABLE t (id INTEGER PRIMARY KEY DESC);")
            .structure("main", "t")
            .expect("structure should load");
        assert!(structure.columns[0].nullable);
    }

    #[test]
    fn a_generated_column_is_listed_with_its_expression_and_left_out_of_inserts() {
        let structure = memory(
            "CREATE TABLE test (
                id INTEGER PRIMARY KEY NOT NULL,
                id_doubled INTEGER AS (
                    id * 2
                ) STORED,
                label TEXT GENERATED ALWAYS AS ('#' || id),
                body TEXT
            );",
        )
        .structure("main", "test")
        .expect("structure should load");

        let defaults: Vec<_> = structure
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.default.as_deref()))
            .collect();
        assert_eq!(
            defaults,
            [
                ("id", None),
                ("id_doubled", Some("GENERATED ALWAYS AS (id * 2) STORED")),
                ("label", Some("GENERATED ALWAYS AS ('#' || id) VIRTUAL")),
                ("body", None),
            ]
        );
        assert_eq!(
            crate::sql::insert_template(Engine::Sqlite, "main", "test", &structure.columns)
                .as_deref(),
            Some("INSERT INTO \"main\".\"test\" (\"id\", \"body\") VALUES (?, ?);")
        );
    }

    #[test]
    fn copying_a_table_keeps_comments_before_the_body_and_checks_names_by_target() {
        let db = memory("CREATE TABLE Foo /* note */ -- line\n (id INTEGER);");
        let ddl = db.copy_create("main", "Foo", "birds").unwrap();
        assert!(ddl.contains("/* note */ -- line\n (id INTEGER)"), "{ddl}");
        db.query(&ddl, Fetch::default()).unwrap();
        let catalog = db.catalog().unwrap();
        let sqlite = crate::db::Target::built_in(Engine::Sqlite);
        let postgres = crate::db::Target::built_in(Engine::Postgres);
        assert!(sqlite.copy_name_taken(&catalog, "main", "foo"));
        assert!(!postgres.copy_name_taken(&catalog, "main", "foo"));
        assert!(postgres.copy_name_taken(&catalog, "main", "Foo"));
    }

    #[test]
    fn a_written_index_is_read_past_its_quotes_and_comments() {
        assert_eq!(
            written_index(
                "CREATE INDEX i ON t (/* ) */ lower(a), \"b)\" -- ,\n) WHERE a IS NOT NULL"
            ),
            (vec!["lower(a)", "\"b)\""], Some("a IS NOT NULL"))
        );
        assert_eq!(
            written_index("CREATE INDEX i ON t(a) /* why */ WHERE a > 0"),
            (vec!["a"], Some("a > 0"))
        );
        assert_eq!(
            written_index("CREATE INDEX i ON t(a, 'x,y')"),
            (vec!["a", "'x,y'"], None)
        );
    }

    #[test]
    fn structure_reconstructs_what_sqlite_will_not_state() {
        let structure = memory(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (
                 a INTEGER,
                 b TEXT,
                 parent_id INTEGER REFERENCES parent(id),
                 PRIMARY KEY (a, b)
             );
             CREATE INDEX child_b ON child(b);
             CREATE UNIQUE INDEX child_lower ON child (lower(b), \"a\" DESC)
                 WHERE coalesce(b, 'x, (y') <> '';",
        )
        .structure("main", "child")
        .expect("structure should load");

        // `a` is INTEGER and part of the primary key, but the key has two
        // columns, so it is not the rowid and SQLite really will store a null
        // in it.
        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "a" && column.nullable)
        );

        // The index the user wrote keeps its own DDL.
        assert!(
            structure.indexes.iter().any(
                |index| index.name == "child_b" && index.definition.starts_with("CREATE INDEX")
            )
        );
        // The one SQLite made for the primary key has no DDL anywhere, so it is
        // rebuilt from the columns it covers.
        assert!(
            structure
                .indexes
                .iter()
                .any(|index| index.name.starts_with("sqlite_autoindex")
                    && index.kind == IndexKind::Primary
                    && index.columns == ["a", "b"]
                    && index.definition == "UNIQUE (\"a\", \"b\")"),
            "{:?}",
            structure.indexes
        );
        // An expression and a partial index's condition are read out of the
        // `CREATE INDEX`, which is the only place SQLite keeps either.
        let lower = structure
            .indexes
            .iter()
            .find(|index| index.name == "child_lower")
            .expect("child_lower is listed");
        assert_eq!(lower.kind, IndexKind::Unique);
        assert_eq!(lower.columns, ["lower(b)", "a DESC"]);
        assert_eq!(
            lower.predicate.as_deref(),
            Some("coalesce(b, 'x, (y') <> ''")
        );

        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition == "PRIMARY KEY (\"a\", \"b\")")
        );
        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition
                    == "FOREIGN KEY (\"parent_id\") REFERENCES \"parent\" (\"id\")"),
            "{:?}",
            structure.constraints
        );
    }

    #[test]
    fn a_relation_lists_every_key_that_points_at_it_whole() {
        let connection = memory(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, UNIQUE (a, b));
             CREATE TABLE named (parent_id INTEGER REFERENCES parent (id));
             CREATE TABLE implicit (parent_id INTEGER REFERENCES parent);
             CREATE TABLE pair (x INTEGER, y TEXT, FOREIGN KEY (x, y) REFERENCES parent (a, b));
             CREATE TABLE unrelated (id INTEGER PRIMARY KEY);",
        );

        let key = |table: &str, columns: &[&str], referenced: &[&str]| IncomingKey {
            schema: "main".into(),
            table: table.into(),
            columns: columns.iter().map(|column| column.to_string()).collect(),
            referenced_columns: referenced.iter().map(|column| column.to_string()).collect(),
        };
        assert_eq!(
            connection.references("main", "parent").expect("references"),
            vec![
                key("implicit", &["parent_id"], &["id"]),
                key("named", &["parent_id"], &["id"]),
                key("pair", &["x", "y"], &["a", "b"]),
            ]
        );
        assert!(
            connection
                .references("main", "unrelated")
                .expect("references")
                .is_empty()
        );
    }

    #[test]
    fn a_key_that_does_not_name_its_target_borrows_the_parents_primary_key() {
        let connection = memory(
            "CREATE TABLE parent (a INTEGER, b TEXT, PRIMARY KEY (a, b));
             CREATE TABLE child (
                 x INTEGER,
                 y TEXT,
                 FOREIGN KEY (x, y) REFERENCES parent
             );",
        );

        assert_eq!(
            connection
                .structure("main", "child")
                .expect("structure should load")
                .foreign_keys,
            vec![
                ForeignKey {
                    column: "x".into(),
                    referenced_schema: "main".into(),
                    referenced_table: "parent".into(),
                    referenced_column: "a".into(),
                },
                ForeignKey {
                    column: "y".into(),
                    referenced_schema: "main".into(),
                    referenced_table: "parent".into(),
                    referenced_column: "b".into(),
                },
            ]
        );
        assert_eq!(
            connection.references("main", "parent").expect("references"),
            vec![IncomingKey {
                schema: "main".into(),
                table: "child".into(),
                columns: vec!["x".into(), "y".into()],
                referenced_columns: vec!["a".into(), "b".into()],
            }]
        );
    }

    #[test]
    fn a_key_whose_parent_states_no_key_is_skipped_rather_than_guessed() {
        let connection = memory(
            "CREATE TABLE parent (id INTEGER);
             CREATE TABLE child (parent_id INTEGER REFERENCES parent);",
        );

        assert!(
            connection
                .structure("main", "child")
                .expect("structure should load")
                .foreign_keys
                .is_empty()
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_the_development_database_is_fully_seeded() {
        // The seed is applied by a tool outside this test suite, and a seed that
        // half-applied still leaves something to connect to -- the MySQL
        // container reports itself healthy either way. So the volume table is
        // checked by count rather than assumed.
        let result = live()
            .query(
                "SELECT count(*) AS rows_seeded FROM measurements",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(result.rows[0].get(0), Some("5000"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_reads_run_at_once_take_the_time_of_one() {
        super::super::at_once::reads_overlap(
            &super::super::Connection::Sqlite(live()),
            Engine::Sqlite,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000000)
             SELECT count(*) FROM n",
            "INSERT INTO accounts DEFAULT VALUES",
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_a_cancel_stops_every_read_run_at_once() {
        super::super::at_once::a_cancel_stops_them_all(
            &super::super::Connection::Sqlite(live()),
            Engine::Sqlite,
            FOREVER,
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_query_round_trip() {
        let result = live()
            .query(
                "SELECT id, name FROM accounts ORDER BY id",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["id", "name"]);
        assert!(!result.rows.is_empty());
        assert_eq!(types(&result), vec![Some("integer"), Some("text")]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_catalog_round_trip() {
        let catalog = live().catalog().expect("catalog should load");
        let main = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "main")
            .expect("main schema should exist");

        assert!(
            main.relations
                .iter()
                .any(|relation| relation.name == "accounts" && relation.kind == RelationKind::Table)
        );
        assert!(
            main.relations
                .iter()
                .any(|relation| relation.name == "account_overview"
                    && relation.kind == RelationKind::View)
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_structure_round_trip() {
        let structure = live()
            .structure("main", "accounts")
            .expect("structure should load");

        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "id" && !column.nullable)
        );
        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "email")
        );
        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition.starts_with("PRIMARY KEY"))
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_a_single_table_select_is_editable_by_its_primary_key() {
        let edit = live()
            .query("SELECT name, id FROM accounts", Fetch::default())
            .expect("query should succeed")
            .edit
            .expect("accounts has a primary key");

        assert_eq!(edit.schema, "main");
        assert_eq!(edit.table, "accounts");
        assert_eq!(edit.keys, vec![1]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_the_foreign_key_fixtures_are_seeded() {
        // The foreign-key tests have nothing to read unless the reseed that
        // added `orders` and `order_items` has actually been applied. There is
        // no cross-schema count to check here: a SQLite foreign key cannot
        // reference an attached database.
        let result = live()
            .query(
                "SELECT count(*) AS rows_seeded FROM order_items",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(result.rows[0].get(0), Some("3"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_a_single_column_foreign_key_names_its_parent() {
        let structure = live()
            .structure("main", "orders")
            .expect("structure should load");

        assert_eq!(
            structure.foreign_keys,
            vec![ForeignKey {
                column: "account_id".into(),
                referenced_schema: "main".into(),
                referenced_table: "accounts".into(),
                referenced_column: "id".into(),
            }]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_a_composite_foreign_key_is_one_entry_per_column_in_key_order() {
        let structure = live()
            .structure("main", "order_items")
            .expect("structure should load");

        assert_eq!(
            structure.foreign_keys,
            vec![
                ForeignKey {
                    column: "order_account_id".into(),
                    referenced_schema: "main".into(),
                    referenced_table: "orders".into(),
                    referenced_column: "account_id".into(),
                },
                ForeignKey {
                    column: "order_number".into(),
                    referenced_schema: "main".into(),
                    referenced_table: "orders".into(),
                    referenced_column: "number".into(),
                },
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_a_schema_graph_reads_the_seeds_keys_back() {
        use crate::db::graph::seed;

        let graph = live()
            .schema_graph(&["main".into()])
            .expect("the graph should read");

        assert!(
            graph
                .tables
                .iter()
                .all(|table| table.name.as_ref() != "account_overview"),
            "a view is not drawn"
        );
        seed::assert_keys_read_back(&graph);
        assert_eq!(
            graph.types[seed::column(&graph, "orders", "total").type_label as usize].as_ref(),
            "NUMERIC"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_a_cancel_on_its_own_connection_stops_a_catalog_statement() {
        // `schema_graph` is three `internal_query` calls, which is what is
        // stopped here: no catalog read of a local file runs long enough to
        // interrupt.
        let side = live().alongside().expect("a side connection should open");
        let canceller = side.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            canceller.cancel().expect("cancelling cannot fail");
        });

        let error = side
            .internal_query(FOREVER)
            .expect_err("the statement should be interrupted");
        assert!(error.message.contains("interrupt"), "{}", error.message);
        assert!(side.schema_graph(&["main".into()]).is_ok());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_SQLITE_PATH"]
    fn live_the_rendered_foreign_key_survives_beside_the_structured_one() {
        let structure = live()
            .structure("main", "order_items")
            .expect("structure should load");

        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition
                    == "FOREIGN KEY (\"order_account_id\", \"order_number\") \
                    REFERENCES \"orders\" (\"account_id\", \"number\")"),
            "{:?}",
            structure.constraints
        );
    }

    fn conformance_subject() -> crate::db::conformance::Subject {
        use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
        let path = std::env::var("dbdelve_SQLITE_PATH").expect("dbdelve_SQLITE_PATH is required");
        Subject {
            connection: crate::db::Connection::open(crate::db::ConnectionConfig::Sqlite {
                path,
                statement_timeout: 0,
            })
            .expect("connection should open"),
            target: crate::db::Target::built_in(Engine::Sqlite),
            schema: "main",
            relation: "conformance",
            key: "id",
            columns: &COLUMNS,
            read: sql_read(Engine::Sqlite, "main"),
            endless_rows: None,
            endless: "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
                      SELECT i FROM n",
            runaway: FOREVER,
            read_only_refusal: "",
            fixture: Some(Fixture {
                types: &[
                    "integer", "text", "integer", "numeric", "real", "boolean", "date", "datetime",
                    "blob",
                ],
                renders: &[
                    ("fraction", 0, "12.5"),
                    ("bytes", 0, "x'00FF'"),
                    ("bytes", 1, "x'DEADBEEF'"),
                ],
                find: Box::new(|key| sql_find(Engine::Sqlite, "main", key)),
            }),
            _guard: None,
        }
    }

    #[test]
    fn a_files_journal_mode_is_read_from_its_header() {
        let dir = std::env::temp_dir().join(format!("dbdelve-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wal = dir.join("wal.db");
        let rollback = dir.join("rollback.db");
        let empty = dir.join("empty.db");
        let text = dir.join("text.db");
        for path in [&wal, &rollback, &empty, &text] {
            let _ = std::fs::remove_file(path);
        }
        rusqlite::Connection::open(&wal)
            .unwrap()
            .execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t (id INTEGER);")
            .unwrap();
        rusqlite::Connection::open(&rollback)
            .unwrap()
            .execute_batch("CREATE TABLE t (id INTEGER);")
            .unwrap();
        std::fs::write(&empty, b"").unwrap();
        std::fs::write(
            &text,
            "this is a text file that is longer than a header's magic and version bytes",
        )
        .unwrap();
        let read = |path: &std::path::Path| journal_is_wal(&path.to_string_lossy());
        assert_eq!(read(&wal), Some(true));
        assert_eq!(read(&rollback), Some(false));
        assert_eq!(read(&empty), None);
        assert_eq!(read(&text), None);
        assert_eq!(read(&dir.join("missing.db")), None);
        // A header with a version pair this reader does not know says nothing.
        for pair in [[1u8, 2], [2, 1], [3, 3], [0, 0]] {
            let mut header = std::fs::read(&wal).unwrap();
            header[18..20].copy_from_slice(&pair);
            std::fs::write(&text, &header).unwrap();
            assert_eq!(read(&text), None, "{pair:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_agent_open_reads_committed_rows_and_refuses_a_write() {
        let dir = std::env::temp_dir().join(format!("dbdelve-agent-sqlite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.db");
        let _ = std::fs::remove_file(&path);
        // WAL, the mode a file the user keeps open is likely to be in.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1);",
            )
            .unwrap();
        let path = path.to_string_lossy().into_owned();
        let user = crate::db::Connection::Sqlite(Connection::open(&path, 0).unwrap());
        let config = crate::db::ConnectionConfig::Sqlite {
            path,
            statement_timeout: 0,
        };
        let refusal = crate::db::assert_agent_open_reads_and_refuses_a_write(config.clone(), &user);
        assert!(refusal.contains("readonly"), "{refusal}");

        // An agent connection left open sees a row the user commits after it
        // opened.
        let run = |connection: &crate::db::Connection, sql: &str| {
            connection
                .query(sql, &crate::db::CancelToken::default(), Fetch::default())
                .expect("the statement runs")
        };
        let count = |connection: &crate::db::Connection| {
            run(connection, "SELECT count(*) FROM t").rows[0]
                .get(0)
                .expect("a cell")
                .to_string()
        };
        let agent = crate::db::Connection::open_for_agent(config).expect("the agent opens");
        assert_eq!(count(&agent), "1");
        run(&user, "INSERT INTO t VALUES (2)");
        assert_eq!(count(&agent), "2");
        drop(agent);
        drop(user);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    crate::db::conformance::suite!(
        live_conformance,
        "requires the SQLite development database configured through dbdelve_SQLITE_PATH",
        conformance_subject:
        connects,
        query_round_trip,
        catalog_round_trip,
        structure_round_trip,
        types_render_as_expected,
        cancel_stops_a_long_query,
        row_limit_stops_an_eligible_read,
        row_limit_drains_an_ineligible_read,
        capped_read_keeps_the_users_transaction,
        read_only_session_refuses_a_write,
        generated_writes_round_trip,
        generated_draft_round_trip,
        verified_draft_round_trip,
        verified_keyless_round_trip,
    );

    #[test]
    fn binary_edits_round_trip() {
        crate::db::conformance::binary_edits_round_trip(
            &crate::db::Connection::Sqlite(memory("")),
            crate::db::Target::built_in(Engine::Sqlite),
            "main",
            "blob",
        );
    }
}
