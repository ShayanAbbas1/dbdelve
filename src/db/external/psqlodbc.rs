//! Postgres through psqlODBC and the ODBC bridge, speaking the Postgres
//! dialect: the subject with a transaction `BEGIN` opens and a Read-only hold
//! that is a session statement, which Db2 through `Generic` can express
//! neither of.
//!
//! The tests read `dbdelve_ODBC_POSTGRES`, a connection string without
//! credentials that names the driver by path (`DRIVER=/abs/path/psqlodbcw.so`)
//! or by the name `/etc/odbcinst.ini` registers, and `dbdelve_ODBC_POSTGRES_USER`
//! and `dbdelve_ODBC_POSTGRES_PASSWORD`. The bridge's own unixODBC reads no
//! Homebrew configuration, so on macOS use the path, or point `ODBCSYSINI` at a
//! directory that registers the name.

use std::env;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use super::echo;
use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
use crate::db::plugin::Plugin;
use crate::db::target::Driver;
use crate::db::{
    CancelToken, Connection, ConnectionConfig, Engine, ExternalConfig, Fetch, QueryResult, Target,
    is_cancel,
};
use crate::result_grid::{NewValue, PendingRow};

/// A finite read, since the bridge drains a capped read to its end rather than
/// ending it early.
const MILLION: &str = "SELECT generate_series(1, 1000000) AS n";

fn bridge() -> &'static Plugin {
    static PLUGIN: OnceLock<&'static Plugin> = OnceLock::new();
    PLUGIN.get_or_init(|| echo::built("dbdelve-plugin-odbc", "dbdelve-odbc", "odbc", "ODBC"))
}

fn target() -> Target {
    Target {
        engine: Engine::Postgres,
        driver: Driver::Plugin(bridge()),
    }
}

fn config() -> ExternalConfig {
    ExternalConfig {
        options: Default::default(),
        plugin: bridge(),
        speaks: Engine::Postgres,
        // Pinned so the scenarios see the server's behaviour: a result is read
        // whole, not through a cursor psqlODBC would declare inside a
        // transaction of its own.
        connection: format!(
            "{};UseDeclareFetch=0",
            env::var("dbdelve_ODBC_POSTGRES").expect("dbdelve_ODBC_POSTGRES")
        ),
        user: env::var("dbdelve_ODBC_POSTGRES_USER").unwrap_or_default(),
        password: env::var("dbdelve_ODBC_POSTGRES_PASSWORD").unwrap_or_default(),
        statement_timeout: 0,
        ssm: None,
        proxy: None,
        kubernetes: None,
        ssh: None,
    }
}

fn open_as(config: ExternalConfig) -> Connection {
    Connection::open(ConnectionConfig::External(config)).expect("the bridge opens on Postgres")
}

fn open() -> Connection {
    open_as(config())
}

fn run(connection: &Connection, sql: &str) -> QueryResult {
    connection
        .query(sql, &CancelToken::default(), Fetch::default())
        .unwrap_or_else(|error| panic!("`{sql}` failed: {error}"))
}

fn conformance_subject() -> Subject {
    speaking(Engine::Postgres)
}

fn speaking(speaks: Engine) -> Subject {
    Subject {
        connection: open_as(ExternalConfig { speaks, ..config() }),
        target: Target {
            engine: speaks,
            ..target()
        },
        schema: "public",
        relation: "conformance",
        key: "id",
        columns: &COLUMNS,
        read: sql_read(speaks, "public"),
        endless_rows: Some(1_000_000),
        endless: MILLION,
        runaway: "SELECT pg_sleep(30)",
        read_only_refusal: "read-only transaction",
        fixture: Some(Fixture {
            types: &[
                "int4",
                "text",
                "int8",
                "numeric",
                "float8",
                "bool",
                "date",
                "timestamp without time zone",
                "bytea",
            ],
            renders: &[],
            find: Box::new(move |key| sql_find(speaks, "public", key)),
        }),
        _guard: None,
    }
}

