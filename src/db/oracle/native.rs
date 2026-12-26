use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oracledb::{ErrorKind, InterruptHandle, Interrupted, Metadata, Row as OracleRow};

use super::{DEFAULT_PORT, SESSION_CANCELLED, is_cancel, literal, validate};
use crate::db::tunnel::{Tunnel, tunnelled};
use crate::db::{
    CANCELLED_UNSENT, CancelToken, Catalog, Column, DbError, Fetch, QueryResult, Row, RowBuilder,
    ServerConfig, Stopped, Structure, assemble_catalog, assemble_databases, assemble_structure,
    plain_error,
};
use crate::tls::SslMode;

/// Without this a host that resolves but drops packets pins the UI in
/// "Connecting…" for minutes with no cancel, as it does on every other engine.
const CONNECT_TIMEOUT_SECONDS: u64 = 10;

const DATABASES_SQL: &str = "
SELECT SYS_CONTEXT('USERENV', 'SERVICE_NAME') AS \"name\", 1 AS \"is_current\"
FROM DUAL";

// A materialized view's container table is listed as a table of its own, and a
// dropped table sits in the recycle bin under a `BIN$` name until it is purged.
const RELATIONS_SQL: &str = "
SELECT o.owner AS \"schema_name\",
       o.object_name AS \"relation_name\",
       CASE o.object_type
           WHEN 'TABLE' THEN 'table'
           WHEN 'VIEW' THEN 'view'
           WHEN 'MATERIALIZED VIEW' THEN 'materialized_view'
       END AS \"relation_kind\"
FROM all_objects o
JOIN all_users u ON u.username = o.owner
WHERE o.object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW')
  AND u.oracle_maintained = 'N'
  AND o.object_name NOT LIKE 'BIN$%'
  AND o.secondary = 'N'
  AND NOT (o.object_type = 'TABLE' AND EXISTS (
      SELECT 1 FROM all_mviews m
      WHERE m.owner = o.owner AND m.mview_name = o.object_name))
ORDER BY o.owner, o.object_name";

// The body is not read here: it is `ALL_SOURCE` rows, one a line, and the
// catalog is loaded every time a connection opens.
const ROUTINES_SQL: &str = "
SELECT o.owner AS \"schema_name\",
       o.object_name AS \"routine_name\",
       LOWER(o.object_type) AS \"routine_kind\",
       '' AS \"identity_arguments\",
       '' AS \"result_type\",
       'PL/SQL' AS \"language\",
       '' AS \"definition\"
FROM all_objects o
JOIN all_users u ON u.username = o.owner
WHERE o.object_type IN ('FUNCTION', 'PROCEDURE')
  AND u.oracle_maintained = 'N'
ORDER BY o.owner, o.object_name";

const COLUMN_TYPE_SQL: &str = "CASE
           WHEN data_type IN ('VARCHAR2', 'NVARCHAR2', 'CHAR', 'NCHAR')
               THEN data_type || '(' || char_length || ')'
           WHEN data_type = 'RAW' THEN 'RAW(' || data_length || ')'
           WHEN data_type = 'NUMBER' AND data_precision IS NOT NULL
               THEN 'NUMBER(' || data_precision
                    || CASE WHEN NVL(data_scale, 0) <> 0 THEN ',' || data_scale END || ')'
           ELSE data_type
       END";

// `DATA_DEFAULT` is a LONG, which CASE refuses. DEFAULT_LENGTH still
// tells Import Rows whether a required column can be left to its default.
const STRUCTURE_COLUMNS_SQL: &str = "
SELECT column_name AS \"column_name\",
       {type} AS \"data_type\",
       CASE nullable WHEN 'Y' THEN 'yes' ELSE 'no' END AS \"nullable\",
       CASE
           WHEN identity_column = 'YES' THEN 'GENERATED AS IDENTITY'
           WHEN virtual_column = 'YES' THEN 'GENERATED ALWAYS AS VIRTUAL'
           WHEN default_length > 0 THEN 'DEFAULT (expression not shown)'
           ELSE ''
       END AS \"column_default\"
FROM all_tab_cols
WHERE owner = {schema}
  AND table_name = {relation}
  AND hidden_column = 'NO'
ORDER BY column_id";

