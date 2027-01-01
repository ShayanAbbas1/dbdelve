//! What a profile connects to: the engine whose SQL it speaks, and the driver
//! that carries it there. The abilities to write, switch and pick are asked of
//! a `Target` rather than an `Engine`, because a plugin driver speaking a
//! dialect DBDelve knows has few of them, whatever that dialect could do.

mod table_copy;

use super::plugin::Plugin;
use super::spec::{Abilities, SessionTimeZone};
use super::{
    DbError, Engine, Fields, PasswordPreset, Property, RelationKind, SchemaExport, ServerConfig,
    Syntax, clickhouse, duckdb_info, external, mssql, oracle, postgres, redis, turso,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    BuiltIn,
    SshFile,
    Plugin(&'static Plugin),
}

/// The levels the connections tree draws under a connection, from what the
/// target's catalog holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Levels {
    /// No databases to switch between: the schemas, or the objects, sit
    /// directly under the connection.
    Flat,
    /// The catalog lists every database as a schema, so each schema row is a
    /// database.
    DatabaseIsSchema,
    /// A database, then the schemas of that database under it.
    DatabaseThenSchema,
    /// A database whose one schema is the database itself, so the one row is
    /// the database and holds its objects.
    DatabaseHoldsObjects,
}

impl Levels {
    /// Whether the databases of the server other than the connection's own
    /// are rows of the tree, each opened over a session of its own. Where the
    /// catalog lists them as schemas it already holds them.
    pub fn lists_other_databases(self) -> bool {
        matches!(self, Self::DatabaseThenSchema | Self::DatabaseHoldsObjects)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub engine: Engine,
    pub driver: Driver,
}

impl Target {
    pub(crate) fn native_driver_id(self) -> Option<&'static str> {
        match self.driver {
            Driver::BuiltIn => self.engine.native_driver_id(),
            Driver::SshFile | Driver::Plugin(_) => None,
        }
    }