crate::db::conformance::suite!(
    live_conformance,
    "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD",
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
    generated_reads_run,
    generated_writes_round_trip,
    verified_draft_round_trip,
    verified_keyless_round_trip,
);

/// The same server spoken to as Generic SQL, so the dialect Db2 is edited in
/// writes through a real driver wherever CI runs psqlODBC. On a table of the
/// test's own, since the Postgres subject's round trip writes the same id into
/// `conformance` at the same time.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_generic_sql_writes_rows_through_one_transaction() {
    let subject = Subject {
        relation: "dbdelve_odbc_generic",
        fixture: Some(Fixture {
            types: &[],
            renders: &[],
            find: Box::new(|key| {
                format!("SELECT label FROM public.dbdelve_odbc_generic WHERE id = {key}")
            }),
        }),
        ..speaking(Engine::Generic)
    };
    let connection = &subject.connection;
    run(
        connection,
        "DROP TABLE IF EXISTS public.dbdelve_odbc_generic",
    );
    run(
        connection,
        "CREATE TABLE public.dbdelve_odbc_generic (id integer PRIMARY KEY, label varchar(40) NOT NULL)",
    );
    run(
        connection,
        "INSERT INTO public.dbdelve_odbc_generic VALUES (1, 'one'), (2, 'two')",
    );

    crate::db::conformance::generated_writes_round_trip(&subject);

    // Generic SQL looks a bare name up folded both ways; Postgres holds only
    // the lower.
    let typed = run(
        connection,
        "SELECT ID, Label FROM Public.Dbdelve_Odbc_Generic",
    );
    let edit = typed
        .edit
        .unwrap_or_else(|| panic!("read-only: {:?}", typed.read_only_reason));
    assert_eq!(
        (edit.schema.as_str(), edit.table.as_str()),
        ("public", "dbdelve_odbc_generic")
    );
    assert_eq!(edit.columns, [Some("id".into()), Some("label".into())]);
    let bare = run(connection, "SELECT * FROM dbdelve_odbc_generic");
    assert!(bare.edit.is_none());
    let reason = bare.read_only_reason.unwrap_or_default();
    assert!(
        reason.starts_with("Name the table with its schema"),
        "{reason}"
    );

    // The second row is not there, so the first one's change is rolled back.
    let rows: Vec<PendingRow> = ["1", "99"]
        .into_iter()
        .map(|id| PendingRow {
            schema: "public".into(),
            table: "dbdelve_odbc_generic".into(),
            sets: vec![("label".into(), NewValue::Value("changed".into()))],
            keys: vec![("id".into(), id.into())],
            ..PendingRow::default()
        })
        .collect();
    let batch = crate::sql::update_batch(Engine::Generic, &rows).unwrap();
    let refused = connection
        .generated(&batch, &CancelToken::default(), None, None)
        .expect_err("a write of a missing row was saved");
    assert!(
        refused.message.contains("nothing was saved"),
        "{}",
        refused.message
    );
    let label = run(
        connection,
        "SELECT label FROM public.dbdelve_odbc_generic WHERE id = 1",
    );
    assert_eq!(label.rows[0].get(0), Some("one"));
    run(connection, "DROP TABLE public.dbdelve_odbc_generic");
}

/// Postgres reads a bare `current_schema` as the function even beside a
/// column by that name, and psqlODBC reads it back as that column's type, so
/// only the driver naming no base table for it stops an edit landing on the
/// row keyed `public`.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_a_function_read_as_the_key_column_is_never_a_key() {
    let connection = open();
    run(
        &connection,
        "DROP TABLE IF EXISTS public.dbdelve_odbc_niladic",
    );
    run(
        &connection,
        "CREATE TABLE public.dbdelve_odbc_niladic (\"current_schema\" name PRIMARY KEY, label text)",
    );
    run(
        &connection,
        "INSERT INTO public.dbdelve_odbc_niladic VALUES ('victim', 'v'), ('public', 'p')",
    );
    let read = run(
        &connection,
        "SELECT current_schema, label FROM public.dbdelve_odbc_niladic \
         WHERE \"current_schema\" = 'victim'",
    );
    assert_eq!(read.rows[0].get(0), Some("public"));
    assert!(read.edit.is_none());
    let reason = read.read_only_reason.unwrap_or_default();
    assert!(
        reason.starts_with("The driver does not say current_schema"),
        "{reason}"
    );
    let quoted = run(
        &connection,
        "SELECT \"current_schema\", label FROM public.dbdelve_odbc_niladic",
    );
    let edit = quoted
        .edit
        .unwrap_or_else(|| panic!("read-only: {:?}", quoted.read_only_reason));
    assert_eq!(edit.keys, [0]);
    run(&connection, "DROP TABLE public.dbdelve_odbc_niladic");
}