const STRUCTURE_INDEXES_SQL: &str = "
SELECT i.index_name AS \"object_name\",
       CASE
           WHEN EXISTS (SELECT 1 FROM all_constraints c
                        WHERE c.owner = i.table_owner AND c.table_name = i.table_name
                          AND c.constraint_type = 'P' AND c.index_name = i.index_name)
               THEN 'primary'
           WHEN i.uniqueness = 'UNIQUE' THEN 'unique'
           ELSE 'plain'
       END AS \"index_kind\",
       (SELECT LISTAGG('\"' || ic.column_name || '\"', CHR(31))
               WITHIN GROUP (ORDER BY ic.column_position)
        FROM all_ind_columns ic
        WHERE ic.index_owner = i.owner AND ic.index_name = i.index_name) AS \"index_columns\",
       'CREATE ' || CASE WHEN i.uniqueness = 'UNIQUE' THEN 'UNIQUE ' END
           || 'INDEX \"' || i.owner || '\".\"' || i.index_name || '\" ON \"'
           || i.table_owner || '\".\"' || i.table_name || '\" ('
           || (SELECT LISTAGG('\"' || ic.column_name || '\"', ', ')
                      WITHIN GROUP (ORDER BY ic.column_position)
               FROM all_ind_columns ic
               WHERE ic.index_owner = i.owner AND ic.index_name = i.index_name)
           || ')' AS \"definition\"
FROM all_indexes i
WHERE i.table_owner = {schema}
  AND i.table_name = {relation}
ORDER BY i.index_name";

// Check constraints are left out: a `NOT NULL` is one, and `SEARCH_CONDITION`
// is a `LONG`, so they would be noise that cannot be read here anyway.
const STRUCTURE_CONSTRAINTS_SQL: &str = "
SELECT c.constraint_name AS \"object_name\",
       CASE c.constraint_type WHEN 'P' THEN 'PRIMARY KEY' WHEN 'U' THEN 'UNIQUE' ELSE 'FOREIGN KEY' END
           || ' (' || (SELECT LISTAGG('\"' || cc.column_name || '\"', ', ')
                              WITHIN GROUP (ORDER BY cc.position)
                       FROM all_cons_columns cc
                       WHERE cc.owner = c.owner AND cc.constraint_name = c.constraint_name) || ')'
           || CASE WHEN c.constraint_type = 'R' THEN
                  (SELECT ' REFERENCES \"' || r.owner || '\".\"' || r.table_name || '\"'
                   FROM all_constraints r
                   WHERE r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name)
              END AS \"definition\"
FROM all_constraints c
WHERE c.owner = {schema}
  AND c.table_name = {relation}
  AND c.constraint_type IN ('P', 'U', 'R')
ORDER BY c.constraint_type, c.constraint_name";

// Keep the diagram's tables in step with RELATIONS_SQL. ALL_TAB_COLS
// alone would draw both views and materialized views.
const GRAPH_COLUMNS_SQL: &str = r#"
SELECT o.owner AS "table_schema", o.object_name AS "table_name",
       t.column_name AS "column_name", {type} AS "data_type",
       CASE t.nullable WHEN 'Y' THEN 'yes' ELSE 'no' END AS "nullable"
FROM all_objects o
JOIN all_users u ON u.username = o.owner
JOIN all_tab_cols t ON t.owner = o.owner AND t.table_name = o.object_name
WHERE o.owner IN ({schemas}) AND o.object_type = 'TABLE'
  AND u.oracle_maintained = 'N'
  AND o.object_name NOT LIKE 'BIN$%'
  AND o.secondary = 'N'
  AND t.hidden_column = 'NO'
  AND NOT EXISTS (SELECT 1 FROM all_mviews m
                  WHERE m.owner = o.owner AND m.mview_name = o.object_name)
ORDER BY o.owner, o.object_name, t.column_id"#;

// A constraint and a standalone index can share a name. They must never
// become one composite key, nor should a backing index count a second time.
const GRAPH_UNIQUE_SQL: &str = r#"
SELECT c.owner AS "table_schema", c.table_name AS "table_name",
       'C:' || c.constraint_name AS "constraint_name", k.column_name AS "column_name",
       CASE c.constraint_type WHEN 'P' THEN 'primary' ELSE 'unique' END AS "key_kind"
FROM all_constraints c
JOIN all_cons_columns k ON k.owner = c.owner AND k.constraint_name = c.constraint_name
WHERE c.owner IN ({schemas}) AND c.constraint_type IN ('P', 'U')
UNION ALL
SELECT i.table_owner, i.table_name, 'I:' || i.owner || ':' || i.index_name,
       k.column_name, 'unique'