    pub fn driver_id(self) -> Option<&'static str> {
        match self.driver {
            Driver::BuiltIn => self.engine.driver_id(),
            Driver::SshFile | Driver::Plugin(_) => None,
        }
    }

    pub fn built_in(engine: Engine) -> Self {
        Self {
            engine,
            driver: Driver::BuiltIn,
        }
    }

    /// Incoming foreign keys can scan the whole server's KEY_COLUMN_USAGE
    /// on the same session the preview needs, even for a one-row table.
    pub fn previews_before_structure(self) -> bool {
        self.driver == Driver::BuiltIn && matches!(self.engine, Engine::MySql | Engine::MariaDb)
    }

    /// Whether `self`, a tile, is the one `current` was picked under: a built-in
    /// tile is its engine alone, a plugin's tile is the plugin whatever dialect
    /// the form picked under it.
    pub fn is_tile_of(self, current: Self) -> bool {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => {
                current.engine == self.engine && !matches!(current.driver, Driver::Plugin(_))
            }
            Driver::Plugin(_) => current.driver == self.driver,
        }
    }

    /// What a profile can be started for: every engine DBDelve has a driver
    /// for, then each plugin speaking Generic SQL until its form picks another
    /// dialect.
    pub fn tiles(plugins: &[&'static Plugin]) -> impl Iterator<Item = Self> {
        Engine::ALL
            .into_iter()
            .filter(|engine| engine.has_built_in_driver())
            .map(Self::built_in)
            .chain(plugins.iter().map(|&plugin| Self {
                engine: Engine::Generic,
                driver: Driver::Plugin(plugin),
            }))
    }

    pub(crate) fn odbc(self) -> bool {
        matches!(self.driver, Driver::Plugin(plugin) if plugin.id == "odbc")
    }

    /// The packaged bridge can read PostgreSQL's own catalog. Other
    /// plugins never acquire those capabilities by picking a dialect.
    pub fn abilities(self) -> Abilities {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => self.engine.spec().abilities,
            Driver::Plugin(_) if self.odbc() && self.engine == Engine::Postgres => Abilities {
                edits: true,
                inserts: true,
                inserts_into_views: true,
                imports: true,
                copies_ddl: true,
                exports_schema: self.engine.spec().abilities.exports_schema,
                switches_database: true,
                picks_schema: true,
                lists_sequences: true,
                schema_switch_waits_for_transaction: true,
                lists_roles: true,
                manages_roles: true,
                assigns_default: true,
                ..Abilities::NONE
            },
            Driver::Plugin(_) if external::writes_rows(self.engine) => Abilities {
                edits: true,
                inserts: true,
                imports: self.odbc(),
                copies_ddl: self.odbc(),
                ..Abilities::NONE
            },
            Driver::Plugin(_) => Abilities {
                copies_ddl: self.odbc(),
                ..Abilities::NONE
            },
        }
    }

    /// Which fields make a profile for this target: a plugin's address is in
    /// its connection string, whatever dialect it speaks.
    pub fn fields(self) -> Fields {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => self.engine.fields(),
            Driver::Plugin(_) => Fields::ConnectionString,
        }
    }

    /// Whether a profile can name a connection service file's section: DBDelve
    /// reads that file for its own driver, and a plugin's string goes to its
    /// driver as typed.
    pub fn takes_service(self) -> bool {
        self.driver == Driver::BuiltIn && self.engine.takes_service()
    }

    /// Whether a profile can present a client certificate in its TLS
    /// handshake: only where `tls::connector` builds the rustls config.
    /// ClickHouse hands ureq its roots alone, and every other engine's TLS is
    /// its driver's.
    pub fn takes_client_certificate(self) -> bool {
        self.driver == Driver::BuiltIn && self.engine == Engine::Postgres
    }

    /// Whether a login can be signed with AWS credentials in place of a user
    /// and password, which the form offers as a kind of authentication.
    pub fn takes_aws_iam(self) -> bool {
        self.driver == Driver::BuiltIn && self.engine == Engine::MongoDb
    }

    /// Whether a profile can have a command print its password at each login.
    /// Every server login DBDelve performs itself, except MongoDB's: its driver
    /// redials with the credentials it parsed at connect, so a token would go
    /// stale under it unseen.
    pub fn takes_password_command(self) -> bool {
        self.odbc()
            || (self.driver == Driver::BuiltIn
                && matches!(
                    self.engine,
                    Engine::Postgres
                        | Engine::MySql
                        | Engine::MariaDb
                        | Engine::SqlServer
                        | Engine::Redis
                        | Engine::ClickHouse
                ))
    }

    /// A proxy forwards to a server's host and port or an ODBC string's: a
    /// file has none, and Snowflake's driver dials its account itself.
    pub fn takes_proxy(self) -> bool {
        matches!(
            self.fields(),
            super::Fields::Server | super::Fields::ConnectionString
        )
    }

    /// SSM forwards what a proxy does, never MongoDB: its driver redials the
    /// forward without asking `Tunnel::dial`, and the session manager can
    /// exit and free the port while the tunnel is still held. A proxy's
    /// forward is a listener in this process that keeps its port until the
    /// tunnel drops, which a MongoDB connection does after its runtime.
    pub fn takes_ssm_tunnel(self) -> bool {
        self.takes_proxy() && self.engine != Engine::MongoDb
    }

    pub fn takes_k8s_tunnel(self) -> bool {
        self.takes_ssm_tunnel()
    }

    /// The engines Cloud SQL runs, through DBDelve's own drivers: a plugin's
    /// address is inside its connection string, which the proxy has no use for.
    pub fn takes_cloud_sql(self) -> bool {
        self.driver == Driver::BuiltIn
            && matches!(
                self.engine,
                Engine::Postgres | Engine::MySql | Engine::SqlServer
            )
    }

    /// Whether an IAM token works as the password through the Cloud SQL
    /// tunnel: SQL Server has no IAM login, and MySQL's goes as cleartext,
    /// which DBDelve sends only over TLS it can check.
    pub fn takes_cloud_sql_iam_login(self) -> bool {
        self.takes_cloud_sql() && self.engine == Engine::Postgres
    }

    /// The password commands the form offers to fill in. Through the Cloud SQL
    /// tunnel the server is never RDS, and only some engines' IAM login works.
    /// None for a plugin: its host and its TLS are inside a connection string,
    /// so neither the region nor the certificate check could be vouched for.
    pub fn password_presets(self, through_cloud_sql: bool) -> Vec<PasswordPreset> {
        if self.driver != Driver::BuiltIn || !self.takes_password_command() {
            return Vec::new();
        }
        match (self.engine, through_cloud_sql) {
            (_, true) if self.takes_cloud_sql_iam_login() => vec![PasswordPreset::CloudSqlIam],
            (_, true) => Vec::new(),
            (Engine::Postgres | Engine::MySql, false) => {
                vec![PasswordPreset::CloudSqlIam, PasswordPreset::RdsIam]
            }
            (Engine::MariaDb, false) => vec![PasswordPreset::RdsIam],
            _ => Vec::new(),
        }
    }

    /// Who signs in with `preset`'s token, where its cloud spells the user
    /// after an account of its own rather than a database's.
    pub fn preset_user(self, preset: PasswordPreset) -> Option<&'static str> {
        match (preset, self.engine) {
            (PasswordPreset::CloudSqlIam, Engine::MySql) => Some("Google email, before the @"),
            (PasswordPreset::CloudSqlIam, _) => Some("Google account email"),
            (PasswordPreset::RdsIam, _) => None,
        }
    }

    /// Whether Verify Full can hold through a tunnel or proxy. The MySQL driver
    /// checks the name against the address it dials, which is then the
    /// forward's, so a connection asking for it is refused.
    pub fn checks_names_through_a_tunnel(self) -> bool {
        !matches!(self.engine, Engine::MySql | Engine::MariaDb)
    }

    /// Whether a cloud's token is withheld without TLS: MySQL's goes as a
    /// cleartext password, which DBDelve answers only when encrypted.
    pub fn sends_tokens_only_over_tls(self) -> bool {
        matches!(self.engine, Engine::MySql | Engine::MariaDb)
    }

    /// The `databaseVersion` prefix of the instances this target connects to.
    pub fn cloud_sql_family(self) -> Option<&'static str> {
        match self.engine {
            Engine::Postgres => Some("POSTGRES"),
            Engine::MySql => Some("MYSQL"),
            Engine::SqlServer => Some("SQLSERVER"),
            _ => None,
        }
    }

    pub fn takes_startup_script(self) -> bool {
        self.odbc()
            || (matches!(self.driver, Driver::BuiltIn | Driver::SshFile)
                && self.engine.spec().takes_startup_script)
    }

    /// Offer recovery where a failed statement can report a lost session.
    pub fn can_auto_reconnect(self) -> bool {
        self.odbc()
            || (self.driver == Driver::BuiltIn
                && matches!(
                    self.engine,
                    Engine::Postgres | Engine::MySql | Engine::MariaDb | Engine::Oracle
                ))
    }

    pub fn keeps_alive(self) -> bool {
        self.odbc() || (self.driver == Driver::BuiltIn && self.engine.spec().keeps_alive)
    }

    /// The driver properties a profile can set: DBDelve's own driver maps each
    /// to the one field it names, and a plugin's process takes none.
    pub fn driver_properties(self) -> &'static [Property] {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => self.engine.spec().driver_properties,
            Driver::Plugin(_) => &[],
        }
    }

    /// A default applied on each new session before the startup script.
    pub fn takes_time_zone(self) -> bool {
        (self.driver == Driver::BuiltIn || self.odbc())
            && self.engine.spec().sql.session_time_zone != SessionTimeZone::None
    }

    /// Whether a profile's SSH tunnel may end at a Unix socket on the SSH host,
    /// opened as another OS user: a Host starting with `/` is its directory.
    pub fn reaches_socket_over_ssh(self) -> bool {
        self.driver == Driver::BuiltIn && self.engine == Engine::Postgres
    }

    /// Why `server`'s SSH settings cannot reach where they point, if they
    /// cannot: the refusal the connection itself would give.
    pub fn ssh_socket_error(self, server: &ServerConfig) -> Option<String> {
        if !self.reaches_socket_over_ssh() {
            return None;
        }
        postgres::ssh_socket_error(server)
    }

    /// ponytail: every plugin wears one generic plug, since no manifest names
    /// artwork. A `logo.svg` beside the manifest arrives with the first
    /// third-party plugin.
    pub fn logo(self) -> &'static str {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => self.engine.logo(),
            Driver::Plugin(_) => "icons/plugin.svg",
        }
    }

    pub fn label(self) -> String {
        match self.driver {
            Driver::BuiltIn => self.engine.label().to_string(),
            Driver::SshFile => format!("{} over SSH", self.engine.label()),
            Driver::Plugin(plugin) => format!("{} via {}", self.engine.label(), plugin.name),
        }
    }

    pub fn is_temporary_database(self, path: &str) -> bool {
        self == Self::built_in(Engine::DuckDb) && duckdb_info::is_in_memory(path)
    }

    pub fn can_create_database_file(self) -> bool {
        cfg!(feature = "desktop") && self == Self::built_in(Engine::DuckDb)
    }

    pub fn create_database_file(self, _path: std::path::PathBuf) -> Result<String, String> {
        #[cfg(feature = "desktop")]
        if self.can_create_database_file() {
            return super::duckdb::create_file(_path);
        }
        Err(format!("{} cannot create a database file.", self.label()))
    }

    pub fn takes_ssh_file(self) -> bool {
        !matches!(self.driver, Driver::Plugin(_))
            && matches!(self.engine, Engine::Sqlite | Engine::Turso)
    }

    /// Whether a grid's cells and rows may be written back at all, which a
    /// target in the read-only tier never is.
    pub fn edits_rows(self) -> bool {
        self.abilities().edits
    }

    /// Whether a grid's binary cells are written back, as bytes in the
    /// engine's own literal ([`Engine::binary_literal`]).
    pub fn edits_bytes(self) -> bool {
        (!matches!(self.driver, Driver::Plugin(_))
            || (self.odbc() && self.engine == Engine::Postgres))
            && self.edits_rows()
            && self.engine.spec().sql.binary_literal.is_some()
    }

    /// Why no grid's rows are written back on this target, when none are,
    /// said when an edit is asked of one anyway.
    pub fn unwritable(self) -> Option<String> {
        match self.driver {
            Driver::Plugin(_) => external::unwritable(self.engine),
            Driver::BuiltIn | Driver::SshFile => {
                (!self.edits_rows()).then(|| format!("{} rows are read-only here.", self.label()))
            }
        }
    }

    /// Whether a query tab's edits are shown in the review dialog an object
    /// tab's are, rather than appended to its buffer, because what runs is
    /// not the text alone: an engine whose rows are named by every value
    /// ([`Engine::reviews_query_edits`]), and a plugin, whose batch runs in a
    /// transaction of its driver's that holds each statement to one row.
    /// Either way a copy left in the buffer would run without that guard.
    pub fn reviews_query_edits(self) -> bool {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => self.engine.reviews_query_edits(),
            Driver::Plugin(_) => true,
        }
    }

    /// Whether a relation's rows can be edited on this target at all, which
    /// is where a view has an edit mode to choose. Snowflake's keys are
    /// declared and not enforced, so no result of it is editable
    /// (`QueryResult::edit` is always `None`).
    pub fn edits_relations(self) -> bool {
        self.edits_rows()
            && (matches!(self.driver, Driver::Plugin(_)) || self.engine != Engine::Snowflake)
    }

    /// Whether a query tab's Apply is shown in the review dialog, as an object
    /// tab's is, rather than appended to its buffer: where what runs is not the
    /// text alone, because of a guard ([`Self::reviews_query_edits`]) or because
    /// the apply is verified (the rows re-read and the writes counted,
    /// [`Self::verifies_applies`]). A copy left in the buffer, or recalled from
    /// the history, would run without either.
    ///
    /// [`Self::reviews_query_edits`] is not widened to say this: it also decides
    /// whether a query tab takes Delete row ([`Self::edits_query_rows`]), which a
    /// verified target does not offer there.
    pub fn reviews_query_apply(self) -> bool {
        self.reviews_query_edits() || (self.row_edits() && self.verifies_applies())
    }

    /// Whether a grid of this target applies its edits in order, one document
    /// at a time, with no transaction around them: a built-in MongoDB target
    /// that edits rows. An apply that stops part way has written the statements
    /// before the one that failed, so those rows leave the draft by their
    /// identity and the rest is kept (`ResultGrid::drop_applied`), where a
    /// transactional engine's rolled-back draft is kept whole.
    pub fn ordered_edits(self) -> bool {
        !matches!(self.driver, Driver::Plugin(_))
            && self.engine.syntax() == Syntax::Mongo
            && self.edits_rows()
    }

    /// Whether an edit sent to this target leaves the grid and the draft where
    /// they are until the server answers: the transactional engines
    /// ([`Self::row_edits`]), whose failure rolls the draft back, and the
    /// ordered ones ([`Self::ordered_edits`]), whose failure removes from the
    /// draft what applied. A target that is neither blanks the grid as the send
    /// starts, which a draft kept behind would be sent twice from.
    pub fn keeps_edits(self) -> bool {
        self.row_edits() || self.ordered_edits()
    }

    /// Transactional targets can keep a draft after a failed save and
    /// support Row mode. The ODBC bridge verifies each change on the driver.
    pub fn row_edits(self) -> bool {
        if self.odbc() {
            return self.verifies_applies();
        }
        // ClickHouse reviews a query tab's edits (`reviews_query_edits`): its
        // one-row guard is not in the statement text, so a batch there is not
        // one the draft can be kept behind. Snowflake has no
        // editable row for Row mode to send (`edits_relations`).
        !matches!(self.driver, Driver::Plugin(_))
            && self.engine.syntax() == Syntax::Sql
            && self.edits_relations()
            && !self.reviews_query_edits()
    }

    /// Verified applies re-read the original values and check each count
    /// before commit. ODBC negotiates the required support when opening.
    pub fn verifies_applies(self) -> bool {
        self.edits_rows()
            && (self.odbc()
                || (!matches!(self.driver, Driver::Plugin(_)) && self.engine.verifies_applies()))
    }

    /// What the review of a generated write says beyond its statements.
    pub fn review_notes(self, sql: &str) -> Vec<String> {
        match self.driver {
            Driver::BuiltIn | Driver::SshFile => self.engine.review_notes(sql),
            Driver::Plugin(_) => vec![
                "Runs as one transaction through the driver. Each statement must change exactly \
                 one row, or nothing is saved."
                    .into(),
            ],
        }
    }

    /// Whether a query tab's grid takes a deleted row, as a relation's preview
    /// does, shown for review before it runs and never written into the
    /// buffer. Redis opens a key as a query tab of its own, its contents having
    /// no relation to open, and that is where its fields, items and members
    /// are taken out; a target that reviews a query tab's edits
    /// ([`Self::reviews_query_edits`]) takes them there too. A new row needs
    /// no such gate: any grid written back to one table takes one.
    pub fn edits_query_rows(self) -> bool {
        self.edits_rows()
            && match self.engine.syntax() {
                Syntax::Redis => true,
                Syntax::Sql => self.reviews_query_edits(),
                Syntax::Mongo => false,
            }
    }

    /// Whether New row may insert into a relation of `kind`.
    pub fn takes_inserts(self, kind: RelationKind) -> bool {
        self.abilities().takes_inserts(kind)
    }

    /// A reviewed import can own a session even on a read-only grid.
    /// Other relation kinds still need New Row support.
    pub fn takes_imports(self, kind: RelationKind) -> bool {
        self.abilities().imports
            && (matches!(kind, RelationKind::Table | RelationKind::PartitionedTable)
                || self.takes_inserts(kind))
    }

    /// Whether a relation has a definition [`super::Connection::ddl`] can
    /// write out.
    pub fn copies_ddl(self) -> bool {
        self.abilities().copies_ddl
    }

    pub fn copies_relation_ddl(self, kind: RelationKind) -> bool {
        self.copies_ddl()
            && (!self.odbc() || self.engine == Engine::Postgres || kind == RelationKind::Table)
    }

    /// Whether a routine's whole statement is read with
    /// [`super::Connection::routine_ddl`], the catalog holding only its body.
    pub fn reads_routine_ddl(self) -> bool {
        self.abilities().reads_routine_ddl
    }

    /// Whether a schema exports as one file of SQL, and how its DDL names its
    /// tables and replay their foreign keys (see [`SchemaExport`]).
    pub fn exports_schema(self) -> Option<SchemaExport> {
        self.abilities().exports_schema
    }

    /// Whether one server holds several databases a profile can be moved
    /// between, which [`super::Connection::databases`] lists.
    pub fn switches_database(self) -> bool {
        self.abilities().switches_database
    }

    /// Whether moving the profile onto another database is a `USE` on the
    /// connection already open rather than a new connection.
    pub fn switches_database_in_session(self) -> bool {
        self.abilities().switches_database_in_session
    }

    /// Whether a profile picks the schema unqualified names resolve in.
    pub fn picks_schema(self) -> bool {
        self.abilities().picks_schema
    }

    /// Whether the catalog holds one database's objects, so naming an object
    /// takes its database as well as its schema: `public.users` is in every
    /// Postgres database, while MySQL lists every database as a schema.
    pub fn catalog_is_per_database(self) -> bool {
        let abilities = self.abilities();
        abilities.switches_database && !abilities.catalog_lists_databases
    }

    /// Whether the catalog lists every database on the server, each as a
    /// schema, as MySQL's does.
    pub fn catalog_lists_databases(self) -> bool {
        self.abilities().catalog_lists_databases
    }

    /// The levels the connections tree draws under a connection of this
    /// target, one pure function of its abilities.
    pub fn levels(self) -> Levels {
        let abilities = self.abilities();
        match (
            abilities.switches_database,
            abilities.catalog_lists_databases,
            abilities.one_schema_per_database,
        ) {
            (false, ..) => Levels::Flat,
            (true, true, _) => Levels::DatabaseIsSchema,
            (true, false, true) => Levels::DatabaseHoldsObjects,
            (true, false, false) => Levels::DatabaseThenSchema,
        }
    }

    /// Whether the row count the catalog carries for a table is exact rather
    /// than the statistics' estimate.
    pub fn exact_row_estimates(self) -> bool {
        self.abilities().exact_row_estimates
    }

    /// The warehouse may commit after its client has stopped waiting. A
    /// SELECT containing an unfamiliar function can require Read-write, so
    /// the connection mode alone cannot identify a write.
    pub fn editor_write_warning(self, error: &DbError, sql: &str) -> Option<&'static str> {
        if self != Self::built_in(Engine::Databricks)
            || !(error.stopped_waiting() || error.lost_reply())
        {
            return None;
        }
        let words = crate::sql::bare_words(self.engine, sql)?;
        let writes = match words.first()?.to_ascii_uppercase().as_str() {
            "WITH" => !crate::sql::answers_with_rows(self.engine, sql),
            "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY" | "CREATE" | "REPLACE" | "ALTER"
            | "DROP" | "TRUNCATE" | "RESTORE" | "GRANT" | "REVOKE" | "COMMENT" | "OPTIMIZE"
            | "VACUUM" | "UNDROP" | "CALL" | "EXECUTE" => true,
            _ => false,
        };
        writes.then_some(
            "This write may have committed or may still commit. Check query history before retrying.",
        )
    }

    /// Whether a schema can be drawn as an ER diagram, through
    /// [`super::Connection::schema_graph_with`], on a built-in driver. Never for a
    /// plugin: whether one draws depends on what it offered when it opened,
    /// so that is asked of the connection ([`super::Connection::draws_diagrams`]).
    pub fn draws_diagrams(self) -> bool {
        self.abilities().draws_diagrams
    }

    /// Whether the connection lists its server's users and roles, shows who
    /// holds which grant on an object, and writes role and grant changes for
    /// review.
    /// Never for a plugin, whose dialect's catalog it may not carry.
    pub fn manages_roles(self) -> bool {
        self.abilities().manages_roles
    }

    /// Whether the connection lists its server's users and roles and shows
    /// who holds which grant, to read: what [`Self::manages_roles`] also
    /// writes. A target that lists them but does not manage them offers no
    /// action that changes an account. Never for a plugin.
    pub fn lists_roles(self) -> bool {
        self.abilities().lists_roles
    }
}