/// The Postgres dialect holds Read-only with a session statement; sent through
/// the bridge it must still make the server, not DBDelve, refuse the write.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_read_only_hold_is_the_servers() {
    let connection = open();
    run(&connection, "DROP TABLE IF EXISTS dbdelve_odbc_hold");
    run(&connection, "CREATE TABLE dbdelve_odbc_hold (id int)");
    connection.set_read_only(true).unwrap();
    let refused = connection.query(
        "INSERT INTO dbdelve_odbc_hold VALUES (1)",
        &CancelToken::default(),
        Fetch::default(),
    );
    connection.set_read_only(false).unwrap();
    let message = refused.expect_err("the server took a write").message;
    assert!(message.contains("read-only transaction"), "{message}");
    run(&connection, "INSERT INTO dbdelve_odbc_hold VALUES (1)");
    run(&connection, "DROP TABLE dbdelve_odbc_hold");
}

/// A timeout is the server ending the statement, not the user's Cancel, and
/// the session it happens on carries on.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_a_statement_timeout_leaves_the_session_open() {
    let connection = open_as(ExternalConfig {
        statement_timeout: 1,
        ..config()
    });
    let started = Instant::now();
    let error = connection
        .query(
            "SELECT pg_sleep(30)",
            &CancelToken::default(),
            Fetch::default(),
        )
        .expect_err("the timeout should have ended the statement");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!is_cancel(target(), &error), "{}", error.message);
    assert!(
        error.message.contains("statement timeout"),
        "{}",
        error.message
    );
    assert!(!connection.is_lost());
    assert_eq!(
        run(&connection, "SELECT 1 AS one").rows[0].get(0),
        Some("1")
    );
}

/// `nextval` is not undone by anything and each run of the statement takes one,
/// so the sequence counts how many times the server saw it.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_a_killed_bridge_is_a_reset_and_the_statement_is_not_replayed() {
    let observer = open();
    run(&observer, "DROP SEQUENCE IF EXISTS dbdelve_odbc_replay");
    run(&observer, "CREATE SEQUENCE dbdelve_odbc_replay");
    let runs = || {
        let sql = "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM dbdelve_odbc_replay";
        run(&observer, sql).rows[0].get(0).map(str::to_string)
    };

    let connection = super::Connection::open(&config()).unwrap();
    let running = {
        let connection = connection.clone();
        thread::spawn(move || {
            connection.query(
                "SELECT nextval('dbdelve_odbc_replay'), pg_sleep(30)",
                &CancelToken::default(),
                Fetch::default(),
            )
        })
    };
    let started = Instant::now();
    while runs().as_deref() != Some("1") {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the statement never reached the server"
        );
    }

    connection.host.kill();
    let error = running
        .join()
        .unwrap()
        .expect_err("the kill should have ended the statement");
    assert!(
        error
            .message
            .contains("The connection was reset: any open transaction"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .ends_with("Whether the statement that was running committed is unknown."),
        "{}",
        error.message
    );
    assert!(connection.is_lost());
    let again = connection
        .query("SELECT 1", &CancelToken::default(), Fetch::default())
        .expect_err("a reset session should stay reset");
    assert!(
        again.message.contains("The connection was reset"),
        "{}",
        again.message
    );
    assert_eq!(runs().as_deref(), Some("1"));

    // The server has not noticed its client went, and the sleep's backend
    // holds a lock the DROP would wait out.
    run(
        &observer,
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE query LIKE 'SELECT nextval(''dbdelve_odbc_replay''%'",
    );
    run(&observer, "DROP SEQUENCE dbdelve_odbc_replay");
}