FROM all_indexes i
JOIN all_ind_columns k ON k.index_owner = i.owner AND k.index_name = i.index_name
WHERE i.table_owner IN ({schemas}) AND i.uniqueness = 'UNIQUE'
  AND i.index_type IN ('NORMAL', 'NORMAL/REV')
  AND NOT EXISTS (SELECT 1 FROM all_constraints c
                  WHERE c.index_owner = i.owner AND c.index_name = i.index_name
                    AND c.constraint_type IN ('P', 'U'))"#;

// Only restrict the child owner. A parent outside the diagram is a stub.
const GRAPH_FOREIGN_SQL: &str = r#"
SELECT c.owner AS "table_schema", c.table_name AS "table_name",
       c.constraint_name AS "constraint_name", k.column_name AS "column_name",
       r.owner AS "referenced_schema", r.table_name AS "referenced_table",
       r.column_name AS "referenced_column"
FROM all_constraints c
JOIN all_cons_columns k ON k.owner = c.owner AND k.constraint_name = c.constraint_name
JOIN all_cons_columns r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name
                       AND r.position = k.position
WHERE c.owner IN ({schemas}) AND c.constraint_type = 'R'
ORDER BY c.owner, c.table_name, c.constraint_name, k.position"#;

/// A live connection. Cloneable so a background task can take one without
/// borrowing the view.
///
/// ponytail: one mutex per connection, so queries on a profile serialise, as
/// they do on every other engine here. Revisit only if concurrent statements
/// per connection become a feature.
#[derive(Clone)]
pub struct Connection {
    connection: Arc<Mutex<oracledb::Connection>>,
    /// Taken in `open`, between calls, because the connection is locked for as
    /// long as one runs and a Cancel has to reach it then.
    interrupt: Arc<InterruptHandle>,
    // Shutdown can wake the reader before interrupt() returns. The call
    // and the cancelling thread must agree on which failure it caused.
    call: Arc<Mutex<Call>>,
    /// Set once a Cancel had to shut the socket down.
    lost: Arc<AtomicBool>,
    server: ServerConfig,
    /// Held so ssh runs as long as any clone does.
    tunnel: Option<Arc<Tunnel>>,
}

#[derive(Default)]
enum Call {
    #[default]
    Idle,
    Running(CancelToken),
    Cancelling(Arc<()>),
    ShutDown,
}

impl Call {
    /// Checked while holding the call lock. A Cancel either marks this run
    /// before it starts or finds its own token installed when it takes the lock.
    fn start(&mut self, cancel: &CancelToken) -> Result<(), DbError> {
        if cancel.is_asked() {
            return Err(plain_error(CANCELLED_UNSENT.into()));
        }
        *self = Self::Running(cancel.clone());
        Ok(())
    }

    fn running(&self, cancel: &CancelToken) -> bool {
        matches!(self, Self::Running(active) if active.is(cancel))
    }

    /// A reply can beat a break or a socket shutdown. Keep the reply, but
    /// never invite a COMMIT on a session that cannot receive it.
    fn finish(&self, result: &mut Result<QueryResult, DbError>) -> bool {
        let retire = matches!(self, Self::Cancelling(_))
            && !matches!(result, Err(error) if is_cancel(&error.message));
        if (retire || matches!(self, Self::ShutDown))
            && let Ok(ran) = result
        {
            ran.transaction_open = Some(false);
            ran.notice = Some(
                "The statement finished, but Cancel closed the Oracle session. \
                 Uncommitted work may be rolled back."
                    .into(),
            );
        }
        retire
    }
}

/// A rollback runs last on a private import session. The user can no
/// longer cancel it. Bound the entire call, even on a connection with no
/// statement timeout, and disarm the watchdog before returning.
fn bounded_rollback(
    timeout: Duration,
    close: impl FnOnce() + Send,
    run: impl FnOnce() -> Result<QueryResult, DbError>,
) -> Result<QueryResult, DbError> {
    use std::sync::mpsc::{self, RecvTimeoutError};

    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel();
        scope.spawn(move || {
            if wait.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                // Signal expiry before shutdown wakes the blocked reader.
                drop(wait);
                close();
            }
        });
        let result = run();
        done.send(()).map_err(|_| {
            plain_error("Oracle import rollback timed out. The session was closed.".into())
        })?;
        result
    })
}

impl Connection {
    pub fn open(server: &ServerConfig) -> Result<Self, DbError> {
        validate(server)?;
        tunnelled(server, DEFAULT_PORT, |tunnel| {
            Self::connect_through(server, tunnel)
        })
    }

    #[cfg(driver_worker)]
    pub(in crate::db) fn open_forwarded(
        server: &ServerConfig,
        address: Option<std::net::SocketAddr>,
    ) -> Result<Self, DbError> {
        if server.ssm.is_none() && address.is_none() {
            return Self::open(server);
        }
        validate(server)?;
        let tunnel = crate::db::tunnel::forwarded(server, address)?;
        Self::connect_through(server, Some(tunnel))
    }

