use crate::db::{ConnectionConfig, conformance::Subject};

pub(in crate::db) const RUNAWAY: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                       SELECT count(*) FROM r";

pub(super) fn conformance_subject() -> Subject {
    file_subject(ConnectionConfig::Turso {
        path: std::env::var("dbdelve_TURSO_PATH").expect("dbdelve_TURSO_PATH is required"),
        statement_timeout: 0,
    })
}

pub(in crate::db) fn file_subject(config: ConnectionConfig) -> Subject {
    use crate::db::conformance::{COLUMNS, Fixture, sql_find, sql_read};
    let engine = config.engine();
    Subject {
        target: config.target(),
        connection: crate::db::Connection::open(config).expect("connection should open"),
        schema: "main",
        relation: "conformance",
        key: "id",
        columns: &COLUMNS,
        read: sql_read(engine, "main"),
        endless_rows: None,
        endless: "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
                  SELECT i FROM n",
        runaway: RUNAWAY,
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
            find: Box::new(move |key| sql_find(engine, "main", key)),
        }),
        _guard: None,
    }
}

super::driver_suite!(
    "requires a Turso database file configured through dbdelve_TURSO_PATH, a copy of the SQLite development database",
    query_round_trip,
    types_render_as_expected,
    row_limit_stops_an_eligible_read,
    row_limit_drains_an_ineligible_read,
    capped_read_keeps_the_users_transaction,
    read_only_session_refuses_a_write,
    generated_writes_round_trip,
    generated_draft_round_trip,
    verified_draft_round_trip,
);
