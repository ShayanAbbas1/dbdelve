use super::{Fixture, Subject, sql_find};
use crate::db::{
    CancelToken, ConnectionConfig, DatabricksConfig, Engine, Fetch, Target, databricks::Connection,
};

pub(in crate::db) fn live_config() -> DatabricksConfig {
    let required = |key| {
        std::env::var(key)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| panic!("Set {key} for the live warehouse test"))
    };
    let config = DatabricksConfig {
        host: required("DATABRICKS_HOST"),
        token: required("DATABRICKS_TOKEN"),
        warehouse_id: required("DATABRICKS_WAREHOUSE_ID"),
        catalog: required("DATABRICKS_CATALOG"),
        statement_timeout: 120,
        ..Default::default()
    };

    config.validate_target().expect("Databricks workspace");
    #[cfg(feature = "native-databricks")]
    assert!(
        crate::db::databricks_mock::port(&config).is_none(),
        "Live tests require HTTPS"
    );
    config
}

pub(in crate::db) fn test_schema() -> String {
    let schema = std::env::var("DATABRICKS_TEST_SCHEMA").expect("Set DATABRICKS_TEST_SCHEMA");
    assert!(
        schema.starts_with("dbdelve_qa_")
            && schema
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    );
    schema
}

pub(in crate::db) struct DropTable<'a>(pub(in crate::db) &'a Connection, pub(in crate::db) String);
impl Drop for DropTable<'_> {
    fn drop(&mut self) {
        let _ = self.0.query_with(
            &format!("DROP TABLE {}", self.1),
            &CancelToken::default(),
            Fetch::default(),
        );
    }
}

fn conformance_subject() -> Subject {
    // One disposable schema per live test process. Subject stores names with
    // the same lifetime as its static fixtures on the other engines.
    static SCHEMA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let schema = SCHEMA.get_or_init(test_schema).as_str();
    let engine = Engine::Databricks;
    let table = engine.qualified(schema, "conformance");
    Subject {
        connection: crate::db::Connection::open(ConnectionConfig::Databricks(live_config()))
            .unwrap(),
        target: Target::built_in(engine),
        schema,
        relation: "conformance",
        key: "id",
        columns: &["id", "label"],
        read: format!("SELECT id, label FROM {table} WHERE id < 900 ORDER BY id"),
        endless_rows: None,
        endless: "SELECT id FROM range(100000)",
        runaway: "SELECT SUM(SIN(id)) FROM range(100000000000)",
        read_only_refusal: "",
        fixture: Some(Fixture {
            types: &["BIGINT", "STRING"],
            renders: &[],
            find: Box::new(move |key| sql_find(engine, schema, key)),
        }),
        _guard: None,
    }
}

super::driver_suite!(
    "requires an authorized SQL warehouse and dev/databricks/conformance.sql",
    row_limit_drains_an_ineligible_read,
    delta_grid_edits,
);

pub(super) fn delta_grid_edits(subject: &Subject) {
    let schema = subject.schema;
    let crate::db::Connection::Databricks(connection) = &subject.connection else {
        unreachable!()
    };
    use crate::{result_grid::NewValue, sql};
    let cancel = CancelToken::default();
    let query = |sql: &str| {
        connection
            .query_with(sql, &cancel, Fetch::default())
            .unwrap()
    };
    let send = |sql: &str| connection.generated(sql, &cancel, Fetch::default());
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let table = format!("grid_{nonce}");
    let name = format!("{schema}.{table}");
    query(&format!(
        "CREATE TABLE {name} (id BIGINT, name STRING) USING DELTA"
    ));
    let _drop = DropTable(connection, name.clone());
    let engine = Engine::Databricks;
    query(&format!(
        "INSERT INTO {name} VALUES (1, 'Ada'), (2, NULL), (2, NULL)"
    ));
    let read = format!("SELECT * FROM {name} ORDER BY id");
    let rows = query(&read);
    assert!(rows.edit.is_some(), "{:?}", rows.read_only_reason);
    let update = sql::update_row(
        engine,
        schema,
        &table,
        &[("name", NewValue::Value(r"O'Neil\a".into()))],
        &[("id", "1"), ("name", "Ada")],
        &[],
    )
    .unwrap();
    assert_eq!(send(&update).unwrap().rows_affected, Some(1));
    assert!(
        send(&update)
            .unwrap_err()
            .message
            .contains("No row changed")
    );
    let duplicate =
        sql::delete_row_matching(engine, schema, &table, &[("id", "2")], &["name"], &[]).unwrap();
    assert!(
        send(&duplicate)
            .unwrap_err()
            .message
            .contains("No row changed")
    );
    let rows = query(&read);
    assert_eq!(rows.rows.len(), 3);
    assert_eq!(rows.rows[0].get(1), Some(r"O'Neil\a"));
    let delete = sql::delete_row(
        engine,
        schema,
        &table,
        &[("id", "1"), ("name", r"O'Neil\a")],
        &[],
    )
    .unwrap();
    assert_eq!(send(&delete).unwrap().rows_affected, Some(1));
    assert_eq!(query(&read).rows.len(), 2);
}