    fn connect_through(
        server: &ServerConfig,
        tunnel: Option<Arc<Tunnel>>,
    ) -> Result<Self, DbError> {
        let dial = tunnel.as_deref().map(Tunnel::dial).transpose()?;
        let (connection, interrupt) = connect(server, dial.map(|dial| dial.to_string()))?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            interrupt: Arc::new(interrupt),
            call: Arc::default(),
            lost: Arc::default(),
            server: server.clone(),
            tunnel,
        })
    }

    /// A second session, for a statement to run on beside this one's.
    pub fn alongside(&self) -> Result<Self, DbError> {
        let dial = self.tunnel.as_deref().map(Tunnel::dial).transpose()?;
        let (connection, interrupt) = connect(&self.server, dial.map(|dial| dial.to_string()))?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            interrupt: Arc::new(interrupt),
            call: Arc::default(),
            lost: Arc::default(),
            ..self.clone()
        })
    }

    /// Whether the session behind a failed statement is gone: a Cancel shut its
    /// socket, or the driver says the line is dead.
    pub fn retired(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    pub fn is_lost(&self) -> bool {
        self.retired()
            || self
                .connection
                .lock()
                .map_or(true, |connection| connection.ping().is_err())
    }

    /// Stops the call in flight, from a thread of its own: the one running it
    /// holds the connection. Whether the session survives depends on the
    /// transport, and an engine tells the user so through [`Self::is_lost`].
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        cancel.ask();
        let mut call = self.call.lock().unwrap_or_else(|error| error.into_inner());
        if !call.running(cancel) {
            return Ok(());
        }
        match self.interrupt.interrupt() {
            Ok(Interrupted::Call) => {
                // A server inside PL/SQL may ignore in-band breaks until the
                // next statement. Bound the wait and never close a later call.
                let ticket = Arc::new(());
                *call = Call::Cancelling(ticket.clone());
                let connection = self.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    let mut call = connection.call.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(&*call, Call::Cancelling(active) if Arc::ptr_eq(active, &ticket)) {
                        connection.retire(&mut call);
                    }
                });
                Ok(())
            }
            Ok(Interrupted::Session) => {
                *call = Call::ShutDown;
                self.lost.store(true, Ordering::Relaxed);
                Ok(())
            }
            Err(error) => Err(DbError {
                message: format!("Could not ask the server to cancel: {error}"),
                position: None,
            }),
        }
    }

    #[cfg(test)]
    pub(super) fn retire_for_test(&self) {
        self.retire(&mut self.call.lock().unwrap());
    }

    fn retire(&self, call: &mut Call) {
        *call = Call::ShutDown;
        self.lost.store(true, Ordering::Relaxed);
        let _ = self.interrupt.shutdown();
    }

    pub(in crate::db) fn rollback_import(
        &self,
        sql: &str,
        cancel: &CancelToken,
    ) -> Result<QueryResult, DbError> {
        bounded_rollback(
            Duration::from_secs(5),
            || {
                self.lost.store(true, Ordering::Relaxed);
                let _ = self.interrupt.shutdown();
            },
            || self.query_with(sql, cancel, Fetch::default()),
        )
    }

    /// Run one statement verbatim, keeping what `fetch` asks for of its rows;
    /// see [`crate::db::Connection::query`].
    ///
    /// The SQL is never rewritten. The splitter that cuts a buffer into
    /// statements leaves each without its `;`, which a SQL statement must not
    /// have here and a PL/SQL block must, so a block gets back the one it was
    /// cut from.
    pub fn query_with(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let connection = self.connection.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        // A shared lane unregisters under the sending lock. Even on an
        // early return, release the call lock before dropping that guard.
        let held = fetch.hold()?;
        let mut call = self.call.lock().unwrap_or_else(|error| error.into_inner());
        call.start(cancel)?;
        drop(call);
        let mut result = self.run(&connection, sql, fetch);
        let mut call = self.call.lock().unwrap_or_else(|error| error.into_inner());
        // Do not let a pending ORA-01013 reach another query.
        if call.finish(&mut result) {
            self.retire(&mut call);
        }
        *call = Call::Idle;
        drop(call);
        drop(held);
        result
    }

    fn run(
        &self,
        connection: &oracledb::Connection,
        sql: &str,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let started = Instant::now();
        let mut statement = connection
            .statement(sql)
            .and_then(oracledb::StatementBuilder::build)
            .map_err(|error| self.failed(&error))?;
        // `is_plsql` is read off the text, before anything is sent.
        let block;
        if statement.is_plsql() && block_needs_terminator(sql) {
            block = format!("{sql};");
            statement = connection
                .statement(&block)
                .and_then(oracledb::StatementBuilder::build)
                .map_err(|error| self.failed(&error))?;
        }

        let mut result = QueryResult::default();
        if !statement.is_query() {
            let dml = statement.is_dml() || statement.is_dml_returning();
            let ran = statement
                .execute(&[])
                .map_err(|error| self.failed(&error))?;
            result.rows_affected = Some(ran.rows_affected());
            if dml {
                result.notice =
                    Some("Not committed: run COMMIT to keep it, or ROLLBACK to undo it.".into());
            }
            result.elapsed = started.elapsed();
            return Ok(result);
        }

        let cursor = statement.query(&[]).map_err(|error| self.failed(&error))?;
        let described: Vec<Metadata> = cursor.columns().to_vec();
        let columns: Vec<Column> = described
            .iter()
            .map(|column| Column {
                name: column.name().to_string(),
                data_type: Some(type_name(column)),
            })
            .collect();
        if let Some(feed) = fetch.feed {
            feed.begin(columns.clone());
        }

        let mut builder = RowBuilder::default();
        let mut rows = Vec::new();
        let mut bytes = 0;
        // This set's rows, kept or not, and kept: a fed row is not in `rows`.
        let (mut returned, mut kept) = (0usize, 0usize);
        let mut filled = None;
        for row in cursor {
            let row = row.map_err(|error| self.failed(&error))?;
            returned += 1;
            if fetch.limit.is_some_and(|limit| kept >= limit) {
                // One past the limit proves there were more. A statement that
                // only reads loses nothing by being left there; anything else
                // is drained, because its rows are not all it does.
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
            for (index, column) in described.iter().enumerate() {
                builder.push(render(&row, index, column).as_deref());
            }
            let cells = builder.finish()?;
            bytes += cells.text_len();
            match fetch.feed {
                Some(feed) => feed.push(cells),
                None => rows.push(cells),
            }
        }

        result.rows_affected = Some(returned as u64);
        result.capped_from = (result.stopped.is_none() && returned > kept).then_some(returned);
        result.columns = columns;
        result.rows = rows;
        result.bytes = bytes;
        // Timed to the last kept row when rows past the limit came after it:
        // draining the statement is not the wait for these.
        result.elapsed = match filled {
            Some(filled) if returned > kept => filled,
            _ => started.elapsed(),
        };
        Ok(result)
    }

    /// A statement the catalog runs, with no feed and no limit.
    fn internal_query(&self, sql: &str, cancel: &CancelToken) -> Result<QueryResult, DbError> {
        self.query_with(sql, cancel, Fetch::default())
    }

    pub fn databases(&self, cancel: &CancelToken) -> Result<crate::db::Databases, DbError> {
        assemble_databases(&self.internal_query(DATABASES_SQL, cancel)?)
    }

    pub fn catalog(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        assemble_catalog(
            self.internal_query(RELATIONS_SQL, cancel)?,
            QueryResult::default(),
        )
    }

    pub fn routines(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        let routines = emptied(
            self.internal_query(ROUTINES_SQL, cancel)?,
            &["identity_arguments", "result_type", "definition"],
        )?;
        assemble_catalog(QueryResult::default(), routines)
    }

    pub fn structure(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        let ask = |sql: &str| self.internal_query(&structure_sql(sql, schema, relation), cancel);
        assemble_structure(
            emptied(ask(STRUCTURE_COLUMNS_SQL)?, &["column_default"])?,
            ask(STRUCTURE_INDEXES_SQL)?,
            ask(STRUCTURE_CONSTRAINTS_SQL)?,
        )
    }

    pub fn schema_graph(
        &self,
        schemas: &[String],
        cancel: &CancelToken,
    ) -> Result<crate::db::SchemaGraph, DbError> {
        let owners = crate::db::schema_literals(crate::db::Engine::Oracle, schemas);
        let ask = |sql: &str| self.internal_query(&graph_sql(sql, &owners), cancel);
        crate::db::assemble_schema_graph(
            schemas,
            &ask(GRAPH_COLUMNS_SQL)?,
            &ask(GRAPH_UNIQUE_SQL)?,
            &ask(GRAPH_FOREIGN_SQL)?,
        )
    }

    /// Fetch the CLOB directly. The driver reads it as LONG text, avoiding
    /// both SQL VARCHAR2 limits and offsets inside UTF-16 surrogate pairs.
    pub fn ddl(
        &self,
        schema: &str,
        relation: &str,
        kind: crate::db::RelationKind,
        cancel: &CancelToken,
    ) -> Result<String, DbError> {
        let object_type = match kind {
            crate::db::RelationKind::Table | crate::db::RelationKind::PartitionedTable => "TABLE",
            crate::db::RelationKind::View => "VIEW",
            crate::db::RelationKind::MaterializedView => "MATERIALIZED_VIEW",
            _ => return Err(plain_error("Unsupported Oracle object type.".into())),
        };
        let sql = format!(
            "SELECT DBMS_METADATA.GET_DDL('{object_type}', {}, {}) AS \"ddl\" FROM DUAL",
            literal(relation),
            literal(schema),
        );
        let result = self.internal_query(&sql, cancel)?;
        result
            .rows
            .first()
            .and_then(|row| row.get(0))
            .map(str::trim)
            .filter(|ddl| ddl.starts_with("CREATE"))
            .map(str::to_owned)
            .ok_or_else(|| plain_error("Oracle returned no readable definition.".into()))
    }

    /// A failed call as the user is told of it. A dead line is remembered, so
    /// [`Self::is_lost`] needs no round trip to say so.
    fn failed(&self, error: &oracledb::Error) -> DbError {
        if matches!(error.kind(), ErrorKind::DeadConnection) {
            self.lost.store(true, Ordering::Relaxed);
        }
        let call = self
            .call
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        call_error(error, &call)
    }
}

