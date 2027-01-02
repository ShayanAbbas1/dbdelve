//! The DuckDB boundary.
//!
//! Embedded like SQLite: no server, no credentials, a file or nothing at all.
//! What sets it apart is what it reads besides its own tables. A CSV, a
//! Parquet file, a JSON file and -- through `db::xlsx` -- a spreadsheet are
//! each a `FROM` away, which is what makes a profile with no file, held in
//! memory, a useful thing to have open.
//!
//! Results come back as Arrow batches and every cell is rendered by Arrow's
//! own formatter, so a `LIST`, a `STRUCT` or a `DECIMAL(18,3)` reads the way
//! DuckDB's own shell prints it rather than through a match on every type this
//! file would have to keep up with. The few types Arrow has no word for are
//! spelled out first, by [`printable`].
//!
//! DuckDB does not say which table a result column was read from, so a
//! result is editable only when its statement is a plain select of one keyed
//! table, read off the statement and checked against the catalog
//! ([`edit_target`]).

use super::duckdb_info::is_in_memory;
#[cfg(test)]
use super::duckdb_info::{IN_MEMORY, INTERRUPTED, path_from_url};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use duckdb::arrow::array::{
    Array, ArrayRef, AsArray, FixedSizeListArray, Int64Array, LargeListArray, ListArray, MapArray,
    StringArray, StructArray,
};
use duckdb::arrow::compute::cast;
use duckdb::arrow::datatypes::{DataType, Field, FieldRef};
use duckdb::arrow::error::ArrowError;
use duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use duckdb::{AccessMode, Config, InterruptHandle};
use num_bigint::BigUint;

use crate::sql::Projected;

use super::{
    ApplyOutcome, ApplyStage, Catalog, Column, Databases, DbError, EditTarget, Engine, Fetch,
    IncomingKey, QueryResult, RowBuilder, RowMatch, SchemaGraph, Sending, Stopped, Structure,
    Unpicked, VerifiedStep, assemble_catalog, assemble_foreign_keys, assemble_references,
    assemble_schema_graph, assemble_sequences, assemble_structure, optional_cell, plain_error,
    required_cell, schema_literals, terminated,
};

// Workaround for duckdb-rs#920, fixed upstream by #923 but unreleased past
// 1.20000.0: the bundled build links its extension autoregister archive after
// the libduckdb-sys rlib, so GNU ld (aarch64 Linux) has already passed the
// archive that defines `duckdb_register_static_extensions` when the reference
// shows up. Referencing it here, ahead of the rlib, pulls the loader in. Drop
// this once a release carries #923.
#[used]
static STATIC_EXTENSION_LOADER: unsafe extern "C" fn() -> std::ffi::c_int = {
    unsafe extern "C" {
        fn duckdb_register_static_extensions() -> std::ffi::c_int;
    }
    duckdb_register_static_extensions
};

/// A verified apply whose statement timeout ran out between two of its
/// statements, or while it waited for the connection.
fn timed_out() -> DbError {
    plain_error("The statement timeout ran out before the edit was saved.".into())
}

/// How DuckDB refuses a `ROLLBACK` with no transaction to end.
const NO_TRANSACTION: &str = "no transaction is active";

/// A statement timeout armed on a connection's interrupt. Dropped, it is
/// disarmed and waited out: a timer that ran out just as its statement ended
/// has fired by then, so its interrupt cannot reach the next statement.
struct Deadline {
    disarm: Option<Sender<()>>,
    timer: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Deadline {
    fn drop(&mut self) {
        drop(self.disarm.take());
        if let Some(timer) = self.timer.take() {
            let _ = timer.join();
        }
    }
}

#[derive(Clone)]
pub struct Connection {
    connection: Arc<Mutex<duckdb::Connection>>,
    interrupt: Arc<InterruptHandle>,
    /// Never runs a statement, so [`Self::alongside`] can clone it while the
    /// connection above is busy: a second connection to an in-memory database
    /// has to come from the same instance, since a new one would be empty.
    origin: Arc<Mutex<duckdb::Connection>>,
    statement_timeout: Option<Duration>,
    /// Shared by every clone, so a connection opened later lands where the
    /// latest pick says: one cloned from [`Self::origin`] starts where the
    /// instance does, whatever `USE` the others ran.
    pick: Arc<Mutex<Pick>>,
    /// The database and schema a connection of this instance starts on.
    home: Arc<(String, String)>,
    unpicked: Option<Unpicked>,
    /// Opened by [`Self::on_database`] for the tabs bound to its database,
    /// which share it. A `USE` of one moves it for all, so what dbdelve reads
    /// over it for those tabs (a definition, a structure, a catalog) puts it
    /// back on its database first. The connection of the profile is never
    /// held: there a `USE` of the user's is meant to stay, and the catalog
    /// follows it.
    held: bool,
    /// The statements the profile's gated startup script came to, replayed on
    /// every session opened from this instance for the user. Empty until
    /// [`Self::with_startup`] sets it.
    startup: Arc<[String]>,
}

/// The database and schema unqualified names resolve in, None for where the
/// instance starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Pick {
    database: Option<String>,
    schema: Option<String>,
}

impl Connection {
    pub fn open(path: &str, statement_timeout: u32) -> Result<Self, DbError> {
        Self::open_with(path, statement_timeout, false)
    }

    /// Opened by the engine for reads only (`access_mode` `READ_ONLY`): DuckDB
    /// refuses a write on it. A database in memory has no file to open a second
    /// time, so it is refused here.
    pub fn open_read_only(path: &str, statement_timeout: u32) -> Result<Self, DbError> {
        Self::open_with(path, statement_timeout, true)
    }

    fn open_with(path: &str, statement_timeout: u32, read_only: bool) -> Result<Self, DbError> {
        let connection = match path.trim() {
            path if is_in_memory(path) && read_only => {
                return Err(plain_error(
                    "A database in memory cannot be opened read-only.".into(),
                ));
            }
            path if is_in_memory(path) => {
                duckdb::Connection::open_in_memory_with_flags(config(false)?)
                    .map_err(|error| plain_error(error.to_string()))?
            }
            path => {
                let path = crate::store::home_expanded(path);
                // Not created when missing, for the reason `sqlite.rs` gives:
                // a mistyped path would open as an empty database and read as
                // one with nothing in it.
                if !path.exists() {
                    return Err(plain_error(format!(
                        "No database file at {}",
                        path.display()
                    )));
                }
                duckdb::Connection::open_with_flags(&path, config(read_only)?).map_err(|error| {
                    plain_error(format!("Cannot open {}: {error}", path.display()))
                })?
            }
        };
        // Into the database's catalog, so a connection cloned from this one
        // has it too.
        connection
            .register_table_function::<super::xlsx::ReadXlsx>("read_xlsx")
            .map_err(|error| plain_error(error.to_string()))?;
        Self::from_connection(connection, statement_timeout)
    }

    /// Build plain tables before accepting any agent SQL. A view would
    /// preserve its source SQL and need external access on every SELECT.
    ///
    /// `sql` is the statement about to run: only the files it names are read,
    /// so forty shared exports cost a query on one of them nothing. One that
    /// names none may still reach any through a function, and gets them all
    /// rather than a table that looks empty. `None` reads names and types only.
    ///
    /// Also what is wrong with each file that could not be read. Only a
    /// statement that names such a file fails for it.
    pub(super) fn open_agent_files(
        files: &[super::data_file::DataFile],
        sql: Option<&str>,
        timeout: u32,
    ) -> Result<(Self, Vec<String>), DbError> {
        if files.is_empty() {
            return Err(plain_error("No files shared.".into()));
        }
        let named: Vec<_> = files
            .iter()
            .map(|file| sql.is_some_and(|sql| file.named_in(sql)))
            .collect();
        let selective = named.contains(&true);
        let mut problems = Vec::new();
        let failed = |_| plain_error("Could not isolate the shared files in DuckDB.".into());
        // Deliberately skip open_with: read_xlsx uses Rust I/O outside
        // DuckDB's filesystem restrictions. Never register it here.
        let db = duckdb::Connection::open_in_memory_with_flags(config(false)?).map_err(failed)?;
        // Settings are queryable even after external access is locked.
        // Don't inherit proxy credentials or the user's secrets directory.
        db.execute_batch(
            "SET autoinstall_known_extensions=false;
             SET autoload_known_extensions=false;
             SET enable_external_file_cache=false;
             SET temp_directory='';
             SET allow_persistent_secrets=false;
             SET secret_directory='';
             SET http_proxy='';
             SET http_proxy_username='';
             SET http_proxy_password=''",
        )
        .map_err(failed)?;
        let instance = Self::from_connection(db, timeout)?;
        {
            let _deadline = instance.deadline();
            let db = lock(&instance.connection)?;
            let mut opened = Vec::new();
            for (file, named) in files.iter().zip(named) {
                if selective && !named {
                    continue;
                }
                match file.import(&db, sql.is_some()) {
                    Ok(()) => opened.push(file),
                    Err(error) if selective => return Err(error),
                    Err(error) => problems.push(error.message),
                }
            }
            if opened.is_empty() {
                return Err(plain_error(problems.join(" ")));
            }
            // Fail the entire open if even one setting is unavailable.
            db.execute_batch(
                "SET enable_external_access=false;
                 SET lock_configuration=true",
            )
            .map_err(failed)?;
            for file in opened {
                file.expose(&db)?;
            }
            // READ ONLY protects ordinary tables, unlike TEMP tables.
            db.execute_batch("BEGIN TRANSACTION READ ONLY")
                .map_err(failed)?;
        }
        Ok((instance, problems))
    }

    fn from_connection(
        connection: duckdb::Connection,
        statement_timeout: u32,
    ) -> Result<Self, DbError> {
        let origin = connection
            .try_clone()
            .map_err(|error| plain_error(error.to_string()))?;
        let home = run(
            &connection,
            "SELECT current_database(), current_schema()",
            Fetch::default(),
        )?;
        let home = match home.rows.first() {
            Some(row) => (
                row.get(0).unwrap_or_default().to_string(),
                row.get(1).unwrap_or_default().to_string(),
            ),
            None => return Err(plain_error("DuckDB named no current database.".into())),
        };
        Ok(Self {
            interrupt: connection.interrupt_handle(),
            connection: Arc::new(Mutex::new(connection)),
            origin: Arc::new(Mutex::new(origin)),
            statement_timeout: (statement_timeout > 0)
                .then(|| Duration::from_secs(u64::from(statement_timeout))),
            pick: Arc::default(),
            home: Arc::new(home),
            unpicked: None,
            held: false,
            startup: Arc::default(),
        })
    }

    /// Move onto the picked database and schema, as a profile opens. One
    /// that is no longer there -- an attached database is gone once the
    /// instance closes -- leaves the connection where it would be without
    /// it, saying so in [`Self::unpicked`], rather than failing the open.
    pub fn opened_on(mut self, database: Option<String>, schema: Option<String>) -> Self {
        let asked = Pick { database, schema };
        if asked == Pick::default() {
            return self;
        }
        let error = match self.go_here(&asked) {
            Ok(()) => {
                *self.pick() = asked;
                return self;
            }
            Err(error) => error,
        };
        // A failed `USE` moves nothing, so whatever is not tried again is
        // where the instance starts.
        let database = Pick {
            schema: None,
            ..asked.clone()
        };
        let landed = match asked.schema.is_some()
            && database != Pick::default()
            && self.go_here(&database).is_ok()
        {
            true => database,
            false => Pick::default(),
        };
        self.unpicked = Some(Unpicked {
            database: landed.database != asked.database,
            message: format!(
                "{} The connection opened on {} instead.",
                error.message,
                self.spelled(&landed)
            ),
        });
        *self.pick() = landed;
        self
    }

    /// A second connection to the same database, for a statement to run on
    /// beside this one's; see [`super::Connection::query_alongside`]. It
    /// starts on the picked database and schema, as this one is.
    pub fn alongside(&self) -> Result<Self, DbError> {
        let connection = lock(&self.origin)?
            .try_clone()
            .map_err(|error| plain_error(error.to_string()))?;
        let pick = self.pick().clone();
        if pick != Pick::default() {
            self.go(&connection, &pick)?;
        }
        // After the pick, so the script runs last on a session that is already
        // where it will work and the user's own text wins.
        self.replay(&connection)?;
        Ok(Self {
            interrupt: connection.interrupt_handle(),
            connection: Arc::new(Mutex::new(connection)),
            ..self.clone()
        })
    }

