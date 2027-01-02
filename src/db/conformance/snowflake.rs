use super::{COLUMNS, Fixture, Subject, sql_find, sql_read};
use crate::db::{Connection, ConnectionConfig, Engine, SnowflakeConfig, Target};

const LIVE: &str = "requires a Snowflake account configured through DBDELVE_SNOWFLAKE_*";

/// ACCOUNT, USER, PRIVATE_KEY (an absolute path) and DATABASE are required;
/// PRIVATE_KEY_PASSPHRASE, WAREHOUSE, ROLE and HOST are taken when set.
pub(in crate::db) fn live_config() -> SnowflakeConfig {
    let required = |name: &str| {
        std::env::var(format!("DBDELVE_SNOWFLAKE_{name}")).unwrap_or_else(|_| panic!("{LIVE}"))
    };
    let optional = |name: &str| std::env::var(format!("DBDELVE_SNOWFLAKE_{name}")).ok();
    SnowflakeConfig {
        account: required("ACCOUNT"),
        host: optional("HOST"),
        user: required("USER"),
        private_key: required("PRIVATE_KEY"),
        passphrase: optional("PRIVATE_KEY_PASSPHRASE").unwrap_or_default(),
        database: required("DATABASE"),
        warehouse: optional("WAREHOUSE"),
        role: optional("ROLE"),
        statement_timeout: 0,
        schema: None,
    }
}

pub(super) fn conformance_subject() -> Subject {
    const SCHEMA: &str = "DBDELVE_CONFORMANCE";
    Subject {
        connection: Connection::open(ConnectionConfig::Snowflake(live_config()))
            .expect("connection should open"),
        target: Target::built_in(Engine::Snowflake),
        schema: SCHEMA,
        relation: "conformance",
        key: "id",
        columns: &COLUMNS,
        read: sql_read(Engine::Snowflake, SCHEMA),
        endless_rows: Some(200_000),
        endless: "SELECT SEQ4(), RANDSTR(64, RANDOM()) FROM TABLE(GENERATOR(ROWCOUNT => 200000))",
        runaway: "CALL SYSTEM$WAIT(60)",
        read_only_refusal: "",
        fixture: Some(Fixture {
            types: &[
                "number(38,0)",
                "varchar",
                "number(38,0)",
                "number(10,2)",
                "float",
                "number(1,0)",
                "date",
                "timestamp_ntz",
                "binary",
            ],
            renders: &[("bytes", 0, "00FF"), ("bytes", 1, "DEADBEEF")],
            find: Box::new(|key| sql_find(Engine::Snowflake, SCHEMA, key)),
        }),
        _guard: None,
    }
}

// The SQL API completes a statement before delivering the first partition.
// A capped query can therefore report an exact total. Neither a transaction
// nor a server read-only switch persists across requests.
super::driver_suite!(
    "requires DBDELVE_SNOWFLAKE_* and dev/snowflake/conformance.sql",
    query_round_trip,
    types_render_as_expected,
    row_limit_drains_an_ineligible_read,
    generated_writes_round_trip,
    generated_reads_run,
    schema_selection_on_stateless_requests,
);

pub(super) fn schema_selection_on_stateless_requests(subject: &Subject) {
    use crate::db::{CancelToken, Fetch};

    let db = &subject.connection;
    let err = db
        .query(
            "USE SCHEMA INFORMATION_SCHEMA",
            &CancelToken::default(),
            Fetch::default(),
        )
        .expect_err("the SQL API refuses USE");
    assert!(err.message.contains("USE"), "{err}");
    // Selection is local and must follow clones into subsequent user calls.
    for schema in ["INFORMATION_SCHEMA", subject.schema] {
        db.clone().set_schema(Some(schema));
        let shown = subject.run(
            "schema selection",
            "SELECT CURRENT_SCHEMA()",
            Fetch::default(),
        );
        assert_eq!(shown.rows[0].get(0), Some(schema));
    }
    let read = subject.read("unenforced keys");
    assert!(
        read.edit.is_none(),
        "a declared Snowflake key is not unique"
    );
}