/// Whether `error` is the user's Cancel landing, in the words each engine's
/// stop comes back in, rather than anything else that ended the statement while
/// the cancel was on its way. A server answering in another language reads as
/// not a cancel, which drops the rows instead of keeping them as a result.
///
/// A plugin's words are its own, whatever dialect it speaks: the host turns
/// every cancelled terminal into one that starts with
/// [`external::CANCELLED`].
pub fn is_cancel(target: Target, error: &DbError) -> bool {
    let message = error.message.as_str();
    let engine = match target.driver {
        Driver::BuiltIn | Driver::SshFile => target.engine,
        Driver::Plugin(_) => return message.starts_with(external::CANCELLED),
    };
    match engine {
        Engine::Postgres => message == "canceling statement due to user request",
        Engine::MySql | Engine::MariaDb => message == "Query execution was interrupted",
        Engine::Sqlite => message == "interrupted",
        Engine::Turso => message == turso::INTERRUPTED,
        // Followed by what became of the transaction a bracketed batch opened.
        Engine::DuckDb => message.starts_with(duckdb_info::INTERRUPTED),
        // The second is dbdelve's own, a cancel between partitions.
        Engine::Databricks => message == "Cancelled.",
        Engine::Snowflake => matches!(message, "SQL execution canceled" | "Cancelled."),
        Engine::SqlServer => message.starts_with(mssql::CANCELLED),
        Engine::Oracle => oracle::is_cancel(message),
        Engine::MongoDb => message == "Cancelled.",
        Engine::Redis => message == redis::CANCELLED,
        Engine::ClickHouse => message == clickhouse::CANCELLED,
        // Nothing built in reaches them.
        Engine::Generic => false,
    }
}