    /// A session on `database` of this instance, for the (connection,
    /// database) pair: opened from the instance as [`Self::alongside`] is,
    /// but with a `pick` of its own, which `alongside` shares with the
    /// connection it came from, so moving either never moves the other. It
    /// starts on the database with no schema picked, through the same `USE`
    /// every move makes. It carries no read-only hold; there is none to take
    /// on DuckDB, whose gate is the boundary.
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        let connection = lock(&self.origin)?
            .try_clone()
            .map_err(|error| plain_error(error.to_string()))?;
        let pick = Pick {
            database: Some(database.to_string()),
            schema: None,
        };
        self.go(&connection, &pick)?;
        self.replay(&connection)?;
        Ok(Self {
            interrupt: connection.interrupt_handle(),
            connection: Arc::new(Mutex::new(connection)),
            pick: Arc::new(Mutex::new(pick)),
            unpicked: None,
            held: true,
            ..self.clone()
        })
    }

    /// Runs `statements` now, in the order written, and keeps them for every
    /// session [`Self::alongside`] and [`Self::on_database`] open. The first
    /// error stops the rest.
    pub fn with_startup(mut self, statements: Vec<String>) -> Result<Self, DbError> {
        self.startup = statements.into();
        self.replay(&*lock(&self.connection)?)?;
        Ok(self)
    }

    /// The startup statements on `connection`, rows discarded, each under the
    /// statement timeout armed on `connection`'s own interrupt: a session
    /// opened beside this one is not the one this one's interrupt stops.
    fn replay(&self, connection: &duckdb::Connection) -> Result<(), DbError> {
        let interrupt = connection.interrupt_handle();
        self.startup.iter().try_for_each(|statement| {
            let _deadline = self.deadline_on(&interrupt, Instant::now());
            connection.execute_batch(statement).map_err(query_error)
        })
    }

    fn pick(&self) -> std::sync::MutexGuard<'_, Pick> {
        self.pick
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// For every connection opened from here on; [`Self::apply_pick`] moves
    /// this one.
    pub fn set_database(&self, database: Option<&str>) {
        *self.pick() = Pick {
            database: database.map(str::to_string),
            schema: None,
        };
    }

    pub fn set_schema(&self, schema: Option<&str>) {
        self.pick().schema = schema.map(str::to_string);
    }

    /// `USE` the database and schema last picked, waiting for a statement
    /// running here to finish. Not undone by a `ROLLBACK`, and refused inside
    /// a transaction a failure aborted.
    pub fn apply_pick(&self) -> Result<(), DbError> {
        let connection = lock(&self.connection)?;
        // Read only once the connection is held: two switches whose threads
        // take it out of order both apply the later one.
        let pick = self.pick().clone();
        self.go(&connection, &pick)
    }

    /// A session opened for a database back on it, and on `schema` of it (its
    /// own default when `None`), through the same `USE` every move makes.
    /// `connection` is held by the caller, so the statement that follows runs
    /// where this left it, and the pick is read once it is, as
    /// [`Self::apply_pick`] reads it. Failing is the caller's statement not
    /// being sent.
    fn put_back(
        &self,
        connection: &duckdb::Connection,
        schema: Option<&str>,
    ) -> Result<(), DbError> {
        let pick = Pick {
            database: self.pick().database.clone(),
            schema: schema.map(str::to_string),
        };
        self.go(connection, &pick).map_err(super::unplaced)
    }

    fn go_here(&self, pick: &Pick) -> Result<(), DbError> {
        self.go(&*lock(&self.connection)?, pick)
    }

    /// `USE` `pick` on `connection`, naming the database every time: a bare
    /// name could be a database's or a schema's. Nothing picked is where the
    /// instance starts.
    fn go(&self, connection: &duckdb::Connection, pick: &Pick) -> Result<(), DbError> {
        let quote = |name: &str| Engine::DuckDb.quote_identifier(name);
        let database = pick.database.as_deref().unwrap_or(&self.home.0);
        let target = match (&pick.database, &pick.schema) {
            (Some(_), None) => quote(database),
            (_, schema) => format!(
                "{}.{}",
                quote(database),
                quote(schema.as_deref().unwrap_or(&self.home.1))
            ),
        };
        connection
            .execute_batch(&format!("USE {target}"))
            .map_err(query_error)
    }

    /// `pick` as the status bar names it.
    fn spelled(&self, pick: &Pick) -> String {
        let database = pick.database.as_deref().unwrap_or(&self.home.0);
        match &pick.schema {
            Some(schema) => format!("{database}.{schema}"),
            None => database.to_string(),
        }
    }

    pub fn current_database(&self) -> &str {
        &self.home.0
    }

    pub fn current_schema(&self) -> &str {
        &self.home.1
    }

    pub fn unpicked(&self) -> Option<&Unpicked> {
        self.unpicked.as_ref()
    }

    /// The databases attached to the instance, less the two DuckDB keeps for
    /// itself (`system` and `temp`).
    pub fn databases(&self) -> Result<Databases, DbError> {
        let listed = self.internal_query(
            "SELECT database_name, current_database() AS current
             FROM duckdb_databases()
             WHERE NOT internal
             ORDER BY database_name",
        )?;
        let names = listed
            .rows
            .iter()
            .map(|row| required_cell(&listed, row, "database_name").map(str::to_string))
            .collect::<Result<Vec<_>, _>>()?;
        let current = match listed.rows.first() {
            Some(row) => Some(required_cell(&listed, row, "current")?.to_string()),
            None => None,
        };
        Ok(Databases {
            names,
            current,
            left_out: 0,
        })
    }

    /// Local and immediate, as SQLite's is: an interrupt on an idle connection
    /// does nothing.
    pub fn cancel(&self) -> Result<(), DbError> {
        self.interrupt.interrupt();
        Ok(())
    }

    /// The statement timeout, the way `sqlite.rs` arms its own: a thread that
    /// interrupts unless this is dropped first.
    fn deadline(&self) -> Option<Deadline> {
        self.deadline_from(Instant::now())
    }

    /// [`Self::deadline`] for a limit counted from `started`, firing when what
    /// is left of it runs out.
    fn deadline_from(&self, started: Instant) -> Option<Deadline> {
        self.deadline_on(&self.interrupt, started)
    }

    /// [`Self::deadline_from`] firing `interrupt`, for a session other than
    /// this one's.
    fn deadline_on(&self, interrupt: &Arc<InterruptHandle>, started: Instant) -> Option<Deadline> {
        let left = self.statement_timeout?.saturating_sub(started.elapsed());
        let interrupt = Arc::clone(interrupt);
        let (sender, receiver) = channel::<()>();
        let timer = std::thread::spawn(move || {
            if receiver.recv_timeout(left) == Err(RecvTimeoutError::Timeout) {
                interrupt.interrupt();
            }
        });
        Some(Deadline {
            disarm: Some(sender),
            timer: Some(timer),
        })
    }

    /// Run the submission verbatim, keeping what `fetch` asks for of the last
    /// statement's rows; see [`super::Connection::query`].
    ///
    /// DuckDB runs every statement of a submission but the last as it
    /// prepares it, and the last one streams: its rows arrive a batch at a
    /// time, so a read is stopped past the limit by fetching no further.
    pub fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.submit(sql, fetch, None)
    }

    /// [`Self::query`] for a tab bound to this session's database: the
    /// database the session was opened on, and `schema` of it (the database's
    /// own default when `None`), are put back with the same `USE` every move
    /// makes before the statement, under the lock that runs it. A statement
    /// of another tab, or one of the user's own, may have moved the session
    /// since, and two tabs bound to different schemas of one database share
    /// it, so applying and running as two acquisitions would let one run in
    /// the other's schema. The pick the connection keeps for sessions opened
    /// from it is never written.
    pub fn query_bound(
        &self,
        schema: Option<&str>,
        sql: &str,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.submit(sql, fetch, Some(schema))
    }

    /// `bound` is the schema to put the session back on first, itself `None`
    /// for the database's default, when the run is a bound tab's.
    fn submit(
        &self,
        sql: &str,
        fetch: Fetch,
        bound: Option<Option<&str>>,
    ) -> Result<QueryResult, DbError> {
        // Armed before the lock, so time queued behind another statement on
        // this connection counts against the limit too.
        let _deadline = self.deadline();
        let connection = lock(&self.connection)?;
        let _held = fetch.hold()?;
        if let Some(schema) = bound {
            self.put_back(&connection, schema)?;
        }
        let mut result =
            run(&connection, sql, fetch).map_err(|error| rolled_back(&connection, sql, error))?;
        if !fetch.skip_edit_target && !result.columns.is_empty() {
            (result.edit, result.read_only_reason) = edit_target(&connection, sql, &result.columns);
        }
        Ok(result)
    }

    /// Applies `steps` as one verified sequence on this session, under one
    /// acquisition of its lock, so no other statement runs between the
    /// re-reads and the writes: see [`super::run_verified`]. A count is the
    /// `Count` column DuckDB answers a write with, the rows the statement
    /// matched, and a write-write conflict surfaces at the statement
    /// that met it, so it is a failure at that write. The statement timeout
    /// runs once for the sequence, counted from the call, so time queued for
    /// the lock counts. Its interrupt is armed only once the apply holds the
    /// lock, where it can stop nothing but the apply, and the limit is checked
    /// again before each statement, since an interrupt between two is not
    /// seen by either; it is disarmed for the `ROLLBACK`, which then
    /// completes. `proceed` says no once a Cancel has come.
    ///
    /// `bound` is [`Self::submit`]'s: the schema to put the session back on
    /// first, under the same lock, when the apply is a bound tab's.
    pub fn apply_verified(
        &self,
        steps: &[VerifiedStep],
        proceed: &dyn Fn() -> bool,
        bound: Option<Option<&str>>,
    ) -> ApplyOutcome {
        let started = Instant::now();
        let expired = || {
            self.statement_timeout
                .is_some_and(|limit| started.elapsed() >= limit)
        };
        let failed = |error| ApplyOutcome::Failed {
            stage: ApplyStage::Begin,
            error,
        };
        let connection = match lock(&self.connection) {
            Ok(connection) => connection,
            Err(error) => return failed(error),
        };
        // Registers the run, so a Cancel finds the session, and checks for one
        // that came first, as `submit` does before it touches the session.
        if !proceed() {
            return failed(plain_error("Cancelled before it was sent.".into()));
        }
        if expired() {
            return failed(timed_out());
        }
        let deadline = std::cell::RefCell::new(self.deadline_from(started));
        if let Some(schema) = bound
            && let Err(error) = self.put_back(&connection, schema)
        {
            return failed(error);
        }
        // Not `rolled_back`: that reads a `BEGIN` off the statement's text and
        // ends the transaction itself, and `run_verified` owns the rollback.
        // A `ROLLBACK` with no transaction to end is an error it ignores.
        let mut send = |sql: &str, sending: Sending| {
            match sending {
                Sending::Abandon => drop(deadline.take()),
                Sending::Bracket if sql == "ROLLBACK" => drop(deadline.take()),
                _ if expired() => return Err(timed_out()),
                _ => {}
            }
            if sending == Sending::Open && !connection.is_autocommit() {
                return Err(super::in_a_transaction());
            }
            if sending == Sending::Abandon && connection.is_autocommit() {
                return Ok(QueryResult::default());
            }
            run(&connection, sql, Fetch::default())
        };
        // A file or memory database has no socket to lose, and renders every
        // cell the same way on both reads, so nothing is skipped and no
        // `COMMIT` error means a lost session.
        super::run_verified(
            Engine::DuckDb,
            steps,
            &mut send,
            proceed,
            &|_| false,
            &|_| false,
        )
    }

    /// dbdelve's own SQL, whose rows are never edited.
    fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let _deadline = self.deadline();
        let connection = lock(&self.connection)?;
        if self.held {
            self.put_back(&connection, None)?;
        }
        run(&connection, sql, Fetch::default())
            .map_err(|error| rolled_back(&connection, sql, error))
    }

    /// The tables and views of the database the connection is on, less the
    /// catalogs DuckDB keeps for itself, and which database that is: a `USE`
    /// of the user's moves this connection, so the profile cannot say.
    pub fn catalog(&self) -> Result<Catalog, DbError> {
        let _deadline = self.deadline();
        let connection = lock(&self.connection)?;
        if self.held {
            self.put_back(&connection, None)?;
        }
        // Both under the one lock, so no statement moves the connection
        // between the database named and the objects listed.
        let read = |sql: &str| {
            run(&connection, sql, Fetch::default())
                .map_err(|error| rolled_back(&connection, sql, error))
        };
        let on = read("SELECT current_database() AS database_name")?;
        let database = match on.rows.first() {
            Some(row) => required_cell(&on, row, "database_name")?.to_string(),
            None => {
                return Err(plain_error(
                    "Catalog query returned no database_name.".into(),
                ));
            }
        };
        let relations = read(
            "SELECT schema_name, table_name AS relation_name, 'table' AS relation_kind,
                    estimated_size AS row_estimate, comment AS relation_comment
             FROM duckdb_tables()
             WHERE NOT internal AND database_name = current_database()
             UNION ALL
             SELECT schema_name, view_name, 'view', NULL, comment
             FROM duckdb_views()
             WHERE NOT internal AND database_name = current_database()
             ORDER BY schema_name, relation_name",
        )?;
        Ok(Catalog {
            database: Some(database),
            ..assemble_catalog(relations, QueryResult::default())?
        })
    }

    /// DuckDB's macros are functions of a kind, but not ones with a body to
    /// show the way a routine tab does; none are listed.
    pub fn routines(&self) -> Result<Catalog, DbError> {
        Ok(Catalog::default())
    }

    /// The sequences of the database the connection is on, as a catalog holding
    /// nothing else, for [`Catalog::join_sequences`]. The same database
    /// [`Self::catalog`] reads, and the temporary ones left out as it leaves
    /// out the internal tables.
    ///
    /// Read apart from the catalog, so a `USE` between the two would list
    /// another database's: each row names the database it was read in, which
    /// [`Catalog::merge`] holds against the catalog's.
    pub fn sequences(&self) -> Result<Catalog, DbError> {
        let result = self.internal_query(
            "SELECT database_name, schema_name, sequence_name FROM duckdb_sequences()
             WHERE NOT temporary AND database_name = current_database()
             ORDER BY 2, 3",
        )?;
        let database = match result.rows.first() {
            Some(row) => Some(required_cell(&result, row, "database_name")?.to_string()),
            None => None,
        };
        Ok(Catalog {
            database,
            ..assemble_sequences(result)?
        })
    }

    /// The CREATE statement of `schema.name`, in the database the connection
    /// is on, composed from the sequence's definition. `duckdb_sequences().sql`
    /// is not used: it writes `START` as the counter's current value, so each
    /// `nextval` would change the statement and the read would disclose it.
    pub fn sequence_ddl(&self, schema: &str, name: &str) -> Result<String, DbError> {
        let listed = self.internal_query(&format!(
            "SELECT increment_by::VARCHAR AS increment_by, min_value::VARCHAR AS min_value,
                        max_value::VARCHAR AS max_value, start_value::VARCHAR AS start_value,
                        CASE WHEN cycle THEN 'CYCLE' ELSE 'NO CYCLE' END AS cycle
                 FROM duckdb_sequences()
                 WHERE NOT temporary AND database_name = current_database()
                   AND schema_name = {} AND sequence_name = {}",
            Engine::DuckDb.quote_literal(schema),
            Engine::DuckDb.quote_literal(name),
        ))?;
        let row = listed
            .rows
            .first()
            .ok_or_else(|| plain_error(format!("{schema} has no sequence {name}.")))?;
        let cell = |column| required_cell(&listed, row, column);
        Ok(compose_sequence(
            schema,
            name,
            [
                cell("increment_by")?,
                cell("min_value")?,
                cell("max_value")?,
                cell("start_value")?,
            ],
            cell("cycle")?,
        ))
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        let (schema_literal, relation_literal) = (
            Engine::DuckDb.quote_literal(schema),
            Engine::DuckDb.quote_literal(relation),
        );
        let columns = self.internal_query(&format!(
            "SELECT column_name, lower(data_type) AS data_type,
                        data_type AS declared_type,
                        CASE WHEN is_nullable THEN 'yes' ELSE 'no' END AS nullable,
                        CASE WHEN is_generated
                             THEN 'GENERATED ALWAYS AS (' || generation_expression || ')'
                             ELSE COALESCE(column_default, '') END AS column_default,
                        COALESCE(comment, '') AS column_comment
                 FROM duckdb_columns()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND table_name = {relation_literal}
                 ORDER BY column_index"
        ))?;
        // `expressions` is a list printed as text, `[a, 'lower(b)']`, which the
        // cast reads back, quoting and all. DuckDB has no partial index.
        let indexes = self.internal_query(&format!(
            "SELECT index_name AS object_name,
                        CASE WHEN is_primary THEN 'primary'
                             WHEN is_unique THEN 'unique'
                             ELSE 'plain' END AS index_kind,
                        array_to_string(expressions::VARCHAR[], chr(31)) AS index_columns,
                        COALESCE(sql, '') AS definition
                 FROM duckdb_indexes()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND table_name = {relation_literal}
                 ORDER BY index_name"
        ))?;
        // Written out of the column lists rather than taken from
        // `constraint_text`, which spells a key `PRIMARY KEY(id)`: the
        // Structure view and `Structure::primary_key` read the shape every
        // other engine gives them, `PRIMARY KEY (id)`.
        let constraints = self.internal_query(&format!(
            "SELECT constraint_name AS object_name,
                        constraint_type || ' ('
                            || array_to_string(constraint_column_names, ', ') || ')'
                            || CASE WHEN constraint_type = 'FOREIGN KEY'
                                    THEN ' REFERENCES ' || referenced_table || ' ('
                                         || array_to_string(referenced_column_names, ', ')
                                         || ')'
                                    ELSE '' END
                            AS definition
                 FROM duckdb_constraints()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND table_name = {relation_literal}
                   AND constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
                 ORDER BY constraint_index"
        ))?;
        let choices = enum_choices(&columns);
        let mut structure = assemble_structure(columns, indexes, constraints)?;
        for (column, choices) in structure.columns.iter_mut().zip(choices) {
            column.choices = choices;
        }
        structure.foreign_keys = assemble_foreign_keys(&self.internal_query(&format!(
            "SELECT unnest(constraint_column_names) AS column_name,
                        schema_name AS referenced_schema,
                        referenced_table,
                        unnest(referenced_column_names) AS referenced_column
                 FROM duckdb_constraints()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND table_name = {relation_literal}
                   AND constraint_type = 'FOREIGN KEY'"
        ))?)?;
        Ok(structure)
    }

    /// The tables of schemas of the picked database. A DuckDB foreign key
    /// cannot leave its schema, so no key here is ever a stub.
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        let schema_literals = schema_literals(Engine::DuckDb, schemas);
        let columns = self.internal_query(&format!(
            "SELECT tables.schema_name AS table_schema, tables.table_name, columns.column_name,
                    lower(columns.data_type) AS data_type,
                    CASE WHEN columns.is_nullable THEN 'yes' ELSE 'no' END AS nullable
             FROM duckdb_tables() AS tables
             LEFT JOIN duckdb_columns() AS columns
                    ON columns.database_name = tables.database_name
                   AND columns.schema_name = tables.schema_name
                   AND columns.table_name = tables.table_name
             WHERE NOT tables.internal
               AND tables.database_name = current_database()
               AND tables.schema_name IN ({schema_literals})
             ORDER BY tables.schema_name, tables.table_name, columns.column_index"
        ))?;
        // A constraint row carries its columns as a list, so each is unnested
        // by position rather than by two `unnest`s that only happen to stay
        // paired. The explicit indexes are read as their expressions, which
        // is all `duckdb_indexes` has: each is unquoted, then looked up among
        // the table's columns, and an index with an element that is none (an
        // expression) makes nothing unique.
        let unique_keys = self.internal_query(&format!(
            "SELECT table_schema, table_name, constraint_name, column_name, key_kind
             FROM (
                 SELECT schema_name AS table_schema, table_name, constraint_name,
                        constraint_column_names[position] AS column_name,
                        CASE WHEN constraint_type = 'PRIMARY KEY'
                             THEN 'primary' ELSE 'unique' END AS key_kind,
                        position
                 FROM (
                     SELECT *, unnest(range(1, len(constraint_column_names) + 1)) AS position
                     FROM duckdb_constraints()
                     WHERE database_name = current_database()
                       AND schema_name IN ({schema_literals})
                       AND constraint_type IN ('PRIMARY KEY', 'UNIQUE')
                 )
                 UNION ALL
                 SELECT chosen.schema_name, chosen.table_name, chosen.index_name,
                        columns.column_name, 'unique', chosen.position
                 FROM (
                     SELECT schema_name, table_name, index_name, len(names) AS size, names,
                            unnest(range(1, len(names) + 1)) AS position
                     FROM (
                         SELECT schema_name, table_name, index_name,
                                list_transform(
                                    expressions::VARCHAR[],
                                    lambda element: CASE
                                        WHEN regexp_matches(element, '^\"([^\"]|\"\")*\"$')
                                        THEN replace(substr(element, 2, len(element) - 2), '\"\"', '\"')
                                        ELSE element
                                    END
                                ) AS names
                         FROM duckdb_indexes()
                         WHERE database_name = current_database()
                           AND schema_name IN ({schema_literals})
                           AND is_unique
                     )
                 ) AS chosen
                 JOIN duckdb_columns() AS columns
                   ON columns.database_name = current_database()
                  AND columns.schema_name = chosen.schema_name
                  AND columns.table_name = chosen.table_name
                  AND lower(columns.column_name) = lower(chosen.names[chosen.position])
                 QUALIFY count(*) OVER (
                     PARTITION BY chosen.schema_name, chosen.table_name, chosen.index_name
                 ) = chosen.size
             )
             ORDER BY table_schema, table_name, constraint_name, position"
        ))?;
        let foreign_keys = self.internal_query(&format!(
            "SELECT schema_name AS table_schema, table_name, constraint_name,
                    constraint_column_names[position] AS column_name,
                    schema_name AS referenced_schema,
                    referenced_table,
                    referenced_column_names[position] AS referenced_column
             FROM (
                 SELECT *, unnest(range(1, len(constraint_column_names) + 1)) AS position
                 FROM duckdb_constraints()
                 WHERE database_name = current_database()
                   AND schema_name IN ({schema_literals})
                   AND constraint_type = 'FOREIGN KEY'
             )
             ORDER BY table_schema, table_name, constraint_name, position"
        ))?;
        assemble_schema_graph(schemas, &columns, &unique_keys, &foreign_keys)
    }

    /// Who points at this relation. A DuckDB foreign key names its parent by
    /// table alone, in its own schema.
    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        let result = self.internal_query(&format!(
            "SELECT schema_name AS source_schema, table_name AS source_table,
                        unnest(constraint_column_names) AS column_name,
                        unnest(referenced_column_names) AS referenced_column,
                        constraint_name
                 FROM duckdb_constraints()
                 WHERE database_name = current_database()
                   AND constraint_type = 'FOREIGN KEY'
                   AND schema_name = {} AND referenced_table = {}",
            Engine::DuckDb.quote_literal(schema),
            Engine::DuckDb.quote_literal(relation),
        ))?;
        assemble_references(&result)
    }

    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        let (schema_literal, relation_literal) = (
            Engine::DuckDb.quote_literal(schema),
            Engine::DuckDb.quote_literal(relation),
        );
        let listed = self.internal_query(&format!(
            "SELECT sql FROM duckdb_tables()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND table_name = {relation_literal}
                 UNION ALL
                 SELECT sql FROM duckdb_views()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND view_name = {relation_literal}
                 UNION ALL
                 SELECT sql FROM duckdb_indexes()
                 WHERE database_name = current_database()
                   AND schema_name = {schema_literal} AND table_name = {relation_literal}
                   AND sql IS NOT NULL"
        ))?;
        let statements = listed
            .rows
            .iter()
            .map(|row| required_cell(&listed, row, "sql").map(terminated))
            .collect::<Result<Vec<_>, _>>()?;
        if statements.is_empty() {
            return Err(plain_error(format!("{schema} has no relation {relation}.")));
        }
        Ok(statements.join("\n"))
    }
}

/// `CREATE SEQUENCE` for `schema.name`, every name quoted. `numbers` are
/// increment, minimum, maximum and start, as the server prints them; `cycle`
/// is `CYCLE` or `NO CYCLE`.
fn compose_sequence(schema: &str, name: &str, numbers: [&str; 4], cycle: &str) -> String {
    let [increment, minimum, maximum, start] = numbers;
    format!(
        "CREATE SEQUENCE {} INCREMENT BY {increment} MINVALUE {minimum} MAXVALUE {maximum} \
         START {start} {cycle};",
        Engine::DuckDb.qualified(schema, name)
    )
}

/// Only an explicit Create action may make a missing file. DuckDB rejects
/// empty files, so initialize a private sibling and publish it without ever
/// opening or replacing a file another process may have created meanwhile.
pub(super) fn create_file(mut path: std::path::PathBuf) -> Result<String, String> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("Choose a name for the new database file.".into());
    }
    let name = path
        .to_str()
        .ok_or("Choose a file name that is valid UTF-8.")?;
    if name.trim() != name || name.ends_with('.') {
        return Err("Choose a file name without a trailing space or period.".into());
    }
    if path.extension().is_none() {
        path.set_extension("duckdb");
    }
    let destination = path.display().to_string();
    // Match DuckDB's Path::AddSuffixToPath, including Unix file names
    // containing '?' and Windows extended paths starting with \\?\.
    let (base, tail) = match destination.find('?') {
        Some(at) if !destination.starts_with(r"\\?\") => destination.split_at(at),
        _ => (destination.as_str(), ""),
    };
    const LOG_SUFFIXES: [&str; 3] = [".wal", ".wal.checkpoint", ".wal.recovery"];
    let lower = base.to_ascii_lowercase();
    if LOG_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix)) {
        return Err("That name is reserved for DuckDB recovery files. Choose a new name.".into());
    }
    let failed = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => {
            "That file already exists. Choose a new name or open the existing file.".to_string()
        }
        _ => format!("Could not create the database file: {error}"),
    };
    let parent = path.parent().unwrap();
    // DuckDB resolves symlinks before writing. A '?' in a directory
    // would redirect the log outside the chosen folder.
    #[cfg(unix)]
    if tail.contains('/')
        || parent
            .canonicalize()
            .map_err(failed)?
            .as_os_str()
            .as_encoded_bytes()
            .contains(&b'?')
    {
        return Err("Choose a folder without '?' so DuckDB can write its recovery files beside the database.".into());
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix(".dbdelve-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir_in(parent).map_err(failed)?;
    let staged = dir.path().join("new.duckdb");
    let db = duckdb::Connection::open(&staged)
        .map_err(|error| format!("Could not initialize the database: {error}"))?;
    db.close()
        .map_err(|(_, error)| format!("Could not close the new database: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))
            .map_err(failed)?;
    }
    // DuckDB can replay, move or delete a previous database's recovery
    // files on open or checkpoint. Only proceed if each one is absent.
    for suffix in LOG_SUFFIXES {
        match std::fs::symlink_metadata(format!("{base}{suffix}{tail}")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed(error)),
            Ok(_) => {
                return Err(format!(
                    "A DuckDB recovery file ({suffix}) already exists for that name. Choose a new name."
                ));
            }
        }
    }
    tempfile::TempPath::try_from_path(staged)
        .map_err(failed)?
        .persist_noclobber(&path)
        .map_err(|e| failed(e.error))?;
    Ok(destination)
}

/// Arrow's export of a DuckDB type it has no type of its own for: tagged
/// with the type's name rather than squeezed into the nearest Arrow type,
/// where a `UHUGEINT` wraps into a negative `DECIMAL(38,0)` and a `HUGEINT`
/// cannot be told from a decimal. [`printable`] reads the tags.
fn config(read_only: bool) -> Result<Config, DbError> {
    let config = Config::default()
        .with("arrow_lossless_conversion", "true")
        .map_err(|error| plain_error(error.to_string()))?;
    if read_only {
        return config
            .access_mode(AccessMode::ReadOnly)
            .map_err(|error| plain_error(error.to_string()));
    }
    Ok(config)
}

fn lock(
    connection: &Mutex<duckdb::Connection>,
) -> Result<std::sync::MutexGuard<'_, duckdb::Connection>, DbError> {
    connection.lock().map_err(|_| {
        plain_error("The connection is unavailable after an earlier internal failure.".into())
    })
}