fn call_error(error: &oracledb::Error, call: &Call) -> DbError {
    if matches!(call, Call::ShutDown)
        && matches!(
            error.kind(),
            ErrorKind::DeadConnection | ErrorKind::StreamOperation | ErrorKind::TlsOperation
        )
    {
        return plain_error(SESSION_CANCELLED.into());
    }
    query_error(error)
}

/// Oracle reads `''` as NULL, so a catalog column meant to be empty arrives as
/// one, and the shared assemblers refuse a NULL there. The named columns get
/// the empty string back.
fn emptied(mut result: QueryResult, columns: &[&str]) -> Result<QueryResult, DbError> {
    let wanted: Vec<usize> = columns
        .iter()
        .filter_map(|name| {
            result
                .columns
                .iter()
                .position(|column| column.name == *name)
        })
        .collect();
    result.rows = result
        .rows
        .iter()
        .map(|row| {
            Row::new(
                row.iter()
                    .enumerate()
                    .map(|(index, cell)| match cell {
                        Some(text) => Some(text.to_string()),
                        None if wanted.contains(&index) => Some(String::new()),
                        None => None,
                    })
                    .collect::<Vec<crate::db::Cell>>(),
            )
        })
        .collect::<Result<_, _>>()?;
    Ok(result)
}