/// What a Cancel took beyond the statement it stopped, which the user has to
/// be told even where the rows it had are kept: on SQL Server the error
/// itself, which says the session was reset. Postgres and DuckDB cannot say
/// whether a transaction was open, and a cancel aborts the one it lands in,
/// even a read's; SQLite rolls back the transaction an interrupted write was
/// in. MySQL's `KILL QUERY` and SQLite's interrupt of a read undo only the
/// statement, and Snowflake has no session to lose. A ClickHouse `KILL QUERY`
/// ends only the wait on a mutation `statement` started, not the mutation.
///
/// Through a plugin nothing says what the driver's cancel does to an open
/// transaction, so it is assumed to abort it, as the worst of the built-ins
/// does.
pub fn cancel_cost(
    target: Target,
    error: &DbError,
    reads: bool,
    statement: &str,
) -> Option<String> {
    let engine = match target.driver {
        Driver::BuiltIn | Driver::SshFile => target.engine,
        Driver::Plugin(_) => {
            return Some(
                "A cancel through a plugin driver may abort the transaction it lands in.".into(),
            );
        }
    };
    match engine {
        Engine::ClickHouse if crate::sql::mutation_as_dml(engine.spec(), statement).is_some() => {
            Some("The mutation keeps running in the background; KILL MUTATION stops it.".into())
        }
        Engine::SqlServer => Some(error.message.clone()),
        Engine::Postgres => Some(
            "A cancel aborts the transaction it lands in: if one was open, it refuses every \
             statement until a ROLLBACK."
                .into(),
        ),
        Engine::Sqlite if !reads => Some(
            "If the statement was inside a transaction, SQLite rolled the whole transaction \
             back."
                .into(),
        ),
        Engine::Turso if !reads => Some(
            "If the statement was inside a transaction, Turso will not commit it: the COMMIT \
             fails and the transaction is rolled back."
                .into(),
        ),
        Engine::DuckDb => Some(
            "A cancel aborts the transaction it lands in: if one was open, it refuses every \
             statement until a ROLLBACK, and a COMMIT rolls it back."
                .into(),
        ),
        // Redis has no way to stop a command short of ending its session.
        Engine::Redis => Some(
            "A cancel closes the session it lands on: a MULTI or WATCH it held is gone, and the \
             next command opens a new one."
                .into(),
        ),
        Engine::Oracle => Some(
            "Cancel closes encrypted sessions and sessions that do not acknowledge the break. Uncommitted changes may roll back. Check the server before retrying."
                .into(),
        ),
        Engine::ClickHouse if !reads => Some(
            "ClickHouse has no transaction to roll back: what the statement had already written \
             stays."
                .into(),
        ),
        Engine::ClickHouse
        | Engine::Sqlite
        | Engine::Turso
        | Engine::MySql
        | Engine::MariaDb
        | Engine::Databricks
        | Engine::Snowflake
        | Engine::MongoDb
        | Engine::Generic => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn odbc() -> &'static Plugin {
        Box::leak(Box::new(Plugin {
            id: "odbc".into(),
            name: "ODBC".into(),
            version: "1".into(),
            executable: "dbdelve-odbc".into(),
        }))
    }

    #[test]
    fn databricks_editor_warns_only_for_uncertain_writes() {
        let target = Target::built_in(Engine::Databricks);
        let write = "/* comment */ UPDATE t SET n = 2 WHERE id = 1";
        for error in [
            crate::db::lost_reply("missing receipt"),
            crate::db::plain_error(crate::db::stopped_waiting(10)),
        ] {
            for sql in [
                write,
                "INSERT INTO t VALUES (1)",
                "WITH s AS (SELECT 1) INSERT INTO t SELECT * FROM s",
                "CREATE TABLE t (id INT)",
            ] {
                assert!(target.editor_write_warning(&error, sql).is_some(), "{sql}");
            }
            for sql in [
                "SELECT my_function('UPDATE')",
                "WITH s AS (SELECT 1) SELECT * FROM s",
                "EXPLAIN DELETE FROM t",
                "SHOW TABLES",
            ] {
                assert_eq!(target.editor_write_warning(&error, sql), None, "{sql}");
            }
            assert_eq!(
                Target::built_in(Engine::Snowflake).editor_write_warning(&error, write),
                None
            );
        }
        let refused = crate::db::plain_error("Permission denied.".into());
        assert_eq!(target.editor_write_warning(&refused, write), None);
    }

    #[test]
    fn a_proxy_is_offered_wherever_a_host_and_port_are_forwarded() {
        for engine in [Engine::Postgres, Engine::MongoDb, Engine::ClickHouse] {
            assert!(Target::built_in(engine).takes_proxy(), "{engine:?}");
        }
        for engine in [Engine::Snowflake, Engine::Sqlite, Engine::DuckDb] {
            assert!(!Target::built_in(engine).takes_proxy(), "{engine:?}");
        }
        let plugged = Target {
            engine: Engine::Generic,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugged.takes_proxy());
        assert!(!Target::built_in(Engine::MongoDb).takes_ssm_tunnel());
        assert!(plugged.takes_k8s_tunnel());
        assert!(!Target::built_in(Engine::MongoDb).takes_k8s_tunnel());
        assert!(Target::built_in(Engine::Postgres).takes_k8s_tunnel());
        assert!(!Target::built_in(Engine::Snowflake).takes_k8s_tunnel());
        assert!(!Target::built_in(Engine::Sqlite).takes_k8s_tunnel());
    }

    #[test]
    fn binary_edits_need_a_proven_driver_and_literal() {
        let writes = [
            Engine::Postgres,
            Engine::MySql,
            Engine::MariaDb,
            Engine::Sqlite,
            Engine::Turso,
            Engine::SqlServer,
        ];
        for engine in Engine::ALL {
            let built_in = Target::built_in(engine).edits_bytes();
            assert_eq!(built_in, writes.contains(&engine), "{engine:?}");
            let plugged = Target {
                engine,
                driver: Driver::Plugin(odbc()),
            };
            assert_eq!(
                plugged.edits_bytes(),
                engine == Engine::Postgres,
                "{engine:?}"
            );
        }
    }

    #[test]
    fn a_query_tabs_apply_is_reviewed_where_its_rows_are_guarded_or_verified() {
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            assert_eq!(
                target.reviews_query_apply(),
                target.reviews_query_edits() || (target.row_edits() && target.verifies_applies()),
                "{engine:?}"
            );
        }
        // Verified, so its edits are reviewed; and guarded, so ClickHouse's are.
        assert!(Target::built_in(Engine::Sqlite).reviews_query_apply());
        assert!(Target::built_in(Engine::ClickHouse).reviews_query_apply());
        // Neither: their query-tab edits stay appended to the buffer.
        assert!(!Target::built_in(Engine::MongoDb).reviews_query_apply());
        assert!(!Target::built_in(Engine::Redis).reviews_query_apply());
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugin.reviews_query_apply());
    }

    #[test]
    fn only_transactional_sql_targets_offer_row_mode() {
        for engine in Engine::ALL {
            assert_eq!(
                Target::built_in(engine).row_edits(),
                matches!(
                    engine,
                    Engine::Postgres
                        | Engine::MySql
                        | Engine::MariaDb
                        | Engine::Sqlite
                        | Engine::Turso
                        | Engine::DuckDb
                        | Engine::SqlServer
                ),
                "{engine:?}"
            );
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugin.row_edits() && plugin.verifies_applies());
    }

    #[test]
    fn every_target_that_edits_rows_edits_a_relations_but_snowflake() {
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            assert_eq!(
                target.edits_relations(),
                target.edits_rows() && !matches!(engine, Engine::Snowflake),
                "{engine:?}"
            );
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugin.edits_relations() && plugin.row_edits());
    }

    #[test]
    fn only_mongodb_orders_its_edits_and_keeps_them_with_the_transactional_engines() {
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            // Row mode is offered where edits are kept, and a Row send with no
            // `Verification` is refused only on a target that verifies: so a
            // target that keeps its edits must verify them.
            assert!(
                !target.keeps_edits() || target.verifies_applies(),
                "{engine:?}"
            );
            assert_eq!(
                target.ordered_edits(),
                engine == Engine::MongoDb,
                "{engine:?}"
            );
            assert_eq!(
                target.keeps_edits(),
                matches!(
                    engine,
                    Engine::Postgres
                        | Engine::MySql
                        | Engine::MariaDb
                        | Engine::Sqlite
                        | Engine::Turso
                        | Engine::DuckDb
                        | Engine::SqlServer
                        | Engine::MongoDb
                ),
                "{engine:?}"
            );
        }
        for engine in [Engine::Postgres, Engine::MongoDb] {
            let plugin = Target {
                engine,
                driver: Driver::Plugin(odbc()),
            };
            assert!(!plugin.ordered_edits(), "{engine:?}");
            assert_eq!(
                plugin.keeps_edits(),
                engine == Engine::Postgres,
                "{engine:?}"
            );
        }
    }

    #[test]
    fn upgrade_driver_ids_follow_native_profiles_even_when_linked() {
        let mut packages = Vec::new();
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            if let Some(id) = target.native_driver_id() {
                packages.push(id);
            }
            if target.driver_id().is_some() {
                assert_eq!(target.driver_id(), target.native_driver_id());
            }
            let bridge = Target {
                engine,
                driver: Driver::Plugin(odbc()),
            };
            assert_eq!(bridge.native_driver_id(), None);
        }
        packages.sort_unstable();
        assert_eq!(
            packages,
            [
                "clickhouse",
                "databricks",
                "mongodb",
                "oracle",
                "redis",
                "snowflake",
                "turso"
            ]
        );
    }

    #[test]
    fn keep_alive_is_offered_where_a_session_stays_open() {
        for engine in Engine::ALL {
            assert_eq!(
                Target::built_in(engine).keeps_alive(),
                matches!(
                    engine,
                    Engine::Postgres
                        | Engine::MySql
                        | Engine::MariaDb
                        | Engine::SqlServer
                        | Engine::Redis
                ),
                "{engine:?}"
            );
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugin.keeps_alive());
    }

    #[test]
    fn odbc_keeps_driver_capabilities_separate_from_dialect_spelling() {
        let plugin = odbc();
        // Every engine, not only the dialects a plugin is offered: the clamp
        // is the driver's, so no engine's own abilities may leak through it.
        for engine in Engine::ALL {
            let target = Target {
                engine,
                driver: Driver::Plugin(plugin),
            };
            let writes = matches!(engine, Engine::Generic | Engine::Postgres);
            let rows = [
                target.edits_rows(),
                target.edits_query_rows(),
                target.takes_inserts(RelationKind::Table),
            ];
            assert_eq!(rows, [writes; 3], "{engine:?}");
            assert_eq!(target.unwritable().is_none(), writes, "{engine:?}");
            assert!(target.reviews_query_edits(), "{engine:?}");
            let postgres = engine == Engine::Postgres;
            assert_eq!(target.switches_database(), postgres);
            assert_eq!(target.picks_schema(), postgres);
            assert_eq!(target.catalog_is_per_database(), postgres);
            assert_eq!(target.lists_roles(), postgres);
            assert_eq!(target.manages_roles(), postgres);
            assert_eq!(target.exports_schema().is_some(), postgres);
            assert!(target.copies_ddl());
            assert_eq!(target.copies_relation_ddl(RelationKind::View), postgres);
            assert_eq!(target.takes_inserts(RelationKind::View), postgres);
            assert_eq!(target.takes_imports(RelationKind::Table), writes);
            assert_eq!(target.takes_imports(RelationKind::View), postgres);
            assert_eq!(target.verifies_applies(), writes);
            let others = [
                target.switches_database_in_session(),
                target.exact_row_estimates(),
                target.takes_service(),
                target.draws_diagrams(),
            ];
            assert!(others.into_iter().all(|on| !on), "{engine:?}");
            assert!(target.label().ends_with(" via ODBC"), "{engine:?}");
        }
        assert_eq!(
            Target {
                engine: Engine::MySql,
                driver: Driver::Plugin(plugin),
            }
            .unwritable()
            .unwrap(),
            "Editing rows through a plugin driver is not supported for MySQL yet, so these rows \
             are read-only."
        );
        assert_eq!(
            Target {
                engine: Engine::Generic,
                driver: Driver::Plugin(plugin),
            }
            .label(),
            "Generic SQL via ODBC"
        );
    }

    #[test]
    fn roles_are_listed_on_postgres_mysql_and_mariadb_and_managed_only_on_postgres() {
        for engine in Engine::ALL {
            let target = Target::built_in(engine);
            assert_eq!(
                target.lists_roles(),
                matches!(engine, Engine::Postgres | Engine::MySql | Engine::MariaDb),
                "{engine:?}"
            );
            assert_eq!(
                target.manages_roles(),
                engine == Engine::Postgres,
                "{engine:?}"
            );
            assert!(
                !target.manages_roles() || target.lists_roles(),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn only_a_built_in_postgres_reaches_a_socket_over_ssh() {
        for engine in Engine::ALL {
            assert_eq!(
                Target::built_in(engine).reaches_socket_over_ssh(),
                engine == Engine::Postgres,
                "{engine:?}"
            );
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(!plugin.reaches_socket_over_ssh());
    }

    #[test]
    fn a_plugins_cancel_is_read_in_the_drivers_words_not_the_dialects() {
        let target = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        let error = |message: &str| DbError {
            message: message.into(),
            position: None,
        };
        let cancelled = error(&format!("{} Operation canceled", external::CANCELLED));
        assert!(is_cancel(target, &cancelled));
        assert!(!is_cancel(
            target,
            &error("canceling statement due to user request")
        ));
        assert!(cancel_cost(target, &cancelled, true, "SELECT 1").is_some());
    }

    #[test]
    fn a_plugins_tile_follows_the_built_ins_and_speaks_generic_sql() {
        let plugin = odbc();
        let tiles: Vec<_> = Target::tiles(&[plugin]).collect();
        let (last, built_ins) = tiles.split_last().unwrap();
        assert!(built_ins.iter().all(|tile| tile.driver == Driver::BuiltIn));
        assert_eq!(last.engine, Engine::Generic);
        assert_eq!(last.label(), "Generic SQL via ODBC");
    }

    #[test]
    fn a_plugin_is_reached_through_its_connection_string_whatever_it_speaks() {
        let plugin = odbc();
        for engine in Engine::ALL {
            let target = Target {
                engine,
                driver: Driver::Plugin(plugin),
            };
            assert_eq!(target.fields(), Fields::ConnectionString, "{engine:?}");
            assert_eq!(target.logo(), "icons/plugin.svg", "{engine:?}");
            if engine.has_built_in_driver() {
                assert_eq!(Target::built_in(engine).fields(), engine.fields());
                assert_ne!(engine.fields(), Fields::ConnectionString, "{engine:?}");
            }
        }
    }

    #[test]
    fn password_commands_are_available_for_server_and_odbc_logins() {
        let taking: Vec<_> = Engine::ALL
            .into_iter()
            .filter(|&engine| Target::built_in(engine).takes_password_command())
            .collect();
        assert_eq!(
            taking,
            [
                Engine::Postgres,
                Engine::MySql,
                Engine::MariaDb,
                Engine::ClickHouse,
                Engine::SqlServer,
                Engine::Redis,
            ]
        );
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugin.takes_password_command());
    }

    #[test]
    fn password_presets_are_offered_only_where_the_login_takes_the_token() {
        use PasswordPreset::{CloudSqlIam, RdsIam};
        for engine in Engine::ALL {
            let (direct, tunnelled): (&[_], &[_]) = match engine {
                Engine::Postgres => (&[CloudSqlIam, RdsIam], &[CloudSqlIam]),
                Engine::MySql => (&[CloudSqlIam, RdsIam], &[]),
                Engine::MariaDb => (&[RdsIam], &[]),
                _ => (&[], &[]),
            };
            let target = Target::built_in(engine);
            assert_eq!(target.password_presets(false), direct, "{engine:?}");
            assert_eq!(target.password_presets(true), tunnelled, "{engine:?}");
        }
        let plugin = Target {
            engine: Engine::Postgres,
            driver: Driver::Plugin(odbc()),
        };
        assert!(plugin.password_presets(false).is_empty());
    }

    #[test]
    fn each_target_has_the_levels_its_abilities_give() {
        for engine in Engine::ALL {
            let levels = match engine {
                Engine::Databricks => Levels::Flat,
                Engine::Postgres | Engine::SqlServer | Engine::Snowflake | Engine::DuckDb => {
                    Levels::DatabaseThenSchema
                }
                Engine::MySql | Engine::MariaDb | Engine::ClickHouse => Levels::DatabaseIsSchema,
                Engine::MongoDb | Engine::Redis => Levels::DatabaseHoldsObjects,
                Engine::Sqlite | Engine::Turso | Engine::Oracle | Engine::Generic => Levels::Flat,
            };
            assert_eq!(Target::built_in(engine).levels(), levels, "{engine:?}");
            let plugin = Target {
                engine,
                driver: Driver::Plugin(odbc()),
            };
            assert_eq!(
                plugin.levels(),
                if engine == Engine::Postgres {
                    Levels::DatabaseThenSchema
                } else {
                    Levels::Flat
                },
                "{engine:?}"
            );
        }
    }
}
