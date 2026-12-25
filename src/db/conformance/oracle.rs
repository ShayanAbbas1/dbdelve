use super::{COLUMNS, Fixture, Subject, sql_find, sql_read};
use crate::db::{CancelToken, Connection, ConnectionConfig, Engine, Fetch, ServerConfig, Target};

pub(in crate::db) fn live_config() -> ServerConfig {
    let url = std::env::var("dbdelve_ORACLE_URL").expect("dbdelve_ORACLE_URL is required");
    crate::db::server_from_url(&url, "Oracle").expect("dbdelve_ORACLE_URL parses")
}

pub(super) fn conformance_subject() -> Subject {
    Subject {
        connection: Connection::open(ConnectionConfig::Oracle(live_config()))
            .expect("connection should open"),
        target: Target::built_in(Engine::Oracle),
        schema: "DBDELVE",
        relation: "conformance",
        key: "id",
        columns: &COLUMNS,
        read: sql_read(Engine::Oracle, "DBDELVE"),
        endless_rows: Some(9),
        endless: r#"SELECT a."id" FROM "conformance" a CROSS JOIN "conformance" b"#,
        runaway: "BEGIN DBMS_SESSION.SLEEP(30); END",
        read_only_refusal: "",
        fixture: Some(Fixture {
            types: &[
                "NUMBER(10)",
                "VARCHAR2(120)",
                "NUMBER(20)",
                "NUMBER(10,2)",
                "BINARY_DOUBLE",
                "NUMBER(1)",
                "DATE",
                "TIMESTAMP(3)",
                "RAW(8)",
            ],
            renders: &[
                ("fraction", 0, "12.5"),
                ("day", 0, "2024-02-29T00:00:00"),
                ("day", 1, "1999-12-31T00:00:00"),
                ("moment", 0, "2024-02-29T12:34:56"),
                ("moment", 1, "1999-12-31T23:59:59"),
            ],
            find: Box::new(|key| sql_find(Engine::Oracle, "DBDELVE", key)),
        }),
        _guard: None,
    }
}

// Oracle DML stays pending until the user commits. A capped SELECT must
// preserve that transaction, including isolation from a second query lane.
pub(super) fn pending_writes_roll_back(subject: &Subject) {
    let scenario = "pending_writes_roll_back";
    let update = subject.run(
        scenario,
        r#"UPDATE "conformance" SET "label" = 'pending' WHERE "id" = 1"#,
        Fetch::default(),
    );
    assert_eq!(update.rows_affected, Some(1));
    assert!(update.notice.is_some());
    let result = subject.run(
        scenario,
        &subject.read,
        Fetch {
            limit: Some(1),
            reads_only: true,
            ..Fetch::default()
        },
    );
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get(1), Some("pending"));
    let side = subject.connection.apart().unwrap();
    let lookup = sql_find(Engine::Oracle, subject.schema, "1");
    let visible = side
        .query(&lookup, &CancelToken::default(), Fetch::default())
        .unwrap();
    assert_eq!(visible.rows[0].get(0), Some("alpha"));
    subject
        .connection
        .generated("ROLLBACK", &CancelToken::default(), None, None)
        .unwrap();
    assert_eq!(subject.label_of(scenario, "1"), [Some("alpha".into())]);
}

super::driver_suite!(
    "requires dbdelve_ORACLE_URL pointing at the seeded Oracle database",
    query_round_trip,
    types_render_as_expected,
    row_limit_stops_an_eligible_read,
    row_limit_drains_an_ineligible_read,
    pending_writes_roll_back,
);