// The driver groups CALL with anonymous blocks for binding, but CALL is
// a SQL statement and the server rejects a trailing semicolon on it.
fn block_needs_terminator(sql: &str) -> bool {
    !sql.trim_end().ends_with(';')
        && crate::sql::bare_words(crate::db::Engine::Oracle, sql).is_some_and(|words| {
            words.first().is_some_and(|word| {
                word.eq_ignore_ascii_case("BEGIN") || word.eq_ignore_ascii_case("DECLARE")
            })
        })
}

/// `STRUCTURE_*_SQL`'s placeholders, filled with the quoted names.
fn structure_sql(template: &str, schema: &str, relation: &str) -> String {
    let template = template.replace("{type}", COLUMN_TYPE_SQL);
    crate::db::fill_placeholders(&template, &literal(schema), &literal(relation))
}

fn graph_sql(template: &str, owners: &str) -> String {
    template
        .replace("{type}", COLUMN_TYPE_SQL)
        .replace("{schemas}", owners)
}

fn query_error(error: &oracledb::Error) -> DbError {
    DbError {
        message: error.to_string(),
        position: None,
    }
}

/// The type as the structure view and the grid header name it: `NUMBER(10,2)`,
/// `VARCHAR2(40)`, `TIMESTAMP(6)`.
fn type_name(column: &Metadata) -> String {
    column.data_type()
}