/// The compose database as the bastion sees it, by service name and the port
/// inside the network. The direct attempt proves this machine cannot reach it,
/// so only a string the tunnel rewrote to its forward connects.
#[test]
#[ignore = "needs psqlODBC and the dev bastion: set dbdelve_ODBC_POSTGRES, _USER, _PASSWORD and dbdelve_SSH_CONFIG"]
fn live_external_through_a_tunnel() {
    let base = config();
    let connection = echo::with_endpoint(&base.connection, "Server=postgres;Port=5432");
    let direct = ConnectionConfig::External(ExternalConfig {
        connection: connection.clone(),
        ..config()
    });
    assert!(
        Connection::open(direct).is_err(),
        "the endpoint must be out of reach without the tunnel"
    );
    let connection = open_as(ExternalConfig {
        connection,
        ssm: None,
        ssh: crate::db::ssh::live_bastion("dbdelve-bastion"),
        ..base
    });
    let result = run(&connection, "SELECT 1 AS one");
    assert_eq!(result.rows[0].get(0), Some("1"));
}

/// The seed's keys through the bridge's `graph`, as every built-in's graph
/// test reads them: the view left out, the composite key whole and in key
/// order, and the key from `archive` drawn as a stub.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_a_schema_graph_reads_the_seeds_keys_back() {
    use crate::db::graph::seed;

    let connection = open();
    assert!(connection.draws_diagrams(target()));
    assert!(
        !target().draws_diagrams(),
        "the plugin's target never draws"
    );
    let graph = connection
        .schema_graph(&["public".into()])
        .expect("the graph should read");
    assert!(
        graph
            .tables
            .iter()
            .all(|table| table.name.as_ref() != "account_overview"),
        "a view is not drawn"
    );
    seed::assert_keys_read_back(&graph);
    let archive = connection
        .schema_graph(&["archive".into()])
        .expect("the graph should read");
    seed::assert_archive_points_at_accounts(&archive, "public");
    let both = connection
        .schema_graph(&["public".into(), "archive".into()])
        .expect("the graph should read");
    seed::assert_archive_resolves_to_accounts(&both, "public", "archive");
}

/// A lock on the catalog psqlODBC reads keys from holds the read until a
/// Cancel on its own connection, under no run's token, ends it. psqlODBC runs
/// its catalog functions on a statement of its own, which `SQLCancel` on the
/// bridge's does not reach, so the read ends at the host's cancel deadline,
/// the side plugin killed; a driver whose call the cancel reaches answers
/// it sooner.
#[test]
#[ignore = "needs a Postgres and psqlODBC: set dbdelve_ODBC_POSTGRES, _USER and _PASSWORD"]
fn live_psqlodbc_a_cancel_on_its_own_connection_ends_a_schema_graph_read() {
    use dbdelve_plugin_protocol::limits::CANCEL_DEADLINE;

    let locker = open();
    let side = open().apart().expect("a side connection should open");
    run(&locker, "BEGIN");
    run(
        &locker,
        "LOCK TABLE pg_catalog.pg_constraint IN ACCESS EXCLUSIVE MODE",
    );
    let canceller = side.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(500));
        canceller.cancel(&CancelToken::default()).unwrap();
    });
    let started = Instant::now();
    let error = side
        .schema_graph(&["public".into()])
        .expect_err("the read should be ended");
    let took = started.elapsed();
    run(&locker, "ROLLBACK");
    assert!(
        error.message == crate::db::external::CANCELLED
            || error.message.contains("did not answer a cancel"),
        "{}",
        error.message
    );
    assert!(took < CANCEL_DEADLINE + Duration::from_secs(2), "{took:?}");
}