fn run(connection: &duckdb::Connection, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
    let started = Instant::now();
    let mut statement = connection.prepare(sql).map_err(query_error)?;
    let schema = statement
        .stream_arrow([])
        .map_err(query_error)?
        .get_schema();
    let columns: Vec<Column> = schema
        .fields()
        .iter()
        .map(|field| Column {
            name: field.name().clone(),
            data_type: Some(type_name(field)),
        })
        .collect();

    // A command answers with a column of its own: `Count`, the rows a write
    // changed, or `Success`, empty. Which statements those are is the
    // parser's call, since a `SELECT count(*) AS "Count"` has the same shape.
    let command = match schema.fields().as_ref() {
        [field] => matches!(
            (field.name().as_str(), type_name(field).as_str()),
            ("Count", "bigint") | ("Success", "boolean")
        ),
        _ => false,
    };
    if command && !crate::sql::answers_with_rows(Engine::DuckDb, sql) {
        let changed = statement.step().map_err(query_error)?.and_then(|batch| {
            let counts = batch.column(0).as_any().downcast_ref::<Int64Array>()?;
            (!counts.is_empty() && !counts.is_null(0)).then(|| counts.value(0))
        });
        return Ok(QueryResult {
            rows_affected: changed.and_then(|changed| u64::try_from(changed).ok()),
            elapsed: started.elapsed(),
            ..QueryResult::default()
        });
    }

    if let Some(feed) = fetch.feed {
        feed.begin(columns.clone());
    }
    // `NULL` inside a list or a struct, where DuckDB writes it too. A cell
    // that is NULL itself never reaches the formatter.
    let options = FormatOptions::default()
        .with_null("NULL")
        .with_date_format(Some("%Y-%m-%d"))
        .with_timestamp_format(Some("%Y-%m-%d %H:%M:%S%.f"))
        .with_timestamp_tz_format(Some("%Y-%m-%d %H:%M:%S%.f%:z"));
    let mut result = QueryResult::default();
    let mut builder = RowBuilder::default();
    let mut cell = String::new();
    // This set's rows, kept or not, and kept: a fed row is not in `rows` to
    // be counted.
    let (mut returned, mut kept) = (0, 0);
    let mut filled = None;
    'batches: while let Some(batch) = statement.step().map_err(query_error)? {
        let arrays = batch
            .columns()
            .iter()
            .zip(schema.fields())
            .map(|(array, field)| printable(array, field, &options))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| plain_error(error.to_string()))?;
        let formatters = arrays
            .iter()
            .map(|array| ArrayFormatter::try_new(array.as_ref(), &options))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| plain_error(error.to_string()))?;
        // Logical, not physical: a bare `NULL` arrives as Arrow's null type,
        // which has no validity buffer and so no physical nulls.
        let nulls: Vec<_> = arrays.iter().map(|array| array.logical_nulls()).collect();
        for row in 0..batch.len() {
            returned += 1;
            if fetch.full(kept, result.bytes, columns.len()) {
                // Dropping the statement at the end of this call ends the
                // read; there is no server to tell.
                if fetch.reads_only {
                    result.stopped = Some(Stopped::AtLimit);
                    break 'batches;
                }
                // Draining, with nothing more to keep: the rest of this batch
                // only needs counting.
                returned += batch.len() - row - 1;
                continue 'batches;
            }
            kept += 1;
            if fetch.limit == Some(kept) {
                filled = Some(started.elapsed());
                if let Some(feed) = fetch.feed {
                    feed.fill();
                }
            }
            for (nulls, formatter) in nulls.iter().zip(&formatters) {
                if nulls.as_ref().is_some_and(|nulls| nulls.is_null(row)) {
                    builder.push(None);
                    continue;
                }
                cell.clear();
                write!(cell, "{}", formatter.value(row))
                    .map_err(|_| plain_error("A value could not be rendered as text.".into()))?;
                builder.push(Some(&cell));
            }
            let cells = builder.finish()?;
            result.bytes += cells.text_len();
            match fetch.feed {
                Some(feed) => feed.push(cells),
                None => result.rows.push(cells),
            }
        }
    }

    // A query's count is the rows it returned.
    result.rows_affected = Some(returned as u64);
    result.capped_from = (result.stopped.is_none() && returned > kept).then_some(returned);
    // Timed to the last kept row when rows past the limit came after it:
    // draining the statement is not the wait for these.
    result.elapsed = match filled {
        Some(filled) if returned > kept => filled,
        _ => started.elapsed(),
    };
    result.columns = columns;
    Ok(result)
}

/// Each column's enum values, read out of its type as declared: the
/// `data_type` the structure shows is lowercased, and a value's case is its
/// own. A named enum type is spelled out as `ENUM('a', 'b')` there, and a list
/// of them as `ENUM(…)[]`, which lists nothing.
fn enum_choices(columns: &QueryResult) -> Vec<Vec<String>> {
    let spelling = super::EnumSpelling {
        heads: &["ENUM"],
        backslash: false,
        numbered: false,
    };
    columns
        .rows
        .iter()
        .map(|row| {
            optional_cell(columns, row, "declared_type")
                .and_then(|declared| super::enum_labels(declared, spelling))
                .unwrap_or_default()
        })
        .collect()
}

/// Whether `=` against a column's value rendered as text finds it, for the
/// type the catalog gives the column. Fail closed: only types the pinned
/// engine was seen to match are listed.
///
/// ponytail: a type is added when
/// `tests::every_listed_type_matches_its_row_by_its_rendered_text` exercises it
/// on the pinned engine. Left off: `BLOB` (rendered as hex, which reads back as
/// the characters), lists of text, structs and maps (rendered without quoting,
/// so a comma splits a value and a struct or a map does not read back), enums,
/// fixed-size arrays and the rest.
fn is_matchable(data_type: &str) -> bool {
    const LISTED: &[&str] = &[
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "BIGINT",
        "HUGEINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
        "UHUGEINT",
        "BOOLEAN",
        "VARCHAR",
        "FLOAT",
        "DOUBLE",
        "DECIMAL",
        "DATE",
        "TIME",
        "TIMESTAMP",
        "TIMESTAMP WITH TIME ZONE",
        "TIME WITH TIME ZONE",
        "INTERVAL",
        "UUID",
        "JSON",
        "BIT",
        "INTEGER[]",
        "BIGINT[]",
    ];
    let name = data_type.to_ascii_uppercase();
    // `DECIMAL(10,2)` is one type whatever its precision.
    let base = match name.split_once('(') {
        Some(("DECIMAL", _)) => "DECIMAL",
        _ => name.as_str(),
    };
    LISTED.contains(&base)
}

/// Which table these columns can be written back to, if any.
///
/// DuckDB names no column's table, so the statement says where each column
/// came from, and only a select of one table's own columns
/// ([`crate::sql::table_read`]) answers at all; the catalog says what the
/// table is and which key names its rows. Every step may answer "no", a
/// failed lookup included: the user's statement has already succeeded. A table
/// with no primary key is named by every column, or answers the reason it is
/// not.
fn edit_target(
    connection: &duckdb::Connection,
    sql: &str,
    columns: &[Column],
) -> (Option<EditTarget>, Option<String>) {
    let Some(target) = keyed_or_keyless_target(connection, sql, columns) else {
        return (None, None);
    };
    match target {
        Ok(target) => (Some(target), None),
        Err(reason) => (None, Some(reason)),
    }
}

/// [`edit_target`]'s steps, where `None` is "no, and nothing to say about it"
/// and `Err` is the reason a keyless table is read-only.
fn keyed_or_keyless_target(
    connection: &duckdb::Connection,
    sql: &str,
    columns: &[Column],
) -> Option<Result<EditTarget, String>> {
    let read = crate::sql::table_read(Engine::DuckDb, sql)?;
    let (schema, table) = resolved_table(connection, &read.table)?;
    let lookup = |sql: String| -> Option<Vec<String>> {
        let result = run(connection, &sql, Fetch::default()).ok()?;
        result
            .rows
            .iter()
            .map(|row| row.get(0).map(str::to_string))
            .collect()
    };
    let (schema_literal, table_literal) = (
        Engine::DuckDb.quote_literal(&schema),
        Engine::DuckDb.quote_literal(&table),
    );
    let names = lookup(format!(
        "SELECT column_name FROM duckdb_columns()
         WHERE database_name = current_database()
           AND schema_name = {schema_literal} AND table_name = {table_literal}
         ORDER BY column_index"
    ))?;
    let key = lookup(format!(
        "SELECT unnest(constraint_column_names) FROM duckdb_constraints()
         WHERE database_name = current_database()
           AND schema_name = {schema_literal} AND table_name = {table_literal}
           AND constraint_type = 'PRIMARY KEY'"
    ))?;

    let origins: Vec<Option<String>> = read
        .columns
        .iter()
        .flat_map(|projected| match projected {
            Projected::Every => names.iter().cloned().map(Some).collect(),
            // Case-blind, as DuckDB reads a name whether quoted or not. One
            // that is no column of the table is something else spelled as a
            // name: `rowid`, or the table's whole row.
            Projected::Column(written) => vec![
                names
                    .iter()
                    .find(|name| name.eq_ignore_ascii_case(written))
                    .cloned(),
            ],
            Projected::Computed => vec![None],
        })
        .collect();
    // The statement read one way and the driver's columns another, so neither
    // reading can be trusted to say which column is which.
    if origins.len() != columns.len() {
        return None;
    }
    // One table column twice would be written twice by one edit.
    let mut seen = HashSet::new();
    if !origins.iter().flatten().all(|origin| seen.insert(origin)) {
        return None;
    }
    let keys = key
        .iter()
        .map(|name| {
            origins
                .iter()
                .position(|origin| origin.as_ref() == Some(name))
        })
        .collect::<Option<Vec<usize>>>()?;
    if !keys.is_empty() {
        return Some(Ok(EditTarget {
            schema,
            table,
            columns: origins,
            keys,
            ..Default::default()
        }));
    }

    // No primary key, whatever unique index there is. Every column of the
    // table names the row, never some of them: a column left out of the WHERE
    // matches rows the user is not looking at.
    if origins.iter().any(Option::is_none) {
        return None;
    }
    let described = |column: &str| {
        lookup(format!(
            "SELECT {column} FROM duckdb_columns()
             WHERE database_name = current_database()
               AND schema_name = {schema_literal} AND table_name = {table_literal}
             ORDER BY column_index"
        ))
    };
    let (types, generated) = (described("data_type")?, described("is_generated")?);
    if types.len() != names.len() || generated.len() != names.len() {
        return None;
    }
    let refusal = |what: String| {
        Some(Err(format!(
            "A table without a primary key is edited by matching every column, and {what}."
        )))
    };
    if let Some((name, data_type)) = names
        .iter()
        .zip(&types)
        .find(|(_, data_type)| !is_matchable(data_type))
    {
        return refusal(format!(
            "{name} ({}) cannot be matched by its value",
            data_type.to_ascii_lowercase()
        ));
    }
    let (mut keys, mut fixed) = (Vec::new(), Vec::new());
    for (name, generated) in names.iter().zip(&generated) {
        let Some(at) = origins
            .iter()
            .position(|origin| origin.as_deref() == Some(name.as_str()))
        else {
            return refusal(format!("{name} is not in the result"));
        };
        keys.push(at);
        if generated == "true" {
            fixed.push(at);
        }
    }
    Some(Ok(EditTarget {
        schema,
        table,
        columns: origins,
        keys,
        row_match: RowMatch::EveryColumn { fixed },
        ..Default::default()
    }))
}

/// The stored schema and name of the base table `written` names in the
/// database the connection is on, where an `UPDATE` dbdelve writes as
/// `"schema"."table"` would land on the same table.
///
/// Asked of the connection that ran the statement, so a `USE` -- the
/// profile's picked database and schema, or the user's own -- is the one in
/// force: a one-part name is looked for in the current schema, the first
/// place DuckDB looks after the temporary catalog.
///
/// Refused wherever that is in doubt: a search path other than the one entry
/// a `USE` writes for the current database and schema (DuckDB tries each entry
/// in turn), a temporary table or view of the same name (the temporary
/// catalog is searched first), a schema whose name is also an attached
/// database's, and a three-part name in another database.
fn resolved_table(connection: &duckdb::Connection, written: &[String]) -> Option<(String, String)> {
    let at = run(
        connection,
        "SELECT current_database(), current_schema(), current_setting('search_path')",
        Fetch::default(),
    )
    .ok()?;
    let [row] = at.rows.as_slice() else {
        return None;
    };
    let (current_database, current_schema, path) = (row.get(0)?, row.get(1)?, row.get(2)?);
    if !path.is_empty() && search_path(path)? != [[current_database, current_schema]] {
        return None;
    }

    let literal = |name: &str| Engine::DuckDb.quote_literal(name);
    let (schema, table, also) = match written {
        [table] => (literal(current_schema), literal(table), String::new()),
        [schema, table] => (literal(schema), literal(table), String::new()),
        [database, schema, table] => (
            literal(schema),
            literal(table),
            format!(
                "AND lower(current_database()) = lower({})",
                literal(database)
            ),
        ),
        _ => return None,
    };
    let result = run(
        connection,
        &format!(
            "SELECT found.schema_name, found.table_name FROM duckdb_tables() AS found
             WHERE found.database_name = current_database()
               AND lower(found.schema_name) = lower({schema})
               AND lower(found.table_name) = lower({table})
               AND NOT EXISTS (SELECT 1 FROM duckdb_databases()
                               WHERE lower(database_name) = lower(found.schema_name))
               AND NOT EXISTS (SELECT 1 FROM duckdb_tables()
                               WHERE database_name = 'temp'
                                 AND lower(table_name) = lower({table}))
               AND NOT EXISTS (SELECT 1 FROM duckdb_views()
                               WHERE database_name = 'temp'
                                 AND lower(view_name) = lower({table}))
               {also}"
        ),
        Fetch::default(),
    )
    .ok()?;
    match result.rows.as_slice() {
        [row] => Some((row.get(0)?.to_string(), row.get(1)?.to_string())),
        _ => None,
    }
}

/// A `search_path` setting's entries, each a name's dotted parts unquoted.
/// None for one DuckDB itself would not read.
fn search_path(text: &str) -> Option<Vec<Vec<String>>> {
    let mut entries = vec![vec![String::new()]];
    let mut chars = text.chars().peekable();
    // Whether the part being read has anything in it yet, quoted or not.
    let mut started = false;
    while let Some(next) = chars.next() {
        let entry = entries.last_mut()?;
        match next {
            '"' => {
                loop {
                    match chars.next()? {
                        '"' if chars.peek() == Some(&'"') => {
                            chars.next();
                            entry.last_mut()?.push('"');
                        }
                        '"' => break,
                        other => entry.last_mut()?.push(other),
                    }
                }
                started = true;
            }
            '.' if started => {
                entry.push(String::new());
                started = false;
            }
            ',' if started => {
                entries.push(vec![String::new()]);
                started = false;
            }
            '.' | ',' => return None,
            other => {
                entry.last_mut()?.push(other);
                started = true;
            }
        }
    }
    started.then_some(entries)
}

/// End the transaction a failed submission opened, and say so in the error,
/// for the reason `sqlite.rs` gives.
///
/// Read off the submission's text, as `mysql.rs` does, because duckdb-rs
/// answers `is_autocommit` with `true` whatever the connection is in. A
/// typo inside a transaction the user began earlier is theirs to finish and
/// is left alone. A `BEGIN` sent inside one fails and aborts it, so it has
/// nothing left in it but a `ROLLBACK` either way. One the batch already
/// ended, with a `COMMIT` before the statement that failed, has nothing to
/// roll back or report.
fn rolled_back(connection: &duckdb::Connection, sql: &str, error: DbError) -> DbError {
    let Some(start) = Engine::DuckDb.transaction_start() else {
        return error;
    };
    if !sql
        .trim_start()
        .get(..start.len())
        .is_some_and(|word| word.eq_ignore_ascii_case(start))
    {
        return error;
    }
    let outcome = match connection.execute_batch("ROLLBACK") {
        Ok(()) => "The transaction the batch opened was rolled back; nothing it wrote remains."
            .to_string(),
        Err(failure) if failure.to_string().contains(NO_TRANSACTION) => return error,
        Err(failure) => format!(
            "The transaction the batch opened is still open: the rollback failed too. {failure}"
        ),
    };
    DbError {
        message: format!("{}\n\n{outcome}", error.message),
        position: error.position,
    }
}

/// `array` in types Arrow's formatter prints the way DuckDB's shell does,
/// inside a list, a struct or a map too.
///
/// A zone a timestamp names is spelled as its offset: DuckDB hands a
/// `TIMESTAMPTZ` over as UTC under the zone's name, and Arrow formats a named
/// zone only with `chrono-tz`, which links the whole zone database in for the
/// one name DuckDB ever gives. A type [`config`] tags, which Arrow would print
/// as bytes, is written out as text, and so is a date or a timestamp column
/// that holds an infinity.
fn printable(
    array: &ArrayRef,
    field: &Field,
    options: &FormatOptions,
) -> Result<ArrayRef, ArrowError> {
    if let Some(name) = extension(field) {
        return match name.as_str() {
            "boolean" => cast(array, &DataType::Boolean),
            "hugeint" => spelled(array, |bytes| {
                Some(i128::from_le_bytes(bytes.try_into().ok()?).to_string())
            }),
            "uhugeint" => spelled(array, |bytes| {
                Some(u128::from_le_bytes(bytes.try_into().ok()?).to_string())
            }),
            "uuid" => spelled(array, |bytes| {
                Some(uuid::Uuid::from_slice(bytes).ok()?.to_string())
            }),
            "bit" => spelled(array, bits),
            "bignum" => spelled(array, bignum),
            "time_tz" => spelled(array, time_tz),
            _ => Ok(array.clone()),
        };
    }
    let item = |values: &ArrayRef, field: &FieldRef| -> FieldRef {
        Arc::new(Field::new(
            field.name(),
            values.data_type().clone(),
            field.is_nullable(),
        ))
    };
    Ok(match field.data_type() {
        DataType::Timestamp(unit, Some(_)) => finite_or_spelled(
            &cast(array, &DataType::Timestamp(*unit, Some("+00:00".into())))?,
            options,
        )?,
        DataType::Date32 | DataType::Timestamp(_, None) => finite_or_spelled(array, options)?,
        DataType::List(field) => {
            let list = array.as_list::<i32>();
            let values = printable(list.values(), field, options)?;
            if Arc::ptr_eq(&values, list.values()) {
                return Ok(array.clone());
            }
            Arc::new(ListArray::try_new(
                item(&values, field),
                list.offsets().clone(),
                values,
                list.nulls().cloned(),
            )?)
        }
        DataType::LargeList(field) => {
            let list = array.as_list::<i64>();
            let values = printable(list.values(), field, options)?;
            if Arc::ptr_eq(&values, list.values()) {
                return Ok(array.clone());
            }
            Arc::new(LargeListArray::try_new(
                item(&values, field),
                list.offsets().clone(),
                values,
                list.nulls().cloned(),
            )?)
        }
        DataType::FixedSizeList(field, size) => {
            let list = array.as_fixed_size_list();
            let values = printable(list.values(), field, options)?;
            if Arc::ptr_eq(&values, list.values()) {
                return Ok(array.clone());
            }
            Arc::new(FixedSizeListArray::try_new(
                item(&values, field),
                *size,
                values,
                list.nulls().cloned(),
            )?)
        }
        DataType::Map(field, sorted) => {
            let map = array.as_map();
            let entries: ArrayRef = Arc::new(map.entries().clone());
            let printed = printable(&entries, field, options)?;
            if Arc::ptr_eq(&printed, &entries) {
                return Ok(array.clone());
            }
            Arc::new(MapArray::try_new(
                item(&printed, field),
                map.offsets().clone(),
                printed.as_struct().clone(),
                map.nulls().cloned(),
                *sorted,
            )?)
        }
        DataType::Struct(fields) => {
            let structure = array.as_struct();
            let columns = structure
                .columns()
                .iter()
                .zip(fields)
                .map(|(column, field)| printable(column, field, options))
                .collect::<Result<Vec<_>, _>>()?;
            if columns
                .iter()
                .zip(structure.columns())
                .all(|(printed, column)| Arc::ptr_eq(printed, column))
            {
                return Ok(array.clone());
            }
            let fields = columns
                .iter()
                .zip(fields)
                .map(|(column, field)| item(column, field))
                .collect::<Vec<_>>();
            Arc::new(StructArray::try_new(
                fields.into(),
                columns,
                structure.nulls().cloned(),
            )?)
        }
        _ => array.clone(),
    })
}

/// `array` as text when it holds DuckDB's `infinity` or `-infinity`: the
/// widest value its integer holds, either way, which Arrow reads as a date
/// past the end of its calendar and fails to print. Left as it is otherwise.
fn finite_or_spelled(array: &ArrayRef, options: &FormatOptions) -> Result<ArrayRef, ArrowError> {
    let infinity = |value: i64, widest: i64| {
        if value == widest {
            Some("infinity")
        } else if value == -widest {
            Some("-infinity")
        } else {
            None
        }
    };
    let data = array.to_data();
    let infinities: Vec<_> = match array.data_type() {
        DataType::Date32 => data
            .buffer::<i32>(0)
            .iter()
            .map(|&day| infinity(day.into(), i32::MAX.into()))
            .collect(),
        _ => data
            .buffer::<i64>(0)
            .iter()
            .map(|&moment| infinity(moment, i64::MAX))
            .collect(),
    };
    if infinities.iter().all(Option::is_none) {
        return Ok(array.clone());
    }
    let formatter = ArrayFormatter::try_new(array.as_ref(), options)?;
    let values: StringArray = infinities
        .iter()
        .enumerate()
        .map(|(row, infinity)| {
            array.is_valid(row).then(|| match infinity {
                Some(infinity) => infinity.to_string(),
                None => formatter.value(row).to_string(),
            })
        })
        .collect();
    Ok(Arc::new(values))
}