/// One cell as text, `None` for a NULL. Chosen by the column's type rather than
/// tried in turn, so a date does not cost a failed conversion on every row.
/// Oracle's `''` is a NULL, so it reads as one here too.
fn render(row: &OracleRow, index: usize, column: &Metadata) -> Option<String> {
    let db_type = column.db_type();
    let text = |row: &OracleRow| row.get::<Option<String>>(index);
    let rendered = if db_type.is_binary_type() {
        row.get::<Option<Vec<u8>>>(index)
            .map(|bytes| bytes.map(|bytes| format!("0x{}", hex::encode_upper(bytes))))
    } else if db_type.is_date_type() {
        row.get::<Option<oracledb::OracleTimestamp>>(index)
            .map(|value| value.map(|value| value.to_string()))
    } else if db_type.is_string_type() {
        text(row)
    } else {
        let name = column.data_type();
        if name.starts_with("INTERVAL DAY") {
            row.get::<Option<oracledb::OracleIntervalDS>>(index)
                .map(|value| value.map(|value| value.to_string()))
        } else if name.starts_with("INTERVAL YEAR") {
            row.get::<Option<oracledb::OracleIntervalYM>>(index)
                .map(|value| value.map(|value| value.to_string()))
        } else if name == "BOOLEAN" {
            row.get::<Option<bool>>(index)
                .map(|value| value.map(|value| value.to_string()))
        } else if name == "BINARY_FLOAT" {
            row.get::<Option<f32>>(index)
                .map(|value| value.map(|value| value.to_string()))
        } else if name == "BINARY_DOUBLE" {
            row.get::<Option<f64>>(index)
                .map(|value| value.map(|value| value.to_string()))
        } else {
            text(row)
        }
    };
    match rendered {
        Ok(value) => value.filter(|value| !value.is_empty()),
        // A type this does not read yet (JSON, VECTOR, an object) is named
        // rather than guessed at or failed on: the rest of the row is fine.
        Err(_) => Some(format!("<{}>", column.data_type())),
    }
}