#[test]
#[ignore = "needs a Postgres and psqlODBC"]
fn live_psqlodbc_catalog_and_session_features() {
    let mut profile = config();
    profile.options.time_zone = Some("Europe/Paris".into());
    let db = open_as(profile)
        .with_startup(vec!["SET application_name = 'odbc integration'".into()])
        .unwrap();
    assert_eq!(
        db.spelled_database(),
        run(&db, "SELECT current_database()").rows[0].get(0)
    );
    let edit = run(&db, "SELECT id, label FROM conformance").edit.unwrap();
    assert_eq!(edit.schema, "public");
    let all = crate::db::Shown::everything();
    assert!(
        db.databases(Engine::Postgres, &all)
            .unwrap()
            .current
            .is_some()
    );
    assert!(!db.routines(&all).unwrap().schemas.is_empty());
    assert!(!db.sizes(&all).unwrap().is_empty());
    assert!(!db.roles().unwrap().roles.is_empty());
    let ddl = db
        .ddl("public", "orders", crate::db::RelationKind::Table)
        .unwrap();
    assert!(
        ddl.contains("PRIMARY KEY") && ddl.contains("FOREIGN KEY"),
        "{ddl}"
    );
    let own = db.apart_unpathed().unwrap();
    let export = own.export_ddl("public", "orders").unwrap();
    assert!(!export.foreign_keys.is_empty());
    own.export_sequences("public", &["orders".into()]).unwrap();
    run(&db, "SET standard_conforming_strings TO off");
    db.set_schema(Some(r"odd\'name"));
    db.apply_schema().unwrap();
    assert!(
        run(&db, "SHOW search_path").rows[0]
            .get(0)
            .unwrap()
            .contains(r"odd\'name")
    );
    db.set_schema(Some("archive"));
    db.apply_schema().unwrap();
    for connection in [&db, &db.apart().unwrap()] {
        let result = run(
            connection,
            "SELECT current_schema(), current_setting('TimeZone'), current_setting('application_name')",
        );
        assert_eq!(result.rows[0].get(0), Some("archive"));
        assert_eq!(result.rows[0].get(1), Some("Europe/Paris"));
        assert_eq!(result.rows[0].get(2), Some("odbc integration"));
        connection.ping(&|| true).unwrap();
    }
    let other = db.on_database("postgres").unwrap();
    assert_eq!(
        run(&other, "SELECT current_database()").rows[0].get(0),
        Some("postgres")
    );
}