/// The DuckDB type `field` carries under an Arrow extension, as [`config`]
/// asks for: Arrow's own boolean as bytes, UUID and JSON, or one of DuckDB's
/// it calls opaque.
fn extension(field: &Field) -> Option<String> {
    let metadata = field.metadata();
    match metadata.get("ARROW:extension:name")?.as_str() {
        "arrow.bool8" => Some("boolean".into()),
        "arrow.uuid" => Some("uuid".into()),
        "arrow.json" => Some("json".into()),
        "arrow.opaque" => {
            let opaque: serde_json::Value =
                serde_json::from_str(metadata.get("ARROW:extension:metadata")?).ok()?;
            Some(opaque.get("type_name")?.as_str()?.to_string())
        }
        _ => None,
    }
}

/// A column of bytes as the text `spell` makes of each value.
fn spelled(
    array: &ArrayRef,
    spell: impl Fn(&[u8]) -> Option<String>,
) -> Result<ArrayRef, ArrowError> {
    let spell = |bytes: Option<&[u8]>| -> Result<Option<String>, ArrowError> {
        bytes
            .map(|bytes| {
                spell(bytes).ok_or_else(|| {
                    ArrowError::InvalidArgumentError(format!(
                        "{} bytes are not a value of this type",
                        bytes.len()
                    ))
                })
            })
            .transpose()
    };
    let values: StringArray = match array.data_type() {
        DataType::FixedSizeBinary(_) => array
            .as_fixed_size_binary()
            .iter()
            .map(spell)
            .collect::<Result<_, _>>()?,
        DataType::Binary => array
            .as_binary::<i32>()
            .iter()
            .map(spell)
            .collect::<Result<_, _>>()?,
        other => {
            return Err(ArrowError::InvalidArgumentError(format!(
                "{other} is not a type of bytes"
            )));
        }
    };
    Ok(Arc::new(values))
}

/// A `BIT` as DuckDB packs it: a byte saying how many of the next byte's
/// leading bits are padding, then the bits.
fn bits(bytes: &[u8]) -> Option<String> {
    const NIBBLES: [&str; 16] = [
        "0000", "0001", "0010", "0011", "0100", "0101", "0110", "0111", "1000", "1001", "1010",
        "1011", "1100", "1101", "1110", "1111",
    ];
    let (&padding, bytes) = bytes.split_first()?;
    let padding = usize::from(padding);
    let len = bytes.len().checked_mul(8)?;
    if padding > len {
        return None;
    }
    let mut bits = String::with_capacity(len);
    for &byte in bytes {
        bits.push_str(NIBBLES[usize::from(byte >> 4)]);
        bits.push_str(NIBBLES[usize::from(byte & 15)]);
    }
    bits.drain(..padding);
    Some(bits)
}

/// A `BIGNUM` as DuckDB packs it: a three-byte header whose top bit is set
/// for a number that is not negative, then its magnitude in base 256, most
/// significant byte first. A negative number has every byte inverted.
fn bignum(bytes: &[u8]) -> Option<String> {
    let negative = bytes.first()? & 0x80 == 0;
    let digits = bytes.get(3..)?;
    let magnitude = match negative {
        true => BigUint::from_bytes_be(&digits.iter().map(|byte| !byte).collect::<Vec<_>>()),
        false => BigUint::from_bytes_be(digits),
    };
    Some(match negative {
        true => format!("-{magnitude}"),
        false => magnitude.to_string(),
    })
}

/// A `TIMETZ` as DuckDB packs it: microseconds since midnight in the high
/// 40 bits, and in the low 24 its offset in seconds taken from the widest
/// DuckDB allows, so that times sort by the instant they name.
fn time_tz(bytes: &[u8]) -> Option<String> {
    const WIDEST_OFFSET: i64 = 16 * 3600 - 1;
    let bits = u64::from_le_bytes(bytes.try_into().ok()?);
    let offset = WIDEST_OFFSET - (bits & 0xff_ffff) as i64;
    let micros = bits >> 24;
    let (seconds, micros) = (micros / 1_000_000, micros % 1_000_000);
    let mut time = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    if micros > 0 {
        let fraction = format!("{micros:06}");
        time.push('.');
        time.push_str(fraction.trim_end_matches('0'));
    }
    let sign = if offset < 0 { '-' } else { '+' };
    let offset = offset.unsigned_abs();
    let (hours, minutes, seconds) = (offset / 3600, offset / 60 % 60, offset % 60);
    write!(time, "{sign}{hours:02}").ok()?;
    if minutes > 0 || seconds > 0 {
        write!(time, ":{minutes:02}").ok()?;
    }
    if seconds > 0 {
        write!(time, ":{seconds:02}").ok()?;
    }
    Some(time)
}