/// Opens one session. `dial` is the address a tunnel listens on, in the host's
/// place.
///
/// Which `sslmode` gets what, and why none is quietly weakened: the driver
/// verifies a certificate whenever it speaks TLS, so `require`, `verify-ca` and
/// `verify-full` all ask for more than libpq's `require` does and never less.
/// `prefer` is honoured as libpq honours it, a TLS attempt and then plaintext,
/// but only when the TLS attempt failed below the login: a refused password is
/// not sent a second time, which would count twice against a lockout. `disable`
/// is plaintext only.
fn connect(
    server: &ServerConfig,
    dial: Option<String>,
) -> Result<(oracledb::Connection, InterruptHandle), DbError> {
    if server.database.trim().is_empty() {
        return Err(plain_error(
            "Oracle connects to a service: put its name in the Database field.".into(),
        ));
    }
    let (host, port) = match &dial {
        Some(dial) => dial
            .rsplit_once(':')
            .map(|(host, port)| (host.to_string(), port.to_string()))
            .ok_or_else(|| plain_error("The tunnel gave no port to dial.".into()))?,
        None => (
            server.host.clone(),
            server.port.unwrap_or(DEFAULT_PORT).to_string(),
        ),
    };
    let attempt = |tls: bool| -> Result<(oracledb::Connection, InterruptHandle), oracledb::Error> {
        let mut config = oracledb::Config::default()
            .set_credentials(&server.user, &server.password)
            .set_connect_string(&format!(
                "{}://{host}:{port}/{}",
                if tls { "tcps" } else { "tcp" },
                server.database
            ))?
            .set_transport_connect_timeout(Some(Duration::from_secs(CONNECT_TIMEOUT_SECONDS)));
        // The wallet directory, where the driver reads the trust anchors and
        // client certificate (`ewallet.pem`) a TCPS connection is verified by.
        if let Some(wallet) = server.root_certificate.as_deref().filter(|_| tls) {
            config = config.set_wallet_location(wallet);
        }
        let connection = oracledb::connect(config)?;
        if server.statement_timeout > 0 {
            connection.set_call_timeout(Some(Duration::from_secs(u64::from(
                server.statement_timeout,
            ))))?;
        }
        let interrupt = connection.interrupt_handle()?;
        Ok((connection, interrupt))
    };
    match server.sslmode {
        SslMode::Disable => attempt(false).map_err(|error| query_error(&error)),
        SslMode::Prefer => match attempt(true) {
            Ok(opened) => Ok(opened),
            Err(error) if error.db_error_code().is_some() => Err(query_error(&error)),
            Err(_) => attempt(false).map_err(|error| query_error(&error)),
        },
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            attempt(true).map_err(|error| query_error(&error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unterminated_anonymous_block_gets_its_semicolon_back() {
        assert!(block_needs_terminator("begin null; end"));
        assert!(block_needs_terminator(
            "/* call */ DECLARE n INTEGER; BEGIN NULL; END"
        ));
        assert!(!block_needs_terminator("BEGIN NULL; END;  "));
        assert!(!block_needs_terminator("-- begin\nCaLl p('DECLARE')"));
        assert!(!block_needs_terminator("CALL p()"));
    }

    #[test]
    fn structure_queries_are_filled_with_literals() {
        let sql = structure_sql(
            "WHERE owner = {schema} AND table_name = {relation}",
            "HR",
            "EMP",
        );
        assert_eq!(sql, "WHERE owner = 'HR' AND table_name = 'EMP'");
        assert_eq!(
            structure_sql("{schema}, {relation}, {schema}", "{relation}", "O'{schema}"),
            "'{relation}', 'O''{schema}', '{relation}'"
        );
    }

    #[test]
    fn graph_queries_quote_each_owner_once() {
        let owners = crate::db::schema_literals(
            crate::db::Engine::Oracle,
            &["HR".into(), "O'{type}{schemas}".into()],
        );
        for (template, count) in [
            (GRAPH_COLUMNS_SQL, 1),
            (GRAPH_UNIQUE_SQL, 2),
            (GRAPH_FOREIGN_SQL, 1),
        ] {
            let sql = graph_sql(template, &owners);
            assert_eq!(
                sql.matches("IN ('HR', 'O''{type}{schemas}')").count(),
                count
            );
        }
    }

    #[test]
    fn oracle_cleanup_closes_a_stalled_session_but_disarms_after_a_reply() {
        let (close, socket) = std::sync::mpsc::channel();
        let error = bounded_rollback(
            Duration::from_millis(1),
            move || close.send(()).unwrap(),
            || {
                socket.recv_timeout(Duration::from_secs(3)).unwrap();
                Err(plain_error("Connection closed".into()))
            },
        )
        .unwrap_err();
        assert!(error.message.contains("timed out"));
        bounded_rollback(
            Duration::from_secs(5),
            || panic!("a completed rollback must disarm the timer"),
            || Ok(QueryResult::default()),
        )
        .unwrap();
    }

    #[test]
    fn a_late_cancel_cannot_reach_the_next_call_or_start_a_cancelled_run() {
        for first in [CancelToken::default(), CancelToken::alongside()] {
            let mut call = Call::Idle;
            call.start(&first).unwrap();
            let delayed = first.clone();
            assert!(call.running(&delayed));
            let next = CancelToken::default();
            call.start(&next).unwrap();
            delayed.ask();
            assert!(!call.running(&delayed));
            assert!(call.running(&next));

            let mut idle = Call::Idle;
            let error = idle.start(&first).unwrap_err();
            assert!(crate::db::sent_nothing(&error));
            assert!(is_cancel(&error.message));
            assert!(matches!(idle, Call::Idle));
        }
    }

    #[test]
    fn a_reply_that_beats_cancel_keeps_the_count_but_cannot_be_committed() {
        for call in [
            Call::Running(CancelToken::default()),
            Call::Cancelling(Arc::new(())),
            Call::ShutDown,
        ] {
            let mut result = Ok(QueryResult {
                rows_affected: Some(3),
                notice: Some("Run COMMIT".into()),
                ..QueryResult::default()
            });
            assert_eq!(
                call.finish(&mut result),
                matches!(call, Call::Cancelling(_))
            );
            let ran = result.unwrap();
            assert_eq!(ran.rows_affected, Some(3));
            if matches!(call, Call::Running(_)) {
                assert_eq!(ran.transaction_open, None);
                assert_eq!(ran.notice.as_deref(), Some("Run COMMIT"));
            } else {
                assert_eq!(ran.transaction_open, Some(false));
                let notice = ran.notice.unwrap();
                assert!(notice.contains("rolled back") && !notice.contains("COMMIT"));
            }
        }
        let mut acknowledged = Err(plain_error("ORA-01013".into()));
        assert!(!Call::Cancelling(Arc::new(())).finish(&mut acknowledged));
    }

    #[test]
    fn an_interrupted_call_is_told_from_any_other_error() {
        let failure =
            oracledb::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(!is_cancel(
            &call_error(&failure, &Call::Running(CancelToken::default())).message
        ));
        assert!(is_cancel(&call_error(&failure, &Call::ShutDown).message));
        assert!(!is_cancel(&call_error(&failure, &Call::Idle).message));
        assert!(is_cancel(
            "ORA-01013: user requested cancel of current operation"
        ));
        assert!(!is_cancel("ORA-00942: table or view does not exist"));
    }
}