#[test]
#[ignore = "needs psqlODBC and PostgreSQL"]
fn live_psqlodbc_startup_runs_in_the_picked_schema_and_its_path_wins() {
    let mut profile = config();
    profile.options.schema = Some("archive".into());
    let db = open_as(profile)
        .with_startup(vec![
            "SELECT set_config('application_name', current_schema(), false)".into(),
            "SET search_path TO pg_catalog".into(),
        ])
        .unwrap();
    for connection in [&db, &db.apart().unwrap()] {
        let settings = run(
            connection,
            "SELECT current_setting('application_name'), current_setting('search_path')",
        );
        assert_eq!(settings.rows[0].get(0), Some("archive"));
        assert_eq!(settings.rows[0].get(1), Some("pg_catalog"));
        let bound = |schema| {
            connection
                .query_bound(
                    schema,
                    "SHOW search_path",
                    &CancelToken::default(),
                    Fetch::default(),
                )
                .unwrap()
        };
        let picked = bound(Some("public"));
        let path = picked.rows[0].get(0).unwrap();
        assert!(
            path.starts_with(r#""public""#) && !path.contains("pg_catalog"),
            "{path}"
        );
        assert_eq!(bound(None).rows[0].get(0), Some("pg_catalog"));
    }
}

#[test]
#[ignore = "needs psqlODBC and PostgreSQL"]
fn live_psqlodbc_read_only_precedes_startup_and_export_dates_keep_their_spelling() {
    let db = open();
    run(
        &db,
        "CREATE TEMP TABLE moments (a date, b timestamp, c timestamptz)",
    );
    run(
        &db,
        "INSERT INTO moments VALUES ('infinity', '0001-01-01 BC', '2001-01-01 12:00:00+03')",
    );
    run(&db, "SET TIME ZONE 'Asia/Kolkata'");
    let schema = run(
        &db,
        "SELECT nspname FROM pg_namespace WHERE oid = pg_my_temp_schema()",
    );
    let schema = schema.rows[0].get(0).unwrap();
    let table = db.structure(schema, "moments").unwrap();
    let sql = db
        .schema_export_read(schema, "moments", &table, String::new())
        .unwrap();
    let result = db
        .generated(&sql, &CancelToken::default(), None, None)
        .unwrap();
    assert_eq!(result.rows[0].get(0), Some("infinity"));
    assert_eq!(result.rows[0].get(1), Some("0001-01-01 00:00:00 BC"));
    assert_eq!(result.rows[0].get(2), Some("2001-01-01 14:30:00+05:30"));
    db.set_read_only(true).unwrap();
    let held = db.with_startup(vec!["SELECT set_config('application_name', current_setting('default_transaction_read_only'), false)".into()]).unwrap();
    assert_eq!(
        run(&held.apart().unwrap(), "SHOW application_name").rows[0].get(0),
        Some("on")
    );
}

#[test]
#[ignore = "needs psqlODBC and PostgreSQL"]
fn live_psqlodbc_verified_edits_detect_drift_roll_back_and_restore_isolation() {
    use crate::db::{ApplyOutcome, FetchedCell, StepKind, VerifiedStep};
    for engine in [Engine::Postgres, Engine::Generic] {
        let db = open_as(ExternalConfig {
            speaks: engine,
            ..config()
        });
        run(
            &db,
            "CREATE TEMP TABLE edits (id int PRIMARY KEY, label varchar(40) UNIQUE)",
        );
        run(
            &db,
            "INSERT INTO edits VALUES (1, 'original'), (2, 'other')",
        );
        let statement = r#"UPDATE "pg_temp"."edits" SET "label" = 'new' WHERE "id" = '1'"#;
        let step = VerifiedStep {
            sql: statement.into(),
            kind: StepKind::Update,
            reread: crate::sql::row_reread(engine, statement),
            before: vec![FetchedCell {
                column: "label".into(),
                text: Some("original".into()),
                cell_type: None,
                column_type: None,
            }],
            read_back: crate::sql::row_read(engine, statement),
            by_key: true,
        };
        let apply = |steps: &[VerifiedStep]| db.apply_verified(steps, &CancelToken::default());
        let mut duplicate = step.clone();
        duplicate.sql = statement.replace("= '1'", "= '2'");
        duplicate.before[0].text = Some("other".into());
        duplicate.reread = crate::sql::row_reread(engine, &duplicate.sql);
        duplicate.read_back = None;
        let isolation = || {
            run(&db, "SHOW transaction_isolation").rows[0]
                .get(0)
                .unwrap()
                .to_string()
        };
        let original = isolation();
        let outcome = apply(&[step.clone(), duplicate]);
        assert!(
            matches!(
                outcome,
                ApplyOutcome::Failed {
                    stage: crate::db::ApplyStage::Write(1),
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(
            run(&db, "SELECT label FROM edits WHERE id = 1").rows[0].get(0),
            Some("original")
        );
        let outcome = apply(std::slice::from_ref(&step));
        assert!(
            matches!(outcome, ApplyOutcome::Applied { affected: 1, .. }),
            "{outcome:?}"
        );
        assert!(matches!(apply(&[step]), ApplyOutcome::Drifted(_)));
        assert_eq!(isolation(), original);
    }
}

#[test]
#[ignore = "needs psqlODBC and the disposable PostgreSQL fixture"]
fn live_psqlodbc_imports_commit_or_roll_back_complete_files() {
    for engine in [Engine::Postgres, Engine::Generic] {
        let db = open_as(ExternalConfig {
            speaks: engine,
            ..config()
        });
        crate::import_rows::live_round_trip(db, engine, "public");
    }
}

#[test]
#[ignore = "needs psqlODBC and PostgreSQL"]
fn live_psqlodbc_each_result_set_has_its_own_grid_and_limit() {
    let db = open();
    let result = db.query(
        "SELECT generate_series(1, 5) AS a; SELECT 'empty' AS b WHERE false; SELECT generate_series(6, 9) AS c",
        &CancelToken::default(),
        Fetch {limit: Some(2), ..Fetch::default()}
    ).unwrap();
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.capped_from, Some(5));
    assert_eq!(result.rest.len(), 2);
    assert_eq!(result.rest[0].columns[0].name, "b");
    assert!(result.rest[0].rows.is_empty());
    assert_eq!(result.rest[1].rows[1].get(0), Some("7"));
    assert_eq!(result.rest[1].capped_from, Some(4));
    assert!(result.edit.is_none());
    let limit = crate::db::RESULT_GRID_LIMIT;
    let sql = (0..limit + 2)
        .map(|n| format!("SELECT {n} AS n"))
        .collect::<Vec<_>>()
        .join("; ");
    let results = run(&db, &sql);
    assert_eq!(results.rest.len(), limit - 1);
    assert!(
        results
            .notice
            .unwrap()
            .contains("Omitted 2 additional sets")
    );
}

#[test]
#[ignore = "needs psqlODBC and the disposable PostgreSQL fixture"]
fn live_psqlodbc_edits_binary_values() {
    crate::db::conformance::binary_edits_round_trip(&open(), target(), "public", "bytea");
}

#[test]
#[ignore = "needs psqlODBC and PostgreSQL"]
fn live_psqlodbc_parallel_queries_cancel_independently() {
    use crate::db::at_once;
    let db = open();
    let slow = "SELECT pg_sleep(1), 1";
    let runaway = "SELECT pg_sleep(30)";
    at_once::reads_overlap(
        &db,
        Engine::Postgres,
        slow,
        "INSERT INTO accounts DEFAULT VALUES",
    );
    at_once::cancel_all_on(&db, target(), runaway);
    // Both workers must remain in flight through the helper's two readiness checks.
    at_once::cancel_one_on(&db, target(), runaway, "SELECT pg_sleep(6), 1");
}

#[test]
#[ignore = "needs psqlODBC and the disposable PostgreSQL fixture with CREATEROLE"]
fn live_psqlodbc_role_and_grant_changes_are_atomic_and_separate() {
    use crate::db::ApartOutcome;
    let db = open();
    let name = format!(
        "dbdelve_odbc_test_{}",
        run(&db, "SELECT pg_backend_pid()").rows[0].get(0).unwrap()
    );
    let change = |sql: &str| db.generated_apart(sql, &CancelToken::alongside());
    let grant = |sql: &str| db.generated_apart_settled(sql, &CancelToken::alongside());
    let create = format!(r#"CREATE ROLE "{name}" NOLOGIN;"#);
    assert!(change("SELECT 1").is_err());
    assert!(change(&format!("{create}\n{create}")).is_err());
    assert!(db.roles().unwrap().role(&name).is_none());
    run(&db, "BEGIN");
    change(&create).unwrap();
    run(&db, "ROLLBACK");
    assert!(db.roles().unwrap().role(&name).is_some());
    let give = format!(r#"GRANT SELECT ON TABLE "public"."orders" TO "{name}";"#);
    let take = format!(r#"REVOKE SELECT ON TABLE "public"."orders" FROM "{name}";"#);
    let check = || {
        run(
            &db,
            &format!("SELECT has_table_privilege('{name}', 'public.orders', 'SELECT')::int"),
        )
        .rows[0]
            .get(0)
            .unwrap()
            .to_string()
    };
    let failed = format!(
        r#"{give}
GRANT SELECT ON TABLE "public"."{name}_missing" TO "{name}";"#
    );
    assert!(matches!(grant(&failed), ApartOutcome::Failed(_)));
    assert_eq!(check(), "0");
    assert!(matches!(grant(&give), ApartOutcome::Applied));
    assert_eq!(check(), "1");
    assert!(matches!(grant(&take), ApartOutcome::Applied));
    run(&db, &format!(r#"DROP ROLE "{name}""#));
}