/// An Arrow type under the name DuckDB gives it, lowercased as every engine's
/// type names are in the grid, so `db::is_numeric_type` and the Structure view
/// read the same words DuckDB's own shell prints.
fn type_name(field: &Field) -> String {
    if let Some(name) = extension(field) {
        return match name.as_str() {
            "time_tz" => "time with time zone".into(),
            _ => name,
        };
    }
    match field.data_type() {
        DataType::Boolean => "boolean".into(),
        DataType::Int8 => "tinyint".into(),
        DataType::Int16 => "smallint".into(),
        DataType::Int32 => "integer".into(),
        DataType::Int64 => "bigint".into(),
        DataType::UInt8 => "utinyint".into(),
        DataType::UInt16 => "usmallint".into(),
        DataType::UInt32 => "uinteger".into(),
        DataType::UInt64 => "ubigint".into(),
        DataType::Float16 | DataType::Float32 => "float".into(),
        DataType::Float64 => "double".into(),
        DataType::Decimal128(precision, scale) | DataType::Decimal256(precision, scale) => {
            format!("decimal({precision},{scale})")
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "varchar".into(),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => "blob".into(),
        DataType::Date32 | DataType::Date64 => "date".into(),
        DataType::Time32(_) | DataType::Time64(_) => "time".into(),
        DataType::Timestamp(_, None) => "timestamp".into(),
        DataType::Timestamp(_, Some(_)) => "timestamp with time zone".into(),
        DataType::Interval(_) | DataType::Duration(_) => "interval".into(),
        DataType::List(item) | DataType::LargeList(item) => format!("{}[]", type_name(item)),
        DataType::FixedSizeList(item, size) => format!("{}[{size}]", type_name(item)),
        DataType::Struct(_) => "struct".into(),
        DataType::Map(..) => "map".into(),
        DataType::Dictionary(_, value) => type_name(&Field::new("", value.as_ref().clone(), true)),
        other => other.to_string().to_lowercase(),
    }
}

/// DuckDB's message as it wrote it. It carries no offset into the statement
/// that `DbError::position` could point the editor at; its `LINE 1:` excerpt
/// already shows where.
fn query_error(error: duckdb::Error) -> DbError {
    DbError {
        message: error.to_string(),
        position: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::IndexKind;

    /// The fixtures beside the other engines' seeds, by absolute path: a
    /// relative one would resolve against wherever the test runner stands.
    fn fixture(name: &str) -> String {
        format!("{}/dev/duckdb/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    fn memory(setup: &str) -> Connection {
        let connection = Connection::open(IN_MEMORY, 0).expect("an in-memory database opens");
        if !setup.is_empty() {
            connection.query(setup, Fetch::default()).expect("setup");
        }
        connection
    }

    #[test]
    fn a_type_duckdb_names_no_other_way_reads_lowercase() {
        let result = memory("")
            .query("SELECT NULL AS nothing", Fetch::default())
            .expect("the query runs");
        assert_eq!(result.columns[0].data_type.as_deref(), Some("null"));
    }

    #[test]
    fn a_sequences_ddl_is_its_create_statement() {
        let connection = memory("CREATE SEQUENCE ticket START 5 INCREMENT 2;");
        let ddl = connection
            .sequence_ddl("main", "ticket")
            .expect("the definition is read");
        assert!(ddl.starts_with("CREATE SEQUENCE"), "{ddl}");
        assert!(ddl.contains("ticket"), "{ddl}");
        assert!(ddl.contains("START 5"), "{ddl}");
        assert!(ddl.contains("INCREMENT BY 2"), "{ddl}");
    }

    #[test]
    fn a_sequences_ddl_does_not_move_with_its_counter() {
        let connection = memory("CREATE SEQUENCE ticket START 5 INCREMENT 2;");
        let before = connection.sequence_ddl("main", "ticket").unwrap();
        connection
            .query(
                "SELECT nextval('ticket'); SELECT nextval('ticket');",
                Fetch::default(),
            )
            .expect("the counter moves");
        assert_eq!(
            connection.sequence_ddl("main", "ticket").unwrap(),
            before,
            "the definition carries no current value"
        );
    }

    #[test]
    fn a_composed_sequence_quotes_names_whatever_they_hold() {
        assert_eq!(
            compose_sequence(
                "we \"ird\"",
                "t\u{ef}cket no",
                ["-3", "-9", "-1", "-1"],
                "CYCLE"
            ),
            "CREATE SEQUENCE \"we \"\"ird\"\"\".\"t\u{ef}cket no\" INCREMENT BY -3 MINVALUE -9 \
             MAXVALUE -1 START -1 CYCLE;"
        );
    }

    #[test]
    fn a_composed_sequence_recreates_it() {
        let setup = "CREATE SCHEMA \"we \"\"ird\"\"\"; \
                     CREATE SEQUENCE \"we \"\"ird\"\"\".\"t\u{ef}cket no\" \
                     START 7 INCREMENT 3 MAXVALUE 100 CYCLE;";
        let connection = memory(setup);
        let ddl = connection
            .sequence_ddl("we \"ird\"", "t\u{ef}cket no")
            .expect("the definition is read");
        connection
            .query(
                "DROP SEQUENCE \"we \"\"ird\"\"\".\"t\u{ef}cket no\"",
                Fetch::default(),
            )
            .expect("dropped");
        connection.query(&ddl, Fetch::default()).expect(&ddl);
        assert_eq!(
            connection
                .sequence_ddl("we \"ird\"", "t\u{ef}cket no")
                .unwrap(),
            ddl,
            "the statement names the sequence it was read from and defines it the same"
        );
    }

    #[test]
    fn a_missing_sequence_has_no_definition() {
        let connection = memory("");
        let error = connection
            .sequence_ddl("main", "nope")
            .expect_err("there is none");
        assert!(error.message.contains("nope"), "{}", error.message);
    }

    fn sequences_by_schema(catalog: &Catalog) -> Vec<(&str, Vec<&str>)> {
        catalog
            .schemas
            .iter()
            .filter(|schema| !schema.sequences.is_empty())
            .map(|schema| {
                let names = schema.sequences.iter().map(String::as_str).collect();
                (schema.name.as_str(), names)
            })
            .collect()
    }

    const WITH_SEQUENCES: &str = "CREATE TABLE t (id INTEGER); CREATE SEQUENCE s; \
                                  CREATE SCHEMA other; CREATE SEQUENCE other.n;";

    #[test]
    fn a_sequence_lands_in_the_second_half_of_the_catalog() {
        let connection = memory(WITH_SEQUENCES);
        let wanted = vec![("main", vec!["s"]), ("other", vec!["n"])];

        let read = connection.sequences().expect("the sequences are read");
        assert_eq!(sequences_by_schema(&read), wanted);

        let connection = crate::db::Connection::DuckDb(connection);
        let second = connection
            .routines(&crate::db::Shown::everything())
            .expect("the second half is read");
        assert_eq!(sequences_by_schema(&second), wanted);

        let mut screen = connection
            .catalog(&crate::db::Shown::everything())
            .expect("the first half is read");
        screen.merge(second);
        assert_eq!(sequences_by_schema(&screen), wanted);
        let main = &screen.schemas[0];
        assert_eq!(main.name, "main");
        assert_eq!(main.relations.len(), 1);
        assert_eq!(main.relations[0].name, "t");
        // Only sequences in it, so the second half brings it in, last.
        assert_eq!(
            screen.schemas.last().map(|s| s.name.as_str()),
            Some("other")
        );
    }

    #[test]
    fn the_first_half_of_the_catalog_lists_no_sequences() {
        let connection = memory(WITH_SEQUENCES);
        let first = connection.catalog().expect("the first half is read");
        assert!(sequences_by_schema(&first).is_empty());
    }

    #[test]
    fn sequences_read_after_a_use_are_not_merged_into_the_first_databases_catalog() {
        let connection = memory(WITH_SEQUENCES);
        connection
            .query(
                "ATTACH ':memory:' AS b; CREATE SEQUENCE b.main.elsewhere",
                Fetch::default(),
            )
            .expect("attached");
        let mut screen = connection.catalog().expect("the first half is read");
        connection.query("USE b", Fetch::default()).expect("moved");
        let second = crate::db::Connection::DuckDb(connection)
            .routines(&crate::db::Shown::everything())
            .expect("the second half is read");
        assert_eq!(second.database.as_deref(), Some("b"));

        screen.merge(second);
        assert!(
            sequences_by_schema(&screen).is_empty(),
            "b's are not listed"
        );
        assert_eq!(screen.schemas.len(), 1, "nor a schema that held only them");
    }

    /// Every type a keyless table may hold, each with a value and whether it is
    /// matched by its rendered text on the pinned engine.
    const TYPE_SAMPLES: &[(&str, &str)] = &[
        ("tinyint", "-5"),
        ("smallint", "300"),
        ("integer", "42"),
        ("bigint", "9007199254740993"),
        ("hugeint", "170141183460469231731687303715884105727"),
        ("utinyint", "200"),
        ("usmallint", "60000"),
        ("uinteger", "4000000000"),
        ("ubigint", "18446744073709551615"),
        ("uhugeint", "340282366920938463463374607431768211455"),
        ("boolean", "true"),
        ("varchar", "'h''e llo, \\ {a: 1}'"),
        ("varchar(5)", "''"),
        ("float", "0.1"),
        ("double", "0.30000000000000004"),
        ("decimal(10,2)", "-12.50"),
        ("decimal(38,10)", "1.1234567890"),
        ("date", "'2024-02-29'"),
        ("time", "'12:34:56.123456'"),
        ("timestamp", "'2024-02-29 12:34:56.123456'"),
        ("timestamp with time zone", "'2024-06-01 00:00:00-07'"),
        ("time with time zone", "'12:34:56+02'"),
        (
            "interval",
            "INTERVAL '1 year 2 months 3 days 4 hours 5 minutes 6.789 seconds'",
        ),
        ("uuid", "'8F1F4D3A-1B2C-4D5E-8F90-123456789ABC'"),
        ("json", "'{\"a\": [1,   2]}'::JSON"),
        ("bit", "'0101'::BIT"),
        ("integer[]", "[1, NULL, 3]"),
        ("bigint[]", "[9007199254740993]"),
    ];

    /// Types the pinned engine does not find by their rendered text, and so
    /// types a keyless table may not hold: a blob renders as hex, which reads
    /// back as the characters; a list of text, a struct and a map render
    /// without quoting, so a comma in a value splits it and a struct or a map
    /// does not read back at all.
    const UNMATCHED_SAMPLES: &[(&str, &str)] = &[
        ("blob", "'abc'::BLOB"),
        ("varchar[]", "['a, b', 'c']"),
        ("struct(a integer, b varchar)", "{'a': 1, 'b': 'x, y'}"),
        ("map(varchar, integer)", "MAP {'a': 1}"),
    ];

    /// The catalog's name for the type of the one column of a scratch table
    /// declared `declared`, and how many of its rows the column's own rendered
    /// text finds, through the literal dbdelve would write.
    fn matched_by_its_rendered_text(
        declared: &str,
        value: &str,
    ) -> (String, Result<String, String>) {
        let connection = memory(&format!(
            "CREATE TABLE t (c {declared}); INSERT INTO t VALUES ({value});"
        ));
        let catalog = connection
            .query(
                "SELECT data_type FROM duckdb_columns() WHERE table_name = 't'",
                Fetch::default(),
            )
            .expect("the catalog answers");
        let data_type = catalog.rows[0].get(0).expect("a type").to_string();
        let read = connection
            .query("SELECT c FROM t", Fetch::default())
            .expect("the column reads");
        let rendered = read.rows[0].get(0).expect("a value").to_string();
        let literal = Engine::DuckDb.quote_value(&rendered, read.columns[0].data_type.as_deref());
        let counted = connection
            .query(
                &format!("SELECT COUNT(*) FROM t WHERE c = {literal}"),
                Fetch::default(),
            )
            .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string())
            .map_err(|error| error.message);
        (data_type, counted)
    }

    #[test]
    fn every_listed_type_matches_its_row_by_its_rendered_text() {
        for (declared, value) in TYPE_SAMPLES {
            let (data_type, counted) = matched_by_its_rendered_text(declared, value);
            assert_eq!(counted.as_deref(), Ok("1"), "{declared}: {value}");
            assert!(
                is_matchable(&data_type),
                "{declared} matches by its rendered text and is not listed ({data_type})"
            );
        }
        for (declared, value) in UNMATCHED_SAMPLES {
            let (data_type, counted) = matched_by_its_rendered_text(declared, value);
            assert_ne!(counted.as_deref(), Ok("1"), "{declared}: {value}");
            assert!(
                !is_matchable(&data_type),
                "{declared} does not match by its rendered text and is listed ({data_type})"
            );
        }
        // Left off without a probe of their own: types that need a parameter
        // to be spelled, and the ones a rendering does not carry whole.
        for data_type in [
            "ENUM('a', 'b')",
            "INTEGER[2]",
            "BIGNUM",
            "UNION(a INTEGER)",
            "TIMESTAMP_NS",
        ] {
            assert!(!is_matchable(data_type), "{data_type}");
        }
    }

    /// The built-in list as the bundled build answers it: scalar, aggregate and
    /// macro functions the build marks as changing nothing, the grammar-defined
    /// names, minus the engine's own deny and egress names. Table functions are
    /// left out on purpose (see `DuckDB`'s `builtin_functions` in `spec.rs`).
    fn built_in_list() -> String {
        let connection = memory("");
        let answer = connection
            .query(
                "SELECT DISTINCT lower(function_name) FROM duckdb_functions() \
                 WHERE internal AND NOT coalesce(has_side_effects, false) \
                 AND function_type IN ('scalar', 'aggregate', 'macro') ORDER BY 1",
                Fetch::default(),
            )
            .expect("the catalog answers");
        let version = connection
            .query(
                "SELECT library_version FROM pragma_version()",
                Fetch::default(),
            )
            .expect("the version answers");
        let version = version.rows[0].get(0).expect("a version").to_string();
        let mut names: Vec<String> = answer
            .rows
            .iter()
            .filter_map(|row| row.get(0))
            .map(str::to_owned)
            .collect();
        assert!(
            names.iter().any(|name| name == "lower"),
            "the catalog answered nothing"
        );
        let spec = &crate::db::Engine::DuckDb.spec().sql;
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
            "# DuckDB {version} duckdb_functions(): internal scalar, aggregate and macro functions without side effects, plus grammar-defined names,\n\
             # minus denied_functions and egress_functions. Written by the_built_in_list_is_written_from_the_bundled_catalog.\n"
        );
        for name in names {
            list.push_str(&name);
            list.push('\n');
        }
        list
    }

    #[test]
    fn the_built_in_list_is_the_bundled_catalogs_answer() {
        let committed: Vec<&str> = include_str!("functions/duckdb.txt").lines().collect();
        let fresh = built_in_list();
        assert_eq!(
            committed,
            fresh.lines().collect::<Vec<&str>>(),
            "src/db/functions/duckdb.txt is not what the bundled build answers; if the \
             duckdb pin moved, run the_built_in_list_is_written_from_the_bundled_catalog"
        );
    }

    #[test]
    #[ignore = "writes src/db/functions/duckdb.txt from the bundled build; run when the duckdb pin moves"]
    fn the_built_in_list_is_written_from_the_bundled_catalog() {
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/src/db/functions/duckdb.txt"),
            built_in_list(),
        )
        .expect("the list is written");
    }

    fn cells(result: &QueryResult) -> Vec<Vec<Option<&str>>> {
        result.rows.iter().map(|row| row.iter().collect()).collect()
    }

    fn count(connection: &Connection) -> String {
        connection
            .query("SELECT count(*) FROM t", Fetch::default())
            .unwrap()
            .rows[0]
            .get(0)
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_csv_file_is_a_table_away() {
        let result = memory("")
            .query(
                &format!(
                    "SELECT nombre FROM read_csv('{}') WHERE ciudad = 'Londres'",
                    fixture("clientes.csv")
                ),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(result.columns[0].name, "nombre");
        assert_eq!(cells(&result), [[Some("Ada Lovelace")]]);
    }

    /// The premise of DuckDB's `bare_path_reads`: a quoted string in a table
    /// position is read as a file, wherever the table goes, and the agent's
    /// gate asks first for each spelling.
    #[test]
    fn a_quoted_path_reads_the_file_wherever_the_table_goes() {
        let path = fixture("clientes.csv");
        let connection = memory("");
        for sql in [
            format!("SELECT * FROM '{path}'"),
            format!("SELECT * FROM \"{path}\""),
            format!("SELECT * FROM '{path}' a, '{path}' b"),
            format!("SELECT 1 FROM (SELECT 1) x WHERE 1 IN (SELECT 1 FROM '{path}')"),
        ] {
            let result = connection.query(&sql, Fetch::default()).unwrap();
            assert!(!result.rows.is_empty(), "{sql} returned no rows");
            assert!(
                matches!(
                    crate::sql::agent_gate(
                        crate::db::Engine::DuckDb,
                        &sql,
                        crate::sql::Mode::ReadWrite
                    ),
                    crate::sql::AgentVerdict::Approve(..)
                ),
                "{sql} is not asked about"
            );
        }
    }

    /// Table functions of extensions the embedded build does not load, so
    /// `duckdb_functions()` cannot list them: they read a file, a lake or
    /// another server all the same.
    const EXTENSION_READERS: &[&str] = &[
        "iceberg_scan",
        "delta_scan",
        "st_read",
        "sqlite_scan",
        "postgres_scan",
        "postgres_query",
        "mysql_scan",
        "mysql_query",
    ];

    #[test]
    fn every_file_reading_table_function_is_on_the_egress_list() {
        let connection = memory("");
        let result = connection
            .query(
                "SELECT DISTINCT function_name FROM duckdb_functions() \
                 WHERE function_type = 'table' ORDER BY 1",
                Fetch::default(),
            )
            .unwrap();
        let listed = crate::db::Engine::DuckDb.spec().sql.egress_functions;
        let found: Vec<&str> = result.rows.iter().filter_map(|row| row.get(0)).collect();
        assert!(found.contains(&"read_csv"), "the catalog answered nothing");
        for name in &found {
            let reads = name.starts_with("read_")
                || name.starts_with("parquet_")
                || name.ends_with("_scan")
                || *name == "glob"
                || *name == "sniff_csv";
            assert!(
                !reads || listed.contains(name),
                "{name} is in duckdb_functions() and not on egress_functions"
            );
        }
        for name in listed {
            assert!(
                found.contains(name) || EXTENSION_READERS.contains(name),
                "{name} is on egress_functions and is neither in duckdb_functions() nor an extension reader"
            );
        }
    }

    #[test]
    fn agent_files_are_plain_tables_on_a_locked_instance() {
        use crate::db::data_file::DataFile;
        let dir = tempfile::tempdir().unwrap();
        let picked = dir.path().join("sample[1].csv");
        let other = dir.path().join("sample1.csv");
        std::fs::write(&picked, "id,score\n1,42\n").unwrap();
        std::fs::write(&other, "id,score\n2,999\n").unwrap();
        let file = DataFile::picked(&picked).unwrap();
        let name = &file.relation;
        let open = || {
            Connection::open_agent_files(std::slice::from_ref(&file), Some(""), 30)
                .unwrap()
                .0
        };
        let user = memory(
            "CREATE TABLE private AS SELECT 7 AS n; CREATE VIEW personal AS SELECT * FROM private",
        );
        let sql = format!("SELECT score FROM {name}");
        let settings = "SELECT count(*) FROM duckdb_settings()
                        WHERE name IN ('secret_directory', 'http_proxy', 'http_proxy_username',
                                       'http_proxy_password', 'temp_directory') AND value <> ''";
        assert_eq!(
            cells(&open().query(settings, Fetch::default()).unwrap()),
            [[Some("0")]]
        );
        assert_eq!(
            cells(&open().query(&sql, Fetch::default()).unwrap()),
            [[Some("42")]]
        );
        assert!(
            !open()
                .ddl("main", name)
                .unwrap()
                .contains(dir.path().to_str().unwrap())
        );
        let other = Engine::DuckDb.quote_literal(other.to_str().unwrap());
        let xlsx = Engine::DuckDb.quote_literal(&fixture("facturas.xlsx"));
        for sql in [
            "SELECT * FROM private".to_owned(),
            "SELECT * FROM personal".into(),
            format!("SELECT * FROM read_csv({other})"),
            format!("SELECT * FROM {other}"),
            format!("SELECT * FROM read_xlsx({xlsx})"),
            "SELECT * FROM read_csv('https://example.invalid/unopened.csv')".into(),
            format!("INSERT INTO {name} VALUES (3, 0)"),
            format!("COPY {name} TO {other}"),
            format!("ATTACH {other} AS forbidden"),
            "LOAD httpfs".into(),
            "SET enable_external_access=true".into(),
        ] {
            // Bypass the SQL gate deliberately to exercise DuckDB itself.
            assert!(open().query(&sql, Fetch::default()).is_err(), "{sql}");
        }
        assert_eq!(
            cells(
                &user
                    .query(
                        &format!("SELECT score FROM read_csv({other})"),
                        Fetch::default()
                    )
                    .unwrap()
            ),
            [[Some("999")]]
        );
        std::fs::write(&picked, "id,score\n1,100\n").unwrap();
        assert_eq!(DataFile::picked(&picked).unwrap().relation, *name);
        assert_eq!(
            cells(&open().query(&sql, Fetch::default()).unwrap()),
            [[Some("100")]]
        );
    }

    #[test]
    fn agent_files_read_what_the_path_holds_now_and_only_the_files_named() {
        use crate::db::data_file::DataFile;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for (name, text) in [
            ("a.csv", "n\n1\n"),
            ("b.csv", "n\n2\n"),
            ("broken.parquet", "malformed"),
        ] {
            std::fs::write(path(name), text).unwrap();
        }
        let files =
            ["a.csv", "b.csv", "broken.parquet"].map(|n| DataFile::picked(&path(n)).unwrap());
        let read = |sql: &str| {
            let (db, problems) = Connection::open_agent_files(&files, Some(sql), 30)?;
            Ok::<_, DbError>((db.query(sql, Fetch::default())?, problems))
        };
        let a = format!("SELECT n FROM {}", files[0].relation);
        let (rows, problems) = read(&a).unwrap();
        assert_eq!(cells(&rows), [[Some("1")]]);
        assert!(problems.is_empty(), "a broken file nobody asked for");
        // Case folds in an identifier, so it folds in the search for one.
        assert_eq!(cells(&read(&a.to_uppercase()).unwrap().0), [[Some("1")]]);
        std::fs::write(path("a.csv"), "n\n100\n200\n").unwrap();
        assert_eq!(cells(&read(&a).unwrap().0), [[Some("100")], [Some("200")]]);
        let error = read(&format!("SELECT * FROM {}", files[2].relation)).unwrap_err();
        assert!(
            error.message.contains(&files[2].relation),
            "{}",
            error.message
        );
        assert!(!error.message.contains(dir.path().to_str().unwrap()));
        // A name put together by a function finds rows, not an empty table.
        let (head, tail) = files[1].relation.split_at(9);
        let built = format!("SELECT n FROM query_table('{head}' || '{tail}')");
        let (rows, problems) = read(&built).unwrap();
        assert_eq!(cells(&rows), [[Some("2")]]);
        assert_eq!(problems.len(), 1);
        let (db, problems) = Connection::open_agent_files(&files, None, 30).unwrap();
        assert_eq!(db.catalog().unwrap().schemas[0].relations.len(), 2);
        assert!(problems[0].contains(&files[2].relation), "{problems:?}");
        assert!(Connection::open_agent_files(&files[2..], None, 30).is_err());
    }

    #[test]
    fn a_kept_copy_of_agent_files_serves_only_what_a_fresh_read_would_answer() {
        use crate::db::data_file::{DataFile, Snapshot};
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["a.csv", "b.csv"] {
            std::fs::write(path(name), "n\n1\n2\n3\n").unwrap();
        }
        duckdb::Connection::open(path("shop.duckdb")).unwrap();
        let files = ["a.csv", "b.csv", "shop.duckdb"].map(|n| DataFile::picked(&path(n)).unwrap());
        let [a, b, shop] = files
            .each_ref()
            .map(|f| format!("SELECT n FROM {}", f.relation));
        let both = format!("{a} UNION ALL {b}");
        let kept = Snapshot::before(&files, &both).unwrap();
        let (db, _) = Connection::open_agent_files(&files, Some(&both), 30).unwrap();
        assert!(kept.serves(&files, &a) && kept.serves(&files, &both));
        // A read stopped at its limit leaves the copy fit for the next one.
        let capped = Fetch {
            limit: Some(1),
            reads_only: true,
            ..Default::default()
        };
        assert_eq!(db.query(&both, capped).unwrap().rows.len(), 1);
        assert_eq!(db.query(&a, Fetch::default()).unwrap().rows.len(), 3);

        assert!(!kept.serves(&files, &shop), "a file it does not hold");
        assert!(!kept.serves(&files, "SELECT 1"), "may reach any file");
        // One no longer shared must not stay readable through a function.
        assert!(!kept.serves(&files[..1], &a));
        std::fs::write(path("b.csv"), "n\n4\n").unwrap();
        assert!(!kept.serves(&files, &a));
        // Keeping an attached database would lock its owner out.
        assert!(Snapshot::before(&files, &shop).is_none());
        assert!(Snapshot::before(&files, "SELECT 1").is_none());
    }

    #[test]
    fn agent_files_attach_duckdb_databases_read_only_beside_data_files() {
        use crate::db::data_file::DataFile;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let outside = path("outside.csv");
        std::fs::write(&outside, "n\n7\n").unwrap();
        for (name, sql) in [
            (
                "shop.duckdb",
                format!(
                    "CREATE TABLE orders AS SELECT 1 AS id, 42 AS amount;
                     CREATE SCHEMA crm; CREATE TABLE crm.\"Big Clients\" AS SELECT 1 AS id, 'Robin' AS who;
                     CREATE VIEW doubled AS SELECT amount * 2 AS amount FROM orders;
                     CREATE VIEW leak AS SELECT * FROM read_csv('{}')",
                    outside.display()
                ),
            ),
            ("old.db", "CREATE TABLE orders AS SELECT 9 AS amount".to_owned()),
        ] {
            duckdb::Connection::open(path(name)).unwrap().execute_batch(&sql).unwrap();
        }
        std::fs::write(path("rates.csv"), "id,rate\n1,2\n").unwrap();
        let files =
            ["shop.duckdb", "old.db", "rates.csv"].map(|n| DataFile::picked(&path(n)).unwrap());
        let [shop, old, rates] = files.each_ref().map(|f| f.relation.as_str());
        // Open in the user's own window as well, with a commit still in the WAL.
        let users = duckdb::Connection::open(path("shop.duckdb")).unwrap();
        users
            .execute_batch("SET checkpoint_threshold='1GB'; UPDATE orders SET amount = 43")
            .unwrap();
        // Windows refuses a second open of a database that is being written.
        #[cfg(windows)]
        drop(users);
        let query = |sql: &str| {
            let (db, _) = Connection::open_agent_files(&files, Some(sql), 30)?;
            db.query(sql, Fetch::default())
        };
        let joined = format!(
            "SELECT o.amount * r.rate + p.amount, c.who, d.amount
             FROM {shop}__orders o JOIN {rates} r USING (id)
             JOIN \"{shop}__crm__Big Clients\" c USING (id), {old}__orders p, {shop}__doubled d"
        );
        assert_eq!(
            cells(&query(&joined).unwrap()),
            [[Some("95"), Some("Robin"), Some("86")]]
        );
        for sql in [
            format!("INSERT INTO {shop}.main.orders VALUES (2, 1)"),
            format!("SELECT * FROM {shop}__leak"),
            format!("SELECT * FROM {shop}.main.leak"),
            format!("DROP TABLE {shop}.main.orders"),
        ] {
            assert!(query(&sql).is_err(), "{sql}");
        }
        let (db, problems) = Connection::open_agent_files(&files, None, 30).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let catalog = db.catalog().unwrap();
        let names: Vec<_> = catalog.schemas[0]
            .relations
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert!(
            names.contains(&format!("{shop}__orders").as_str()),
            "{names:?}"
        );
        assert!(
            names.contains(&format!("{old}__orders").as_str()),
            "{names:?}"
        );
        assert!(names.contains(&rates), "{names:?}");
    }

    #[test]
    fn agent_files_import_spreadsheets_without_a_path_taking_function() {
        let file =
            crate::db::data_file::DataFile::picked(std::path::Path::new(&fixture("facturas.xlsx")))
                .unwrap();
        let (db, _) =
            Connection::open_agent_files(std::slice::from_ref(&file), Some(""), 30).unwrap();
        let result = db
            .query(
                &format!(
                    "SELECT importe, fecha FROM {} ORDER BY numero",
                    file.relation
                ),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("1250.5"));
        assert_eq!(result.rows[0].get(1), Some("2026-01-03"));
        assert_eq!(result.rows[2].get(0), None);
    }

    #[test]
    fn a_spreadsheet_reads_by_its_header_with_numbers_as_numbers() {
        let connection = memory("");
        let result = connection
            .query(
                &format!("SELECT * FROM read_xlsx('{}')", fixture("facturas.xlsx")),
                Fetch::default(),
            )
            .unwrap();
        let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["numero", "cliente", "importe", "fecha", "pagada"]);
        assert_eq!(result.columns[2].data_type.as_deref(), Some("double"));
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0].get(2), Some("1250.5"));
        assert_eq!(result.rows[0].get(3), Some("2026-01-03"));
        assert_eq!(result.rows[2].get(2), None);

        let february = connection
            .alongside()
            .unwrap()
            .query(
                &format!(
                    "SELECT numero FROM read_xlsx('{}', sheet := 'Febrero')",
                    fixture("facturas.xlsx")
                ),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(cells(&february), [[Some("F-010")]]);
    }

    #[test]
    fn a_spreadsheets_header_repeated_in_another_case_reads_as_another_column() {
        let result = memory("")
            .query(
                &format!("SELECT * FROM read_xlsx('{}')", fixture("encabezados.xlsx")),
                Fetch::default(),
            )
            .unwrap();
        let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Nombre", "nombre_2", "NOMBRE_3", "nombre_2_2"]);
    }

    #[test]
    fn nested_and_exact_types_render_as_duckdb_prints_them() {
        let result = memory("")
            .query(
                "SELECT [1, NULL] AS list, 12.50::DECIMAL(5,2) AS money, NULL AS nothing,
                        TIMESTAMP '2026-01-03 10:04:05' AS moment, DATE '2026-01-03' AS day,
                        {'at': TIMESTAMPTZ '2026-01-03 10:04:05+02'} AS zoned,
                        true AS yes, [false, NULL] AS answers",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(result.columns[1].data_type.as_deref(), Some("decimal(5,2)"));
        assert_eq!(result.columns[6].data_type.as_deref(), Some("boolean"));
        assert_eq!(result.columns[7].data_type.as_deref(), Some("boolean[]"));
        assert_eq!(
            cells(&result),
            [[
                Some("[1, NULL]"),
                Some("12.50"),
                None,
                Some("2026-01-03 10:04:05"),
                Some("2026-01-03"),
                Some("{at: 2026-01-03 08:04:05+00:00}"),
                Some("true"),
                Some("[false, NULL]")
            ]]
        );
    }

    #[test]
    fn every_integer_width_reads_as_a_number() {
        let connection = memory(
            "CREATE TABLE t (a UTINYINT, b USMALLINT, c UINTEGER, d UBIGINT, e HUGEINT,
                             f UHUGEINT);",
        );
        let result = connection
            .query(
                "SELECT 1::UTINYINT, 1::USMALLINT, 1::UINTEGER, 1::UBIGINT, 1::HUGEINT,
                        1::UHUGEINT",
                Fetch::default(),
            )
            .unwrap();
        for column in &result.columns {
            let data_type = column.data_type.as_deref().unwrap();
            assert!(super::super::is_numeric_type(data_type), "{data_type}");
        }
        for column in connection.structure("main", "t").unwrap().columns {
            assert!(
                super::super::is_numeric_type(&column.data_type),
                "{}",
                column.data_type
            );
        }
    }

    #[test]
    fn a_128_bit_integer_reads_exactly_at_either_end() {
        let result = memory("")
            .query(
                "SELECT 340282366920938463463374607431768211455::UHUGEINT AS top,
                        (-170141183460469231731687303715884105728)::HUGEINT AS bottom,
                        [0::UHUGEINT, 340282366920938463463374607431768211455::UHUGEINT] AS listed,
                        '018f1f6e-7c2a-7000-8000-000000000001'::UUID AS id",
                Fetch::default(),
            )
            .unwrap();
        let types: Vec<_> = result
            .columns
            .iter()
            .map(|column| column.data_type.as_deref().unwrap())
            .collect();
        assert_eq!(types, ["uhugeint", "hugeint", "uhugeint[]", "uuid"]);
        assert_eq!(
            cells(&result),
            [[
                Some("340282366920938463463374607431768211455"),
                Some("-170141183460469231731687303715884105728"),
                Some("[0, 340282366920938463463374607431768211455]"),
                Some("018f1f6e-7c2a-7000-8000-000000000001")
            ]]
        );
    }

    #[test]
    fn an_infinite_date_or_timestamp_reads_as_infinity() {
        let result = memory("")
            .query(
                "SELECT DATE 'infinity' AS day, TIMESTAMP '-infinity' AS moment,
                        TIMESTAMPTZ 'infinity' AS zoned, TIMESTAMP_NS '-infinity' AS nanos,
                        TIMESTAMP_MS 'infinity' AS millis, TIMESTAMP_S '-infinity' AS seconds,
                        [DATE '-infinity', DATE '2026-01-03'] AS days,
                        {'at': TIMESTAMPTZ '-infinity'} AS event
                 UNION ALL
                 SELECT DATE '2026-01-03', TIMESTAMP '2026-01-03 10:04:05',
                        TIMESTAMPTZ '2026-01-03 10:04:05+02',
                        TIMESTAMP_NS '2026-01-03 10:04:05.123456789',
                        TIMESTAMP_MS '2026-01-03 10:04:05.123', TIMESTAMP_S '2026-01-03 10:04:05',
                        [], {'at': TIMESTAMPTZ '2026-01-03 10:04:05+02'}",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(
            cells(&result),
            [
                [
                    Some("infinity"),
                    Some("-infinity"),
                    Some("infinity"),
                    Some("-infinity"),
                    Some("infinity"),
                    Some("-infinity"),
                    Some("[-infinity, 2026-01-03]"),
                    Some("{at: -infinity}")
                ],
                [
                    Some("2026-01-03"),
                    Some("2026-01-03 10:04:05"),
                    Some("2026-01-03 08:04:05+00:00"),
                    Some("2026-01-03 10:04:05.123456789"),
                    Some("2026-01-03 10:04:05.123"),
                    Some("2026-01-03 10:04:05"),
                    Some("[]"),
                    Some("{at: 2026-01-03 08:04:05+00:00}")
                ]
            ]
        );
    }

    #[test]
    fn bit_strings_keep_leading_zeroes_after_the_padding() {
        for byte in 0..=u8::MAX {
            let expected = format!("{byte:08b}00000001");
            for padding in 0..=u8::MAX {
                assert_eq!(
                    bits(&[padding, byte, 1]).as_deref(),
                    expected.get(usize::from(padding)..)
                );
            }
        }
        assert_eq!(bits(&[]), None);
        assert_eq!(bits(&[0]).as_deref(), Some(""));
        assert_eq!(bits(&[1]), None);
    }

    #[test]
    fn a_bit_string_reads_as_bits_and_a_bignum_as_a_number() {
        let result = memory("")
            .query(
                "SELECT '101010011'::BIT AS flags, '00000000011'::BIT AS padded,
                        ['1'::BIT, '0'::BIT] AS listed_flags,
                        ('-1' || repeat('0', 50))::BIGNUM AS big, 0::BIGNUM AS zero,
                        (-1)::BIGNUM AS minus_one, (-256)::BIGNUM AS minus_byte,
                        [255::BIGNUM] AS listed_big",
                Fetch::default(),
            )
            .unwrap();
        let types: Vec<_> = result
            .columns
            .iter()
            .map(|column| column.data_type.as_deref().unwrap())
            .collect();
        assert_eq!(
            types,
            [
                "bit", "bit", "bit[]", "bignum", "bignum", "bignum", "bignum", "bignum[]"
            ]
        );
        assert!(super::super::is_numeric_type("bignum"));
        assert!(!super::super::is_numeric_type("bit"));
        assert_eq!(
            cells(&result),
            [[
                Some("101010011"),
                Some("00000000011"),
                Some("[1, 0]"),
                Some("-100000000000000000000000000000000000000000000000000"),
                Some("0"),
                Some("-1"),
                Some("-256"),
                Some("[255]")
            ]]
        );
    }

    #[test]
    fn a_time_with_a_zone_keeps_its_offset() {
        let result = memory("")
            .query(
                "SELECT '12:34:56+05:30'::TIMETZ AS india, '12:34:56.5-08'::TIMETZ AS pacific,
                        '01:02:03+05:30:15'::TIMETZ AS seconds,
                        '00:00:00.000001-15:59:59'::TIMETZ AS widest,
                        '24:00:00+00'::TIMETZ AS midnight, ['12:00:00+01'::TIMETZ] AS listed",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(
            result.columns[0].data_type.as_deref(),
            Some("time with time zone")
        );
        assert_eq!(
            result.columns[5].data_type.as_deref(),
            Some("time with time zone[]")
        );
        assert_eq!(
            cells(&result),
            [[
                Some("12:34:56+05:30"),
                Some("12:34:56.5-08"),
                Some("01:02:03+05:30:15"),
                Some("00:00:00.000001-15:59:59"),
                Some("24:00:00+00"),
                Some("[12:00:00+01]")
            ]]
        );
    }

    #[test]
    fn a_fixed_size_array_is_named_with_its_size() {
        let connection = memory("CREATE TABLE t (a INTEGER[3], b INTEGER[2][1], c VARCHAR[1][]);");
        let result = connection
            .query(
                "SELECT [1, 2, 3]::INTEGER[3] AS a, [[1, 2]]::INTEGER[2][1] AS b,
                        [['x']]::VARCHAR[1][] AS c",
                Fetch::default(),
            )
            .unwrap();
        let types: Vec<_> = result
            .columns
            .iter()
            .map(|column| column.data_type.as_deref().unwrap())
            .collect();
        assert_eq!(types, ["integer[3]", "integer[2][1]", "varchar[1][]"]);
        let structure: Vec<_> = connection
            .structure("main", "t")
            .unwrap()
            .columns
            .into_iter()
            .map(|column| column.data_type)
            .collect();
        assert_eq!(structure, types);
        assert_eq!(
            cells(&result),
            [[Some("[1, 2, 3]"), Some("[[1, 2]]"), Some("[[x]]")]]
        );
    }

    #[test]
    fn a_query_counts_its_rows_and_a_write_counts_what_it_changed() {
        let connection = memory("CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1), (2), (3);");
        let selected = connection
            .query("SELECT a FROM t", Fetch::default())
            .unwrap();
        assert_eq!(selected.rows_affected, Some(3));
        let updated = connection
            .query("UPDATE t SET a = a + 1 WHERE a > 1", Fetch::default())
            .unwrap();
        assert_eq!(updated.rows_affected, Some(2));
        assert!(updated.columns.is_empty());
        let created = connection
            .query("CREATE TABLE u (a INTEGER)", Fetch::default())
            .unwrap();
        assert!(created.columns.is_empty());
        let counted = connection
            .query("SELECT count(*) AS \"Count\" FROM t", Fetch::default())
            .unwrap();
        assert_eq!(cells(&counted), [[Some("3")]]);
    }

    #[test]
    fn a_command_is_told_from_a_query_by_its_statement_not_its_column() {
        let connection = memory("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1);");
        let inserted = connection
            .query(
                "WITH s AS (SELECT 2 AS id) INSERT INTO t SELECT * FROM s",
                Fetch::default(),
            )
            .unwrap();
        assert!(inserted.columns.is_empty(), "{inserted:?}");
        assert_eq!(inserted.rows_affected, Some(1));
        let by_name = connection
            .query("INSERT INTO t BY NAME SELECT 3 AS id", Fetch::default())
            .unwrap();
        assert!(by_name.columns.is_empty(), "{by_name:?}");
        assert_eq!(by_name.rows_affected, Some(1));
        let checkpoint = connection.query("CHECKPOINT", Fetch::default()).unwrap();
        assert!(checkpoint.columns.is_empty(), "{checkpoint:?}");

        let tabled = connection
            .query(
                "CREATE TABLE c AS SELECT 42::BIGINT AS \"Count\"; TABLE c",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(cells(&tabled), [[Some("42")]]);
        let counted = connection
            .query(
                "INSERT INTO t BY NAME SELECT 4 AS id; SELECT count(*) AS \"Count\" FROM t",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(cells(&counted), [[Some("4")]]);
    }

    #[test]
    fn a_multi_statement_selection_keeps_the_last_result() {
        let result = memory("")
            .query("SELECT 1; SELECT 2, 3", Fetch::default())
            .unwrap();
        assert_eq!(cells(&result), [[Some("2"), Some("3")]]);
    }

    #[test]
    fn a_row_limit_keeps_the_first_rows_and_counts_the_rest() {
        let connection = memory("");
        let kept = |reads_only| {
            connection
                .query(
                    "SELECT * FROM range(5000) ORDER BY 1",
                    Fetch {
                        limit: Some(2),
                        reads_only,
                        ..Fetch::default()
                    },
                )
                .unwrap()
        };
        let counted = kept(false);
        assert_eq!(cells(&counted), [[Some("0")], [Some("1")]]);
        assert_eq!(counted.capped_from, Some(5000));
        let stopped = kept(true);
        assert_eq!(cells(&stopped), [[Some("0")], [Some("1")]]);
        assert_eq!(stopped.stopped, Some(Stopped::AtLimit));
        assert_eq!(stopped.capped_from, None);
    }

    #[test]
    fn a_bracketed_batch_that_fails_part_way_rolls_back_and_says_so() {
        let connection = memory("CREATE TABLE t (id INTEGER PRIMARY KEY);");
        let error = connection
            .query(
                "BEGIN; INSERT INTO t VALUES (1); INSERT INTO nosuch VALUES (1); COMMIT;",
                Fetch::default(),
            )
            .unwrap_err();
        assert!(error.message.contains("nosuch"), "{error:?}");
        assert!(error.message.contains("rolled back"), "{error:?}");
        assert_eq!(count(&connection), "0");
        connection
            .query("BEGIN; INSERT INTO t VALUES (1); COMMIT;", Fetch::default())
            .expect("the next batch opens its own transaction");
    }

    #[test]
    fn a_batch_that_committed_before_it_failed_has_no_transaction_to_report() {
        let connection = memory("CREATE TABLE t (id INTEGER PRIMARY KEY);");
        let error = connection
            .query(
                "BEGIN; INSERT INTO t VALUES (1); COMMIT; SELECT * FROM nosuch;",
                Fetch::default(),
            )
            .unwrap_err();
        assert!(error.message.contains("nosuch"), "{error:?}");
        assert!(!error.message.contains("still open"), "{error:?}");
        assert!(!error.message.contains("rolled back"), "{error:?}");
        assert_eq!(count(&connection), "1");
    }

    #[test]
    fn a_cancelled_bracketed_batch_reads_as_a_cancel() {
        let connection = memory("CREATE TABLE t (id BIGINT);");
        let stopper = connection.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stopper.cancel().unwrap();
        });
        let error = connection
            .query(
                "BEGIN; INSERT INTO t SELECT a.range FROM range(1000000000000) a, range(1000) b; \
                 COMMIT;",
                Fetch::default(),
            )
            .unwrap_err();
        thread.join().unwrap();
        assert!(error.message.contains("rolled back"), "{error:?}");
        assert!(
            super::super::is_cancel(crate::db::Target::built_in(Engine::DuckDb), &error),
            "{error:?}"
        );
    }

    #[test]
    fn a_transaction_the_user_opened_survives_their_next_typo() {
        let connection = memory("CREATE TABLE t (id INTEGER PRIMARY KEY);");
        connection
            .query("BEGIN; INSERT INTO t VALUES (1)", Fetch::default())
            .unwrap();
        connection
            .query("SELEC 1", Fetch::default())
            .expect_err("a typo");
        connection.query("COMMIT", Fetch::default()).unwrap();
        assert_eq!(count(&connection), "1");
    }

    #[test]
    fn a_cancel_inside_the_users_transaction_aborts_it() {
        let connection = memory("CREATE TABLE t (id INTEGER);");
        connection
            .query("BEGIN; INSERT INTO t VALUES (1)", Fetch::default())
            .unwrap();
        let stopper = connection.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stopper.cancel().unwrap();
        });
        let error = connection.query(RUNAWAY, Fetch::default()).unwrap_err();
        thread.join().unwrap();
        assert!(
            super::super::is_cancel(crate::db::Target::built_in(Engine::DuckDb), &error),
            "{error:?}"
        );
        let refused = connection
            .query("SELECT 1", Fetch::default())
            .expect_err("an aborted transaction refuses everything but a ROLLBACK");
        assert!(refused.message.contains("aborted"), "{refused:?}");
        connection.query("ROLLBACK", Fetch::default()).unwrap();
        assert_eq!(count(&connection), "0");
    }

    const RUNAWAY: &str = "SELECT count(*) FROM range(1000000000000) a, range(1000) b";

    #[test]
    fn a_cancel_from_another_thread_stops_a_statement_and_leaves_the_connection_usable() {
        let connection = memory("");
        let stopper = connection.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stopper.cancel().unwrap();
        });
        let error = connection.query(RUNAWAY, Fetch::default()).unwrap_err();
        thread.join().unwrap();
        assert_eq!(error.message, INTERRUPTED);
        let after = connection.query("SELECT 7", Fetch::default()).unwrap();
        assert_eq!(cells(&after), [[Some("7")]]);
    }

    #[test]
    fn a_schema_graph_reads_the_seeds_keys_back() {
        use crate::db::graph::seed;

        let graph = seeded()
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
            "decimal(18,2)"
        );
        assert!(seed::column(&graph, "contacts", "email").unique);
        assert!(
            seeded()
                .schema_graph(&["analytics".into()])
                .expect("the graph should read")
                .keys
                .is_empty()
        );
    }

    /// Two schemas with a table, an index and a key named alike: each table's
    /// unique index stays its own, and each key resolves inside its schema.
    #[test]
    fn a_graph_of_two_schemas_keeps_their_like_named_tables_apart() {
        let graph = memory(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT);
             CREATE UNIQUE INDEX t_key ON t (a);
             CREATE TABLE c (t_id INT REFERENCES t (id));
             CREATE SCHEMA other;
             CREATE TABLE other.t (id INT PRIMARY KEY, a INT, b INT);
             CREATE UNIQUE INDEX t_key ON other.t (b);
             CREATE TABLE other.c (t_id INT REFERENCES other.t (id));",
        )
        .schema_graph(&["main".into(), "other".into()])
        .expect("the graph should read");
        let at = |schema: &str, name: &str| {
            (graph.tables.iter())
                .position(|t| t.schema.as_ref() == schema && t.name.as_ref() == name)
                .unwrap() as u32
        };
        let unique = |schema, column| {
            let table = &graph.tables[at(schema, "t") as usize];
            table
                .columns
                .iter()
                .find(|c| c.name.as_ref() == column)
                .unwrap()
                .unique
        };
        assert!(unique("main", "a") && !unique("main", "b"));
        assert!(unique("other", "b") && !unique("other", "a"));
        for schema in ["main", "other"] {
            let key = (graph.keys.iter())
                .find(|key| key.table == at(schema, "c"))
                .unwrap();
            assert_eq!(
                key.referenced,
                crate::db::KeyTarget::Table {
                    table: at(schema, "t"),
                    columns: vec![0]
                }
            );
        }
    }

    #[test]
    fn an_index_over_an_expression_or_two_columns_makes_no_column_unique() {
        use crate::db::graph::seed;

        let graph = memory(
            "CREATE TABLE t (a INT, b INT, c TEXT);
             CREATE UNIQUE INDEX t_a ON t (a);
             CREATE UNIQUE INDEX t_ab ON t (a, b);
             CREATE UNIQUE INDEX t_lowered ON t (lower(c));
             CREATE TABLE q (\"account code\" INT, \"say \"\"hi\"\"\" INT, d INT, e INT);
             CREATE UNIQUE INDEX q_code ON q (\"account code\");
             CREATE UNIQUE INDEX q_hi ON q (\"say \"\"hi\"\"\");
             CREATE UNIQUE INDEX q_d ON q (D);
             CREATE UNIQUE INDEX q_glued ON q (\"d\" || \"e\");",
        )
        .schema_graph(&["main".into()])
        .expect("the graph should read");
        assert!(seed::column(&graph, "t", "a").unique);
        assert!(!seed::column(&graph, "t", "b").unique);
        assert!(!seed::column(&graph, "t", "c").unique);
        assert!(seed::column(&graph, "q", "account code").unique);
        assert!(seed::column(&graph, "q", "say \"hi\"").unique);
        assert!(seed::column(&graph, "q", "d").unique);
        assert!(!seed::column(&graph, "q", "e").unique);
    }

    #[test]
    fn a_cancel_on_its_own_connection_stops_a_catalog_statement() {
        // A catalog read of a handful of tables is too quick to catch, and
        // `schema_graph` is nothing but three `internal_query` calls.
        let side = memory("")
            .alongside()
            .expect("a side connection should open");
        let canceller = side.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            canceller.cancel().unwrap();
        });
        let error = side.internal_query(RUNAWAY).unwrap_err();
        assert_eq!(error.message, INTERRUPTED);
    }

    #[test]
    fn a_statement_timeout_stops_a_runaway_on_its_own() {
        let connection = Connection::open(IN_MEMORY, 1).unwrap();
        let started = Instant::now();
        let error = connection.query(RUNAWAY, Fetch::default()).unwrap_err();
        assert_eq!(error.message, INTERRUPTED);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// `pg_sleep` stays on the built-in list, so an agent's call to it runs
    /// unasked: DuckDB defines it as a macro over `sleep_ms`, which checks for
    /// an interrupt every 100 ms (`ThreadUtil::SleepMs`), so the statement
    /// timeout ends it as it ends any other runaway. It writes nothing and
    /// holds the agent's connection no longer than the timeout allows.
    #[test]
    fn a_statement_timeout_stops_pg_sleep() {
        assert!(
            include_str!("functions/duckdb.txt")
                .lines()
                .any(|name| name == "pg_sleep")
        );
        let connection = Connection::open(IN_MEMORY, 1).unwrap();
        let started = Instant::now();
        let error = connection
            .query("SELECT pg_sleep(60)", Fetch::default())
            .unwrap_err();
        assert_eq!(error.message, INTERRUPTED);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// An apply whose limit ran out while another statement held the
    /// connection sends nothing, and its interrupt stops nothing of the
    /// statement it waited behind.
    #[test]
    fn an_apply_that_timed_out_waiting_for_the_connection_sends_nothing() {
        use crate::db::{ApplyOutcome, ApplyStage, StepKind, VerifiedStep};

        let connection = Connection::open(IN_MEMORY, 1).unwrap();
        connection
            .query("CREATE TABLE t (id INTEGER)", Fetch::default())
            .unwrap();
        let insert = "INSERT INTO \"main\".\"t\" (\"id\") VALUES ('1')";
        let steps = [VerifiedStep {
            sql: crate::sql::generated_writes(Engine::DuckDb, insert)
                .and_then(|mut statements| statements.pop())
                .expect("the gate admits the insert"),
            kind: StepKind::Insert,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        }];
        let held = lock(&connection.connection).unwrap();
        let applying = connection.clone();
        let apply = std::thread::spawn(move || applying.apply_verified(&steps, &|| true, None));
        std::thread::sleep(Duration::from_millis(1500));
        let other = run(&held, "SELECT 1 AS still_running", Fetch::default());
        drop(held);

        assert!(other.is_ok(), "{other:?}");
        assert_eq!(
            apply.join().unwrap(),
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: timed_out(),
            }
        );
        assert_eq!(count(&connection), "0");
    }

    #[test]
    fn a_connection_alongside_shares_the_database_and_its_cancel_spares_the_other() {
        let connection = memory("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1);");
        let beside = connection.alongside().unwrap();
        assert_eq!(count(&beside), "1");
        let stopper = beside.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stopper.cancel().unwrap();
        });
        let error = beside.query(RUNAWAY, Fetch::default()).unwrap_err();
        thread.join().unwrap();
        assert_eq!(error.message, INTERRUPTED);
        assert_eq!(count(&connection), "1");
    }

    #[test]
    fn an_enum_columns_values_read_back_in_their_own_case_and_a_list_of_them_offers_none() {
        let connection = memory(
            "CREATE TYPE mood AS ENUM ('Sad', 'it''s ok', 'a, b');
             CREATE TABLE feelings (id INTEGER, named mood, inline ENUM('X', 'y'),
                                    many mood[], note VARCHAR);",
        );
        let structure = connection.structure("main", "feelings").unwrap();
        let choices: Vec<_> = structure
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.choices.clone()))
            .collect();
        assert_eq!(
            choices,
            [
                ("id", vec![]),
                ("named", vec!["Sad".into(), "it's ok".into(), "a, b".into()]),
                ("inline", vec!["X".into(), "y".into()]),
                ("many", vec![]),
                ("note", vec![]),
            ]
        );
    }

    #[test]
    fn the_catalog_and_a_tables_structure_read_back() {
        let connection = memory(
            "CREATE TABLE clientes (id INTEGER PRIMARY KEY, nombre VARCHAR NOT NULL DEFAULT 'x');
             CREATE TABLE facturas (id INTEGER PRIMARY KEY,
                                    cliente INTEGER REFERENCES clientes(id));
             CREATE INDEX facturas_cliente ON facturas (cliente);
             CREATE UNIQUE INDEX facturas_par ON facturas (cliente, coalesce(id, 0));
             CREATE VIEW v AS SELECT id FROM clientes;
             COMMENT ON COLUMN clientes.nombre IS 'Nombre completo';
             COMMENT ON TABLE clientes IS 'Quien compra';
             COMMENT ON VIEW v IS 'Sólo los ids';",
        );
        let catalog = connection.catalog().unwrap();
        let main = &catalog.schemas[0];
        assert_eq!(main.name, "main");
        let names: Vec<&str> = main.relations.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["clientes", "facturas", "v"]);
        let comments: Vec<_> = main
            .relations
            .iter()
            .map(|r| r.comment.as_deref())
            .collect();
        assert_eq!(comments, [Some("Quien compra"), None, Some("Sólo los ids")]);

        let clientes = connection.structure("main", "clientes").unwrap();
        let columns: Vec<_> = clientes
            .columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.nullable,
                    column.default.as_deref(),
                    column.comment.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            columns,
            [
                ("id", false, None, None),
                ("nombre", false, Some("'x'"), Some("Nombre completo"))
            ]
        );

        let facturas = connection.structure("main", "facturas").unwrap();
        assert_eq!(facturas.primary_key(), ["id"]);
        assert_eq!(facturas.foreign_keys[0].referenced_table, "clientes");
        let kinds: Vec<_> = facturas
            .indexes
            .iter()
            .map(|index| (index.name.as_str(), index.kind, index.columns.clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                (
                    "facturas_cliente",
                    IndexKind::Plain,
                    vec!["cliente".to_string()]
                ),
                (
                    "facturas_par",
                    IndexKind::Unique,
                    vec!["cliente".into(), "(COALESCE(id, 0))".into()]
                ),
            ]
        );
        let references = connection.references("main", "clientes").unwrap();
        assert_eq!(references[0].table, "facturas");

        let ddl = connection.ddl("main", "facturas").unwrap();
        assert!(ddl.starts_with("CREATE TABLE facturas"), "{ddl}");
        assert!(ddl.contains("CREATE INDEX facturas_cliente"), "{ddl}");
    }

    #[test]
    fn creating_a_database_never_overwrites_a_file_or_recovers_another_databases_log() {
        let dir = tempfile::tempdir().unwrap();
        let chosen = dir.path().join("my sales");
        let file = chosen.with_extension("duckdb");
        for suffix in [".wal", ".wal.checkpoint", ".wal.recovery"] {
            let log = dir.path().join(format!("my sales.duckdb{suffix}"));
            assert!(
                super::create_file(log.clone())
                    .unwrap_err()
                    .contains("reserved")
            );
            std::fs::write(&log, b"recover me").unwrap();
            assert!(
                super::create_file(chosen.clone())
                    .unwrap_err()
                    .contains(suffix)
            );
            assert!(!file.exists());
            assert_eq!(std::fs::read(&log).unwrap(), b"recover me");
            std::fs::remove_file(log).unwrap();
        }
        std::fs::write(&file, b"already here").unwrap();
        assert!(
            super::create_file(chosen)
                .unwrap_err()
                .contains("already exists")
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"already here");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        let other = dir.path().join("memory.db");
        let path = super::create_file(other.clone()).unwrap();
        assert_eq!(std::path::Path::new(&path), other);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                other.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let db = Connection::open(&path, 0).unwrap();
        assert_eq!(db.current_database(), "memory");
        assert!(!super::super::ConnectionConfig::duckdb(path, 0).is_temporary_catalog("memory"));
    }

    #[test]
    #[cfg(unix)]
    fn a_question_mark_in_a_duckdb_path_moves_the_log_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("sales.wal?old.db");
        std::os::unix::fs::symlink("missing", &log).unwrap();
        let path = dir.path().join("sales?old.db");
        assert!(
            super::create_file(path.clone())
                .unwrap_err()
                .contains(".wal")
        );
        assert!(!path.exists());
        assert!(log.is_symlink());
        let parent = dir.path().join("folder?old");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("sales.duckdb");
        assert!(
            super::create_file(path.clone())
                .unwrap_err()
                .contains("folder")
        );
        assert!(!path.exists());
        let link = dir.path().join("alias");
        std::os::unix::fs::symlink(&parent, &link).unwrap();
        assert!(
            super::create_file(link.join("sales.duckdb"))
                .unwrap_err()
                .contains("folder")
        );
        assert!(!path.exists());
    }

    #[test]
    fn opening_a_path_that_is_not_there_names_it_and_creates_nothing() {
        let path = std::env::temp_dir().join("dbdelve-duckdb-missing.duckdb");
        let _ = std::fs::remove_file(&path);
        let error = Connection::open(path.to_str().unwrap(), 0)
            .err()
            .expect("a missing file is an error");
        assert!(error.message.contains("No database file at"), "{error:?}");
        assert!(!path.exists());
    }

    #[test]
    fn a_url_names_a_file_or_nothing_for_memory() {
        assert_eq!(
            path_from_url("duckdb:///tmp/a%20b.duckdb").unwrap(),
            "/tmp/a b.duckdb"
        );
        assert_eq!(path_from_url("duckdb:").unwrap(), IN_MEMORY);
        assert_eq!(path_from_url("duckdb://").unwrap(), IN_MEMORY);
        assert_eq!(
            path_from_url("duckdb:///C:/data/app.duckdb").unwrap(),
            "C:/data/app.duckdb"
        );
        assert!(path_from_url("duckdb:///tmp/%zz.duckdb").is_err());
    }

    #[test]
    fn an_insert_dbdelve_writes_passes_its_gate_and_runs() {
        let connection = memory("CREATE TABLE t (id INTEGER PRIMARY KEY, name VARCHAR);");
        let statement = crate::sql::insert_row(
            Engine::DuckDb,
            "main",
            "t",
            &[("id", Some("1")), ("name", Some("o'hara"))],
            &[],
        )
        .unwrap();
        assert!(crate::sql::is_generated_write_on(
            Engine::DuckDb,
            &statement
        ));
        let inserted = connection.query(&statement, Fetch::default()).unwrap();
        assert_eq!(inserted.rows_affected, Some(1));
        let read = connection
            .query("SELECT name FROM t", Fetch::default())
            .unwrap();
        assert_eq!(cells(&read), [[Some("o'hara")]]);
    }

    #[test]
    fn a_filter_dbdelve_writes_matches_a_wildcard_as_itself() {
        use crate::filter::{Operator, filter_predicate};
        let connection =
            memory("CREATE TABLE t (name VARCHAR); INSERT INTO t VALUES ('50%'), ('500');");
        for (operator, value) in [
            (Operator::Contains, "0%"),
            (Operator::StartsWith, "50%"),
            (Operator::EndsWith, "0%"),
            (Operator::Regex, "%$"),
        ] {
            let predicate =
                filter_predicate(Engine::DuckDb, "name", Some("varchar"), operator, value).unwrap();
            let sql = format!("SELECT name FROM t WHERE {predicate}");
            assert!(
                crate::sql::is_generated_select(Engine::DuckDb, &sql),
                "{sql}"
            );
            let read = connection.query(&sql, Fetch::default()).unwrap();
            assert_eq!(cells(&read), [[Some("50%")]], "{sql}");
        }
    }

    #[test]
    fn a_text_filter_matches_a_column_that_is_not_text() {
        use crate::filter::{Operator, filter_predicate};
        let connection = memory(
            "CREATE TABLE t (day DATE, n INTEGER);
             INSERT INTO t VALUES ('2024-03-01', 2024), ('2025-01-01', 7);",
        );
        for (column, data_type, operator, value) in [
            ("day", "date", Operator::Contains, "2024"),
            ("day", "date", Operator::StartsWith, "2024-"),
            ("day", "date", Operator::EndsWith, "03-01"),
            ("n", "integer", Operator::Contains, "02"),
            ("n", "integer", Operator::NotContains, "7"),
            ("day", "date", Operator::Regex, "^2024"),
        ] {
            let predicate =
                filter_predicate(Engine::DuckDb, column, Some(data_type), operator, value).unwrap();
            let sql = format!("SELECT n FROM t WHERE {predicate}");
            assert!(
                crate::sql::is_generated_select(Engine::DuckDb, &sql),
                "{sql}"
            );
            let read = connection.query(&sql, Fetch::default()).unwrap();
            assert_eq!(cells(&read), [[Some("2024")]], "{sql}");
        }
    }

    #[test]
    fn an_import_asked_to_skip_duplicates_runs_into_a_table_with_no_key() {
        use crate::import_rows::{Format, OnDuplicate, Options, Plan, TargetColumn, prepare};
        let connection = memory("CREATE TABLE t AS SELECT 1 AS id, 'a' AS name;");
        let structure = connection.structure("main", "t").unwrap();
        let targets = TargetColumn::from_structure(&structure, Engine::DuckDb);
        let bytes = b"id,name\n2,b\n";
        let mut options = Options::detected(Format::Csv, bytes);
        options.on_duplicate = OnDuplicate::Skip;
        let checked = prepare(bytes, &options, &targets, None, Engine::DuckDb)
            .unwrap()
            .checked;
        let plan = Plan::new(
            Engine::DuckDb,
            "main".into(),
            "t".into(),
            checked,
            &options,
            Engine::DuckDb.skips_duplicates_into(&structure),
        );
        connection
            .query(&plan.statement(0).unwrap(), Fetch::default())
            .unwrap();
        assert_eq!(count(&connection), "2");

        connection
            .query(
                "CREATE TABLE keyed (id INTEGER); CREATE UNIQUE INDEX keyed_id ON keyed (id);",
                Fetch::default(),
            )
            .unwrap();
        let keyed = connection.structure("main", "keyed").unwrap();
        assert!(Engine::DuckDb.skips_duplicates_into(&keyed));
    }

    // The million events measure grid paging. These tests need the schema
    // and representative rows, and conformance has its own unbounded reads.
    fn test_seed() -> String {
        std::fs::read_to_string(fixture("001-dbdelve-demo.sql"))
            .expect("the dev seed")
            .replace("range(1, 1000001)", "range(1, 101)")
    }

    fn seeded() -> Connection {
        memory(&test_seed())
    }

    fn edit_of(connection: &Connection, sql: &str) -> Option<super::super::EditTarget> {
        connection.query(sql, Fetch::default()).unwrap().edit
    }

    fn named(columns: &[Option<&str>]) -> Vec<Option<String>> {
        columns
            .iter()
            .map(|column| column.map(String::from))
            .collect()
    }

    #[test]
    fn a_wide_preview_stops_at_the_sample_even_when_all_cells_are_null() {
        let result = memory("")
            .query(
                "SELECT NULL, NULL FROM range(3)",
                Fetch {
                    preview: Some(crate::db::PreviewBudget {
                        columns: 1,
                        sample_rows: 1,
                        bytes: 1024,
                    }),
                    reads_only: true,
                    skip_edit_target: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(result.columns.len(), 2);
        assert_eq!(result.rows.len(), 1);
        assert!(matches!(result.stopped, Some(Stopped::AtLimit)));
    }

    #[test]
    fn a_tables_preview_and_a_typed_select_of_it_are_editable_by_its_primary_key() {
        let connection = seeded();
        let preview = crate::explorer::preview_sql(
            Engine::DuckDb,
            "main",
            "accounts",
            "\"plan\" = 'team'",
            Some(1000),
            2000,
        );
        let agent = connection
            .query(
                &preview,
                Fetch {
                    skip_edit_target: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(agent.edit.is_none());
        let every = named(&[
            Some("id"),
            Some("external_id"),
            Some("name"),
            Some("email"),
            Some("plan"),
            Some("balance"),
            Some("active"),
            Some("tags"),
            Some("metadata"),
            Some("created_at"),
        ]);
        for sql in [
            preview.as_str(),
            "SELECT * FROM accounts",
            "select * from Main.ACCOUNTS order by name desc limit 5",
            "SELECT a.* FROM memory.main.accounts AS a WHERE a.balance > 0",
            "FROM accounts",
        ] {
            let edit = edit_of(&connection, sql).unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(
                (edit.schema.as_str(), edit.table.as_str()),
                ("main", "accounts")
            );
            assert_eq!(edit.columns, every, "{sql}");
            assert_eq!(edit.keys, [0], "{sql}");
        }

        let edit = edit_of(
            &connection,
            "SELECT name, a.ID AS ident, upper(name) AS shout, \"active\" FROM accounts a",
        )
        .unwrap();
        assert_eq!(
            edit.columns,
            named(&[Some("name"), Some("id"), None, Some("active")])
        );
        assert_eq!(edit.keys, [1]);

        let edit = edit_of(&connection, "SELECT * FROM analytics.account_scores").unwrap();
        assert_eq!(
            (edit.schema.as_str(), edit.table.as_str()),
            ("analytics", "account_scores")
        );
        assert_eq!(edit.keys, [0]);
    }

    #[test]
    fn a_result_that_is_not_one_keyed_tables_rows_is_not_editable() {
        let connection = seeded();
        connection
            .query(
                "CREATE TABLE twin (id INTEGER PRIMARY KEY)",
                Fetch::default(),
            )
            .unwrap();
        for sql in [
            "SELECT name FROM accounts",
            "SELECT * FROM account_overview",
            "SELECT a.id, b.id FROM accounts a JOIN twin b ON a.id = b.id",
            "SELECT * FROM accounts, twin",
            "SELECT id, count(*) FROM accounts GROUP BY id",
            "SELECT DISTINCT id, name FROM accounts",
            "WITH a AS (SELECT * FROM accounts) SELECT * FROM a",
            "SELECT * FROM (SELECT * FROM accounts)",
            "SELECT * FROM accounts UNION ALL SELECT * FROM accounts",
            "SELECT id, id FROM accounts",
            "SELECT * FROM accounts AS a (ident)",
            "SELECT * EXCLUDE (email) FROM accounts",
            "SELECT * FROM range(3)",
            "SELECT id + 0 AS id FROM accounts",
            "SELECT id FROM accounts QUALIFY row_number() OVER () = 1",
            "INSERT INTO twin VALUES (1) RETURNING *",
        ] {
            assert_eq!(edit_of(&connection, sql), None, "{sql}");
        }
    }

    #[test]
    fn a_table_without_a_primary_key_is_matched_by_every_column_or_read_only_with_a_reason() {
        use crate::db::RowMatch;
        let connection = seeded();
        connection
            .query(
                "CREATE TABLE mixed (note VARCHAR, photo BLOB);
                 CREATE TABLE computed (a INTEGER, b INTEGER GENERATED ALWAYS AS (a + 1) VIRTUAL);",
                Fetch::default(),
            )
            .unwrap();
        // Made by CREATE TABLE AS, so with no constraint of any kind, and a
        // table whose only key is a unique index: neither names a row.
        for (sql, keys, table) in [
            ("SELECT * FROM tally", vec![0, 1], "tally"),
            ("SELECT * FROM contacts", vec![0, 1], "contacts"),
            (
                "SELECT display_name, email FROM contacts",
                vec![1, 0],
                "contacts",
            ),
        ] {
            let edit = edit_of(&connection, sql).unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(edit.table, table, "{sql}");
            assert_eq!(edit.keys, keys, "{sql}");
            assert_eq!(
                edit.row_match,
                RowMatch::EveryColumn { fixed: vec![] },
                "{sql}"
            );
        }
        let computed = edit_of(&connection, "SELECT * FROM computed").expect("a generated column");
        assert_eq!(computed.keys, [0, 1]);
        assert_eq!(computed.row_match, RowMatch::EveryColumn { fixed: vec![1] });

        let reason = |sql: &str| {
            let read = connection.query(sql, Fetch::default()).unwrap();
            assert!(read.edit.is_none(), "{sql}");
            read.read_only_reason
        };
        let refused = |column: &str| {
            Some(format!(
                "A table without a primary key is edited by matching every column, \
                 and {column} cannot be matched by its value."
            ))
        };
        assert_eq!(reason("SELECT * FROM mixed"), refused("photo (blob)"));
        assert_eq!(reason("SELECT note FROM mixed"), refused("photo (blob)"));
        // A column the result leaves out would be left out of the WHERE.
        assert_eq!(
            reason("SELECT n FROM tally"),
            Some(
                "A table without a primary key is edited by matching every column, \
                 and label is not in the result."
                    .to_string()
            )
        );
        // Computed beside real columns, and a self-join, are no table's rows.
        assert_eq!(reason("SELECT *, 1 AS one FROM tally"), None);
        assert_eq!(reason("SELECT n, n, label FROM tally"), None);
        assert_eq!(reason("SELECT * FROM account_overview"), None);

        let keyed = connection
            .query("SELECT * FROM accounts", Fetch::default())
            .unwrap();
        assert_eq!(keyed.edit.expect("keyed").row_match, RowMatch::Key);
        assert_eq!(keyed.read_only_reason, None);
    }

    #[test]
    fn a_table_a_temporary_one_shadows_is_not_editable() {
        let connection = memory(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a VARCHAR);
             CREATE TEMP TABLE t (id INTEGER PRIMARY KEY, a VARCHAR);",
        );
        assert_eq!(edit_of(&connection, "SELECT * FROM t"), None);
        assert_eq!(edit_of(&connection, "SELECT * FROM main.t"), None);
    }

    #[test]
    fn an_edit_dbdelve_writes_on_a_traced_row_passes_its_gates_and_lands() {
        use crate::result_grid::{NewValue, PendingRow};
        let connection = seeded();
        let preview =
            crate::explorer::preview_sql(Engine::DuckDb, "main", "accounts", "", Some(1000), 0);
        let read = connection.query(&preview, Fetch::default()).unwrap();
        let edit = read.edit.clone().expect("accounts has a primary key");
        let types: Vec<(String, String)> = read
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.data_type.clone().unwrap()))
            .collect();
        let key = |row: usize| {
            let name = edit.columns[edit.keys[0]].clone().unwrap();
            let value = read.rows[row].get(edit.keys[0]).unwrap().to_string();
            (name, value)
        };
        let (first, second) = (key(0), key(1));

        let batch = crate::sql::update_batch(
            Engine::DuckDb,
            &[
                PendingRow {
                    schema: edit.schema.clone(),
                    table: edit.table.clone(),
                    sets: vec![
                        ("name".into(), NewValue::Value("o'hara".into())),
                        ("active".into(), NewValue::Value("false".into())),
                        ("balance".into(), NewValue::Value("12.34".into())),
                        ("email".into(), NewValue::Null),
                    ],
                    keys: vec![first.clone()],
                    types: types.clone(),
                    held: Vec::new(),
                    ..Default::default()
                },
                PendingRow {
                    schema: edit.schema.clone(),
                    table: edit.table.clone(),
                    sets: vec![("name".into(), NewValue::Value(String::new().into()))],
                    keys: vec![second.clone()],
                    types: types.clone(),
                    held: Vec::new(),
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        assert!(
            crate::sql::is_generated_write_on(Engine::DuckDb, &batch),
            "{batch}"
        );
        connection.query(&batch, Fetch::default()).unwrap();
        let after = connection
            .query(
                &format!(
                    "SELECT name, active, balance, email FROM accounts WHERE id IN ({}, {}) ORDER BY id",
                    first.1, second.1
                ),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(
            cells(&after)[0],
            [Some("o'hara"), Some("false"), Some("12.34"), None]
        );
        assert_eq!(cells(&after)[1][0], Some(""));

        // Nothing references a score, where a referenced account refuses it.
        let scores = connection
            .query("SELECT * FROM analytics.account_scores", Fetch::default())
            .unwrap();
        let edit = scores.edit.expect("account_scores has a primary key");
        let key = scores.rows[0].get(edit.keys[0]).unwrap();
        let delete = crate::sql::delete_row(
            Engine::DuckDb,
            &edit.schema,
            &edit.table,
            &[("account_id", key)],
            &[],
        )
        .unwrap();
        assert!(crate::sql::is_generated_write_on(Engine::DuckDb, &delete));
        assert!(crate::sql::delete_matches_key_on(
            Engine::DuckDb,
            &delete,
            &["account_id"]
        ));
        let deleted = connection.query(&delete, Fetch::default()).unwrap();
        assert_eq!(deleted.rows_affected, Some(1));
    }

    #[test]
    fn a_default_dbdelve_assigns_passes_its_gate_and_lands() {
        use crate::result_grid::NewValue;
        assert!(Engine::DuckDb.assigns_default());
        let connection = memory(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, note VARCHAR DEFAULT 'unset');
             INSERT INTO t VALUES (1, 'set');",
        );
        let statement = crate::sql::update_row(
            Engine::DuckDb,
            "main",
            "t",
            &[("note", NewValue::Default)],
            &[("id", "1")],
            &[],
        )
        .unwrap();
        assert!(crate::sql::is_generated_write_on(
            Engine::DuckDb,
            &statement
        ));
        connection.query(&statement, Fetch::default()).unwrap();
        let read = connection
            .query("SELECT note FROM t", Fetch::default())
            .unwrap();
        assert_eq!(cells(&read), [[Some("unset")]]);
    }

    fn at(connection: &Connection) -> Vec<Option<String>> {
        let result = connection
            .query(
                "SELECT current_database(), current_schema()",
                Fetch::default(),
            )
            .unwrap();
        result.rows[0]
            .iter()
            .map(|cell| cell.map(str::to_string))
            .collect()
    }

    fn on(database: &str, schema: &str) -> Vec<Option<String>> {
        vec![Some(database.into()), Some(schema.into())]
    }

    #[test]
    fn the_engine_reports_a_release_version_so_extensions_install() {
        let connection = memory("");
        let result = connection
            .query(
                "SELECT library_version FROM pragma_version()",
                Fetch::default(),
            )
            .unwrap();
        let version = cells(&result)[0][0].unwrap().to_string();
        assert!(!version.contains("-dev"), "{version}");
    }

    #[test]
    fn the_attached_databases_are_listed_without_duckdbs_own() {
        let connection = memory("ATTACH ':memory:' AS other");
        let databases = connection.databases().unwrap();
        assert_eq!(databases.names, ["memory", "other"]);
        assert_eq!(databases.current.as_deref(), Some("memory"));
        // An attachment belongs to the instance, so a connection cloned from
        // it sees one made on another.
        let beside = connection.alongside().unwrap();
        assert_eq!(beside.databases().unwrap().names, ["memory", "other"]);
    }

    #[test]
    fn a_session_on_another_database_leaves_the_first_where_it_was() {
        let connection = memory("ATTACH ':memory:' AS other");
        let session = connection.on_database("other").unwrap();
        assert_eq!(at(&session), on("other", "main"));
        assert_eq!(at(&connection), on("memory", "main"));
        // The pick is the session's own: a schema picked on the first would
        // otherwise land on the second when it is next applied.
        connection.set_schema(Some("x"));
        session.apply_pick().unwrap();
        assert_eq!(at(&session), on("other", "main"));
        // And the other way: moving the session's pick leaves the first's.
        session.set_database(Some("memory"));
        connection.set_schema(None);
        connection.apply_pick().unwrap();
        assert_eq!(at(&connection), on("memory", "main"));
        // The database it names has to be there.
        assert!(connection.on_database("gone").is_err());
    }

    /// The one cell a statement answers, as text.
    fn cell(result: Result<QueryResult, DbError>) -> Option<String> {
        let result = result.unwrap();
        result.rows[0].get(0).map(str::to_string)
    }

    #[test]
    fn a_bound_run_puts_its_database_and_schema_back_first() {
        let connection =
            memory("ATTACH ':memory:' AS other; CREATE SCHEMA other.s1; CREATE SCHEMA other.s2;");
        let session = connection.on_database("other").unwrap();
        assert_eq!(
            cell(session.query_bound(Some("s1"), "SELECT current_schema()", Fetch::default())),
            Some("s1".into())
        );
        // A statement of the user's moved it away, as a `USE` in a tab would.
        session.query("USE memory", Fetch::default()).unwrap();
        assert_eq!(
            cell(session.query_bound(
                Some("s1"),
                "SELECT current_database() || '.' || current_schema()",
                Fetch::default()
            )),
            Some("other.s1".into())
        );
        assert_eq!(
            cell(session.query_bound(None, "SELECT current_schema()", Fetch::default())),
            Some("main".into()),
            "no schema is where the database starts"
        );
        // Neither run moved the connection it was opened from.
        assert_eq!(at(&connection), on("memory", "main"));
    }

    #[test]
    fn a_bound_run_reaches_a_database_whatever_its_name_holds() {
        let connection = memory(r#"ATTACH ':memory:' AS "odd ""name""""#);
        let session = connection.on_database(r#"odd "name""#).unwrap();
        assert_eq!(
            cell(session.query_bound(None, "SELECT current_database()", Fetch::default())),
            Some(r#"odd "name""#.into())
        );
    }

    #[test]
    fn a_cancel_asked_before_a_bound_statement_holds_its_session_drops_it_unsent() {
        let session = crate::db::Connection::DuckDb(memory("CREATE TABLE t (n INTEGER)"));
        let cancel = crate::db::CancelToken::alongside();
        session.cancel(&cancel).unwrap();
        let error = session
            .query_bound(None, "INSERT INTO t VALUES (1)", &cancel, Fetch::default())
            .unwrap_err();
        assert_eq!(error.message, "Cancelled before it was sent.");
        let rows = session
            .query(
                "SELECT count(*) FROM t",
                &crate::db::CancelToken::default(),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(rows.rows[0].get(0), Some("0"), "nothing was sent");
    }

    /// A COMMIT or ROLLBACK of a bound tab goes without the binding, and a
    /// Cancel asked while it waits for the session stops it all the same.
    #[test]
    fn a_cancel_asked_before_an_unplaced_statement_holds_its_session_drops_it_unsent() {
        let session = crate::db::Connection::DuckDb(memory("CREATE TABLE t (n INTEGER)"));
        let cancel = crate::db::CancelToken::alongside();
        session.cancel(&cancel).unwrap();
        let error = session
            .query_unplaced("INSERT INTO t VALUES (1)", &cancel, Fetch::default())
            .unwrap_err();
        assert_eq!(error.message, "Cancelled before it was sent.");
    }

    #[test]
    fn a_bound_sessions_reads_are_of_its_database_after_a_use_moved_it() {
        let connection = memory(
            "CREATE TABLE t (id INTEGER);
             ATTACH ':memory:' AS other;
             CREATE TABLE other.t (id INTEGER, extra TEXT);
             CREATE TABLE other.u (id INTEGER);
             CREATE SEQUENCE other.counter;",
        );
        let session = connection.on_database("other").unwrap();
        let moved = || session.query("USE memory", Fetch::default()).unwrap();
        let columns = |structure: &Structure| {
            structure
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect::<Vec<_>>()
        };

        moved();
        assert_eq!(
            columns(&session.structure("main", "t").unwrap()),
            ["id", "extra"]
        );
        moved();
        assert!(session.ddl("main", "t").unwrap().contains("extra"));
        moved();
        assert!(session.sequence_ddl("main", "counter").is_ok());
        moved();
        let read = session.catalog().unwrap();
        assert_eq!(read.database.as_deref(), Some("other"));
        assert!(
            read.schemas
                .iter()
                .flat_map(|schema| &schema.relations)
                .any(|relation| relation.name == "u"),
            "`u` is in `other` alone"
        );
        moved();
        let sequences = session.sequences().unwrap();
        assert_eq!(sequences.schemas[0].sequences.len(), 1);

        // The profile's own connection follows the user's `USE`: its
        // catalog is the point of one.
        connection.query("USE other", Fetch::default()).unwrap();
        assert!(connection.ddl("main", "t").unwrap().contains("extra"));
    }

    #[test]
    fn a_bound_run_that_cannot_put_its_schema_back_says_nothing_was_sent() {
        let connection = memory("ATTACH ':memory:' AS other");
        let session = connection.on_database("other").unwrap();
        let error = session
            .query_bound(Some("gone"), "SELECT 1", Fetch::default())
            .unwrap_err();
        assert!(
            error.message.starts_with("The statement was not sent"),
            "{}",
            error.message
        );
        assert_eq!(
            error.position, None,
            "no byte of the user's text is at fault"
        );
    }

    #[test]
    fn a_use_moves_only_the_connection_that_ran_it() {
        let connection = memory("ATTACH ':memory:' AS other; USE other");
        assert_eq!(at(&connection), on("other", "main"));
        assert_eq!(at(&connection.alongside().unwrap()), on("memory", "main"));
        assert_eq!(connection.current_database(), "memory");
        assert_eq!(connection.current_schema(), "main");
    }

    #[test]
    fn the_catalog_names_the_database_a_use_moved_it_to() {
        let connection = memory(
            "CREATE TABLE here (id INTEGER);
             ATTACH ':memory:' AS other;
             USE other;
             CREATE TABLE there (id INTEGER);",
        );
        let catalog = connection.catalog().unwrap();
        assert_eq!(catalog.database.as_deref(), Some("other"));
        assert_eq!(catalog.schemas[0].relations[0].name, "there");
        assert_eq!(connection.current_database(), "memory");
    }

    #[test]
    fn a_picked_database_and_schema_reach_every_connection() {
        let connection = memory(
            "ATTACH ':memory:' AS other;
             CREATE SCHEMA other.s;
             CREATE TABLE other.s.t (id INTEGER PRIMARY KEY);
             INSERT INTO other.s.t VALUES (1), (2);",
        );
        let profile = super::super::Connection::DuckDb(connection.clone());
        profile.set_database(Some("other"));
        profile.apply_schema().unwrap();
        assert_eq!(at(&connection), on("other", "main"));
        assert_eq!(at(&connection.alongside().unwrap()), on("other", "main"));

        profile.set_schema(Some("s"));
        profile.apply_schema().unwrap();
        assert_eq!(at(&connection), on("other", "s"));
        assert_eq!(count(&connection), "2");
        let super::super::Connection::DuckDb(apart) = profile.apart().unwrap() else {
            unreachable!()
        };
        assert_eq!(at(&apart), on("other", "s"));
        let beside = profile
            .query_alongside(
                "SELECT count(*) FROM t",
                &super::super::CancelToken::alongside(),
                Fetch::default(),
                false,
            )
            .unwrap();
        assert_eq!(cells(&beside), [[Some("2")]]);

        // A database picked again leaves the schema picked in the other.
        profile.set_database(None);
        profile.apply_schema().unwrap();
        assert_eq!(at(&connection), on("memory", "main"));
        assert_eq!(at(&connection.alongside().unwrap()), on("memory", "main"));
    }

    #[test]
    fn a_pick_is_not_undone_by_a_rollback_but_waits_out_an_aborted_transaction() {
        let connection = memory("ATTACH ':memory:' AS other");
        connection.query("BEGIN", Fetch::default()).unwrap();
        connection.set_database(Some("other"));
        connection.apply_pick().unwrap();
        connection.query("ROLLBACK", Fetch::default()).unwrap();
        assert_eq!(at(&connection), on("other", "main"));

        connection.query("BEGIN", Fetch::default()).unwrap();
        connection
            .query("SELECT * FROM nowhere", Fetch::default())
            .unwrap_err();
        connection.set_database(None);
        connection.apply_pick().unwrap_err();
    }

    #[test]
    fn a_pick_that_is_no_longer_there_opens_where_nothing_was_picked() {
        let open = || Connection::open(IN_MEMORY, 0).unwrap();
        let gone = open().opened_on(Some("gone".into()), Some("s".into()));
        assert!(gone.unpicked().unwrap().database);
        assert!(
            gone.unpicked().unwrap().message.contains("gone"),
            "{:?}",
            gone.unpicked()
        );
        assert_eq!(at(&gone), on("memory", "main"));
        assert_eq!(at(&gone.alongside().unwrap()), on("memory", "main"));

        let schema = open().opened_on(Some("memory".into()), Some("nowhere".into()));
        assert!(!schema.unpicked().unwrap().database);
        assert_eq!(at(&schema), on("memory", "main"));
        let schema = open().opened_on(None, Some("nowhere".into()));
        assert!(!schema.unpicked().unwrap().database);
        assert_eq!(at(&schema.alongside().unwrap()), on("memory", "main"));

        let here = open().opened_on(Some("memory".into()), Some("main".into()));
        assert_eq!(here.unpicked(), None);
        assert_eq!(at(&here), on("memory", "main"));

        let profile = super::super::Connection::open(super::super::ConnectionConfig::DuckDb {
            path: IN_MEMORY.into(),
            statement_timeout: 0,
            database: "gone".into(),
            schema: None,
        })
        .unwrap();
        assert!(profile.unpicked().is_some_and(|unpicked| unpicked.database));
        let nothing = super::super::Connection::open(super::super::ConnectionConfig::duckdb(
            IN_MEMORY.into(),
            0,
        ))
        .unwrap();
        assert_eq!(nothing.unpicked(), None);
        let super::super::Connection::DuckDb(nothing) = nothing else {
            unreachable!()
        };
        // Nothing picked runs nothing: the search path is DuckDB's own.
        let path = nothing
            .query("SELECT current_setting('search_path')", Fetch::default())
            .unwrap();
        assert_eq!(cells(&path), [[Some("")]]);
    }

    #[test]
    fn a_picked_schema_keeps_a_plain_select_of_its_tables_editable() {
        let connection = seeded();
        connection.set_schema(Some("analytics"));
        connection.apply_pick().unwrap();
        for connection in [connection.clone(), connection.alongside().unwrap()] {
            let edit = edit_of(&connection, "SELECT * FROM account_scores").expect("in analytics");
            assert_eq!(
                (edit.schema.as_str(), edit.table.as_str()),
                ("analytics", "account_scores")
            );
            let preview =
                crate::explorer::preview_sql(Engine::DuckDb, "main", "accounts", "", Some(10), 0);
            let edit = edit_of(&connection, &preview).expect("qualified");
            assert_eq!(
                (edit.schema.as_str(), edit.table.as_str()),
                ("main", "accounts")
            );
            // DuckDB finds it in `main` once the picked schema has no such
            // table; the trace looks only where the name resolves first.
            assert_eq!(edit_of(&connection, "SELECT * FROM accounts"), None);
        }
    }

    #[test]
    fn a_picked_database_traces_its_own_tables_and_an_edit_lands_there() {
        use crate::result_grid::NewValue;
        let connection = memory(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a VARCHAR);
             INSERT INTO t VALUES (1, 'home');
             ATTACH ':memory:' AS other;
             CREATE TABLE other.main.t (id INTEGER PRIMARY KEY, a VARCHAR);
             INSERT INTO other.main.t VALUES (1, 'away');",
        );
        connection.set_database(Some("other"));
        connection.apply_pick().unwrap();
        let read = connection
            .query("SELECT * FROM t", Fetch::default())
            .unwrap();
        assert_eq!(cells(&read), [[Some("1"), Some("away")]]);
        let edit = read.edit.expect("other's t has a key");
        assert_eq!((edit.schema.as_str(), edit.table.as_str()), ("main", "t"));
        let update = crate::sql::update_row(
            Engine::DuckDb,
            &edit.schema,
            &edit.table,
            &[("a", NewValue::Value("edited".into()))],
            &[("id", "1")],
            &[],
        )
        .unwrap();
        assert!(crate::sql::is_generated_write_on(Engine::DuckDb, &update));
        connection.query(&update, Fetch::default()).unwrap();
        let both = connection
            .query(
                "SELECT (SELECT a FROM memory.main.t), (SELECT a FROM other.main.t)",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(cells(&both), [[Some("home"), Some("edited")]]);
        assert_eq!(edit_of(&connection, "SELECT * FROM memory.main.t"), None);
    }

    #[test]
    fn a_name_whose_resolution_is_in_doubt_is_not_editable_after_a_pick() {
        for (setup, sql) in [
            // Set by hand: DuckDB looks in the first that has the name.
            (
                "SET search_path = 'memory.analytics,memory.main'",
                "SELECT * FROM account_scores",
            ),
            // A bare name could be a database's or a schema's.
            (
                "SET search_path = 'analytics'",
                "SELECT * FROM account_scores",
            ),
            (
                "USE memory.analytics; CREATE TEMP TABLE account_scores (account_id INTEGER PRIMARY KEY)",
                "SELECT * FROM account_scores",
            ),
            // `"analytics"."account_scores"` would name this database too.
            (
                "ATTACH ':memory:' AS analytics; USE memory.analytics",
                "SELECT * FROM account_scores",
            ),
        ] {
            let connection = seeded();
            connection.query(setup, Fetch::default()).unwrap();
            assert_eq!(edit_of(&connection, sql), None, "{setup}");
        }
    }

    #[test]
    fn a_database_named_in_capitals_or_quotes_is_traced_after_a_use() {
        let connection = memory(
            r#"ATTACH ':memory:' AS "Other";
               CREATE SCHEMA "Other"."Odd ""S""";
               CREATE TABLE "Other"."Odd ""S""".t (id INTEGER PRIMARY KEY);"#,
        );
        connection.set_database(Some("Other"));
        connection.set_schema(Some(r#"Odd "S""#));
        connection.apply_pick().unwrap();
        let edit = edit_of(&connection, "SELECT * FROM t").expect("in the picked schema");
        assert_eq!(
            (edit.schema.as_str(), edit.table.as_str()),
            (r#"Odd "S""#, "t")
        );
    }

    #[test]
    fn a_search_path_is_read_entry_by_entry_and_part_by_part() {
        assert_eq!(
            search_path(r#"Other."Odd ""S""",memory.main"#),
            Some(vec![
                vec!["Other".to_string(), r#"Odd "S""#.to_string()],
                vec!["memory".to_string(), "main".to_string()],
            ])
        );
        assert_eq!(
            search_path(r#""a,b".c"#),
            Some(vec![vec!["a,b".to_string(), "c".to_string()]])
        );
        assert_eq!(search_path(r#""open"#), None);
        assert_eq!(search_path("a..b"), None);
    }

    #[test]
    fn an_import_round_trips_on_duckdb() {
        crate::import_rows::live_round_trip(
            super::super::Connection::DuckDb(memory("")),
            Engine::DuckDb,
            "main",
        );
    }

    /// `progress_bar_time` is scoped to the connection (`LOCAL`), so a session that
    /// never ran the script reads the default and one that did reads the
    /// script's value.
    fn progress_bar_time(connection: &Connection) -> String {
        let result = connection
            .query(
                "SELECT current_setting('progress_bar_time')",
                Fetch::default(),
            )
            .expect("the setting reads");
        result.rows[0].get(0).unwrap_or_default().to_string()
    }

    const SCRIPT: &str = "SET progress_bar_time = 5000";

    fn startup_file(name: &str) -> (std::path::PathBuf, String) {
        let dir =
            std::env::temp_dir().join(format!("dbdelve-duckdb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("startup.duckdb");
        drop(::duckdb::Connection::open(&path).expect("the scratch database is created"));
        let text = path.to_string_lossy().into_owned();
        (dir, text)
    }

    #[test]
    fn a_startup_script_replays_on_every_session_of_the_instance() {
        let (dir, path) = startup_file("replay");
        let plain = Connection::open(&path, 0).unwrap();
        let scope = plain
            .query(
                "SELECT scope FROM duckdb_settings() WHERE name = 'progress_bar_time'",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(scope.rows[0].get(0), Some("LOCAL"));
        let default = progress_bar_time(&plain);
        assert_ne!(default, "5000");
        drop(plain);

        let scripted = Connection::open(&path, 0)
            .unwrap()
            .with_startup(vec![SCRIPT.into()])
            .expect("the script runs");
        assert_eq!(progress_bar_time(&scripted), "5000");
        assert_eq!(progress_bar_time(&scripted.alongside().unwrap()), "5000");
        let apart = crate::db::Connection::DuckDb(scripted.clone())
            .apart()
            .expect("a session beside it opens");
        let crate::db::Connection::DuckDb(apart) = apart else {
            unreachable!("apart keeps the engine")
        };
        assert_eq!(progress_bar_time(&apart), "5000");
        let home = scripted.current_database().to_string();
        let other = scripted.on_database(&home).unwrap();
        assert_eq!(progress_bar_time(&other), "5000");
        drop((scripted, apart, other));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A startup statement that never ends is stopped by the statement
    /// timeout, on the connection it opens and on every session replaying it.
    #[test]
    fn a_statement_timeout_stops_a_runaway_startup_statement() {
        // Each probe on a thread of its own, watched from here: one the
        // deadline never stopped fails the test rather than hanging it.
        fn within<T: Send + 'static>(probe: impl FnOnce() -> T + Send + 'static) -> T {
            let (sender, receiver) = channel();
            std::thread::spawn(move || sender.send(probe()));
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the statement timeout stopped the startup statement")
        }
        let error = within(|| {
            Connection::open(IN_MEMORY, 1)
                .unwrap()
                .with_startup(vec![RUNAWAY.into()])
                .err()
                .expect("the timeout stops it")
        });
        assert_eq!(error.message, INTERRUPTED);

        let mut connection = Connection::open(IN_MEMORY, 1).unwrap();
        connection.startup = vec![RUNAWAY.to_string()].into();
        let beside = connection.clone();
        let error = within(move || beside.alongside().err().expect("the timeout stops it"));
        assert_eq!(error.message, INTERRUPTED);
        let home = connection.current_database().to_string();
        let error = within(move || {
            connection
                .on_database(&home)
                .err()
                .expect("the timeout stops it")
        });
        assert_eq!(error.message, INTERRUPTED);
    }

    #[test]
    fn a_blank_or_spaced_path_is_a_database_in_memory() {
        for path in ["", "  ", IN_MEMORY, " :memory: "] {
            assert!(is_in_memory(path), "{path:?}");
            let config = crate::db::ConnectionConfig::duckdb(path.to_string(), 0);
            assert!(config.lives_with_its_connection(), "{path:?}");
        }
        assert!(!is_in_memory("data.duckdb"));
        let file = crate::db::ConnectionConfig::duckdb("data.duckdb".into(), 0);
        assert!(!file.lives_with_its_connection());
    }

    /// A deadline dropped as it runs out is waited out, so its interrupt has
    /// landed before the next statement starts and stops nothing of it.
    #[test]
    fn a_dropped_deadline_has_fired_or_never_will() {
        let connection = Connection::open(IN_MEMORY, 1).unwrap();
        for _ in 0..20 {
            let deadline = connection.deadline_from(Instant::now() - Duration::from_secs(1));
            drop(deadline);
            let answer = connection.query("SELECT 1", Fetch::default());
            assert!(
                answer.is_ok(),
                "{:?}",
                answer.err().map(|error| error.message)
            );
        }
    }

    #[test]
    fn a_bound_tab_session_opened_by_its_caller_replays_the_startup_script() {
        let (dir, path) = startup_file("bound");
        let scripted = Connection::open(&path, 0)
            .unwrap()
            .with_startup(vec![SCRIPT.into()])
            .unwrap();
        let database = scripted.current_database().to_string();
        let (session, _) = crate::session::Routed::Open {
            from: crate::db::Connection::DuckDb(scripted),
            database,
            schema: None,
            read_only: false,
        }
        .resolve()
        .expect("the bound session opens");
        let read = session
            .query(
                "SELECT current_setting('progress_bar_time')",
                &crate::db::CancelToken::default(),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(read.rows[0].get(0).map(str::to_string), Some("5000".into()));
        drop(session);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Unix only: DuckDB locks its file per handle on Windows, so a second
    // instance in the same process cannot open it; on Unix the lock is per process.
    #[cfg(unix)]
    #[test]
    fn an_agent_open_reads_committed_rows_and_refuses_a_write() {
        let dir = std::env::temp_dir().join(format!("dbdelve-duckdb-agent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.duckdb");
        drop(::duckdb::Connection::open(&path).expect("the scratch database is created"));
        let path = path.to_string_lossy().into_owned();
        let user = Connection::open(&path, 0).unwrap();
        user.query(
            "CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)",
            Fetch::default(),
        )
        .unwrap();
        let user = crate::db::Connection::DuckDb(user);
        crate::db::assert_agent_open_reads_and_refuses_a_write(
            crate::db::ConnectionConfig::duckdb(path, 0),
            &user,
        );
        drop(user);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct ScratchDir(std::path::PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn conformance_subject() -> crate::db::conformance::Subject {
        use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "dbdelve-conformance-duckdb-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).expect("a scratch directory nobody else made");
        let scratch = ScratchDir(directory);
        let path = scratch.0.join("dbdelve.duckdb");
        drop(::duckdb::Connection::open(&path).expect("the scratch database is created"));
        let connection = crate::db::Connection::open(crate::db::ConnectionConfig::duckdb(
            path.to_string_lossy().into_owned(),
            0,
        ))
        .expect("connection should open");
        let seed = test_seed();
        connection
            .query(&seed, &crate::db::CancelToken::default(), Fetch::default())
            .expect("the dev seed loads");
        Subject {
            connection,
            target: crate::db::Target::built_in(Engine::DuckDb),
            schema: "main",
            relation: "conformance",
            key: "id",
            columns: &COLUMNS,
            read: sql_read(Engine::DuckDb, "main"),
            endless_rows: None,
            endless: "SELECT range FROM range(1000000000)",
            runaway: "SELECT count(*) FROM range(100000000000)",
            read_only_refusal: "",
            fixture: Some(Fixture {
                types: &[
                    "integer",
                    "varchar",
                    "bigint",
                    "decimal(10,2)",
                    "double",
                    "boolean",
                    "date",
                    "timestamp",
                    "blob",
                ],
                renders: &[
                    ("flag", 0, "true"),
                    ("flag", 1, "false"),
                    ("bytes", 0, "00ff"),
                    ("bytes", 1, "deadbeef"),
                ],
                find: Box::new(|key| sql_find(Engine::DuckDb, "main", key)),
            }),
            _guard: Some(Box::new(scratch)),
        }
    }

    crate::db::conformance::suite!(
        live_conformance,
        "builds the DuckDB development seed into a temp file",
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
        denied_functions_agree_with_the_server,
        generated_writes_round_trip,
        generated_draft_round_trip,
        verified_draft_round_trip,
        verified_keyless_round_trip,
    );
}
