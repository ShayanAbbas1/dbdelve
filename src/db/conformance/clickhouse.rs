use crate::db::{Engine, ServerConfig};

pub(in crate::db) fn live_config() -> ServerConfig {
    let url = std::env::var("dbdelve_CLICKHOUSE_URL").expect("dbdelve_CLICKHOUSE_URL is required");
    crate::db::server_from_url(&url, "ClickHouse").expect("dbdelve_CLICKHOUSE_URL should parse")
}

pub(in crate::db) const RUNAWAY: &str =
    "SELECT sleepEachRow(1) FROM numbers(60) SETTINGS max_block_size = 1";

pub(super) fn conformance_subject() -> crate::db::conformance::Subject {
    use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
    Subject {
        connection: crate::db::Connection::open(crate::db::ConnectionConfig::ClickHouse(
            live_config(),
        ))
        .expect("connection should open"),
        target: crate::db::Target::built_in(Engine::ClickHouse),
        schema: "dbdelve_dev",
        relation: "conformance",
        key: "id",
        columns: &COLUMNS,
        read: sql_read(Engine::ClickHouse, "dbdelve_dev"),
        endless_rows: None,
        endless: "SELECT number FROM system.numbers",
        runaway: RUNAWAY,
        read_only_refusal: "readonly mode",
        fixture: Some(Fixture {
            types: &[
                "Int32",
                "String",
                "Nullable(Int64)",
                "Nullable(Decimal(10, 2))",
                "Nullable(Float64)",
                "Nullable(Bool)",
                "Nullable(Date)",
                "Nullable(DateTime('UTC'))",
                "Nullable(String)",
            ],
            renders: &[
                ("fraction", 0, "12.5"),
                ("flag", 0, "true"),
                ("flag", 1, "false"),
            ],
            find: Box::new(|key| sql_find(Engine::ClickHouse, "dbdelve_dev", key)),
        }),
        _guard: None,
    }
}

super::driver_suite!(
    "requires the repository development database configured through dbdelve_CLICKHOUSE_URL",
    query_round_trip,
    types_render_as_expected,
    row_limit_stops_an_eligible_read,
    row_limit_drains_an_ineligible_read,
    read_only_session_refuses_a_write,
    generated_writes_round_trip,
    guard_refuses_ambiguous_edits,
);

// ClickHouse cannot roll back a draft. Its generated write must count the
// original row before allowing a mutation to reach the server.
pub(super) fn guard_refuses_ambiguous_edits(subject: &super::Subject) {
    use crate::db::{CancelToken, Fetch};
    use crate::sql;

    let table = format!("parity_{}", std::process::id());
    let name = Engine::ClickHouse.qualified(subject.schema, &table);
    let run = |sql: &str| subject.run("guard_refuses_ambiguous_edits", sql, Fetch::default());
    run(&format!(
        "CREATE TABLE {name} (id UInt32, label String) ENGINE = MergeTree ORDER BY id"
    ));
    let _cleanup = super::Cleanup {
        connection: &subject.connection,
        statements: vec![format!("DROP TABLE {name}")],
        rollback: false,
        read_write: false,
    };
    run(&format!(
        "INSERT INTO {name} VALUES (1, 'same'), (1, 'same')"
    ));
    let remove = sql::delete_row(
        Engine::ClickHouse,
        subject.schema,
        &table,
        &[("id", "1"), ("label", "same")],
        &[
            ("id".into(), "UInt32".into()),
            ("label".into(), "String".into()),
        ],
    )
    .unwrap();
    assert!(sql::is_generated_write_on(Engine::ClickHouse, &remove));
    let err = subject
        .connection
        .generated(&remove, &CancelToken::default(), None, None)
        .unwrap_err();
    assert!(
        err.message.contains("2 rows have exactly these values"),
        "{err}"
    );
    assert_eq!(
        run(&format!("SELECT count() FROM {name}")).rows[0].get(0),
        Some("2")
    );
}
