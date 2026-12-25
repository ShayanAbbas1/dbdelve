//! Databricks SQL Statement Execution over HTTPS. Each submission carries its
//! catalog and schema: the API does not provide a persistent SQL session.
use super::{DbError, plain_error};

#[cfg(feature = "native-databricks")]
mod native;
#[cfg(not(feature = "native-databricks"))]
pub(super) use super::remote::Databricks as Connection;
#[cfg(feature = "native-databricks")]
pub use native::Connection;
#[cfg(all(test, feature = "native-databricks"))]
pub(crate) use native::mock;

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DatabricksConfig {
    pub host: String,
    pub warehouse_id: String,
    pub token: String,
    pub catalog: String,
    pub schema: Option<String>,
    pub statement_timeout: u32,
}

impl std::fmt::Debug for DatabricksConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabricksConfig").finish_non_exhaustive()
    }
}

pub fn normalize_host(input: &str) -> String {
    let host = input.trim().trim_end_matches('/');
    host.strip_prefix("https://")
        .unwrap_or(host)
        .to_ascii_lowercase()
}

fn error(message: &str) -> DbError {
    plain_error(message.to_owned())
}
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl DatabricksConfig {
    pub fn validate_target(&self) -> Result<(), DbError> {
        let host = normalize_host(&self.host);
        if !host.contains('.')
            || host.len() > 253
            || !host.split('.').all(|part| {
                valid_id(part) && part.len() <= 63 && !part.starts_with('-') && !part.ends_with('-')
            })
        {
            return Err(error(
                "Enter the Databricks workspace hostname without a path or port.",
            ));
        }
        if !valid_id(&self.warehouse_id) || self.catalog.trim().is_empty() {
            return Err(error("Enter a SQL warehouse ID and catalog."));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        CancelToken, Fetch,
        conformance::databricks::{DropTable, live_config, test_schema},
    };

    #[cfg(remote_drivers)]
    #[test]
    fn a_driver_login_preserves_the_warehouse_and_redacts_the_token() {
        let config = DatabricksConfig {
            host: "workspace.example.org".into(),
            warehouse_id: "warehouse-1".into(),
            token: "synthetic-secret".into(),
            schema: Some("schema".into()),
            catalog: "catalog".into(),
            statement_timeout: 19,
        };
        let data = rmp_serde::to_vec_named(&config).unwrap();
        let restored: DatabricksConfig = rmp_serde::from_slice(&data).unwrap();
        assert_eq!(restored, config);
        assert!(!format!("{restored:?}").contains(&config.token));
    }

    #[test]
    #[ignore = "needs a disposable Unity Catalog schema and a writable SQL warehouse"]
    fn live_databricks_import_and_diagram() {
        use crate::db::{Engine, Target};
        use crate::import_rows::{Format, Options, Plan, Step, TargetColumn, prepare, send};
        use crate::sql::Mode;
        let schema = test_schema();
        let connection = live_connection();
        let cancel = CancelToken::default();
        let query = |sql: &str| {
            connection
                .query_with(sql, &cancel, Fetch::default())
                .unwrap()
        };
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let people = format!("people_{nonce}");
        let orders = format!("orders_{nonce}");
        let parent = format!("{schema}.{people}");
        let child = format!("{schema}.{orders}");
        query(&format!(
            "CREATE TABLE {parent} (id BIGINT NOT NULL PRIMARY KEY, name STRING) USING DELTA"
        ));
        let _parent = DropTable(&connection, parent.clone());
        query(&format!(
            "CREATE TABLE {child} (buyer BIGINT, FOREIGN KEY (buyer) REFERENCES {parent}(id)) USING DELTA"
        ));
        let _child = DropTable(&connection, child);
        let engine = Engine::Databricks;
        let structure = connection
            .structure_cancellable(&schema, &people, &cancel)
            .unwrap();
        let columns = TargetColumn::from_structure(&structure, engine);
        let csv = b"id,name\n3,O'Neil\\a\n4,\n";
        let options = Options::detected(Format::Csv, csv);
        let checked = prepare(csv, &options, &columns, None, engine)
            .unwrap()
            .checked;
        assert!(checked.problems.is_empty());
        let plan = Plan::new(
            engine,
            schema.clone(),
            people.clone(),
            checked,
            &options,
            false,
        );
        let sql = plan.sql(Step::Chunk(0)).unwrap();
        let own = crate::db::Connection::Databricks(connection.clone())
            .apart()
            .unwrap();
        send(
            &own,
            Target::built_in(engine),
            &sql,
            Mode::ReadWrite,
            &[],
            &cancel,
        )
        .unwrap();
        let result = query(&format!("SELECT id,name FROM {parent} ORDER BY id"));
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0].get(1), Some(r"O'Neil\a"));
        assert_eq!(result.rows[1].get(1), None);
        let graph = own.schema_graph(&[schema]).unwrap();
        assert!(graph.keys.iter().any(|key| {
            graph.tables[key.table as usize].name.as_ref() == orders &&
            matches!(&key.referenced, crate::db::KeyTarget::Table{table,..} if graph.tables[*table as usize].name.as_ref() == people)
        }));
    }

    fn live_connection() -> Connection {
        Connection::open(&live_config()).expect("warehouse connection")
    }

    #[test]
    #[ignore = "requires an authorized Databricks SQL warehouse"]
    fn live_databricks_catalog_columns_and_schema() {
        let connection = live_connection();
        let cancel = CancelToken::default();
        let catalog = connection.catalog_cancellable(&cancel).unwrap();
        let schema = catalog
            .schemas
            .iter()
            .find(|s| s.name == "information_schema")
            .expect("catalog information schema");
        assert!(schema.relations.iter().any(|r| r.name == "tables"));
        let structure = connection
            .structure_cancellable(&schema.name, "tables", &cancel)
            .unwrap();
        assert!(
            structure
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case("table_catalog"))
        );
        connection.set_schema(Some(&schema.name));
        let result = connection
            .query_with(
                "SELECT current_catalog(), current_schema(), CAST(NULL AS STRING)",
                &cancel,
                Fetch::default(),
            )
            .unwrap();
        assert!(
            result.rows[0]
                .get(0)
                .unwrap()
                .eq_ignore_ascii_case(&live_config().catalog)
        );
        assert_eq!(result.rows[0].get(1), Some(schema.name.as_str()));
        assert_eq!(result.rows[0].get(2), None);
        let rows = connection
            .query_with(
                "SELECT table_name FROM tables WHERE table_catalog = current_catalog() LIMIT 1",
                &cancel,
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(rows.rows.len(), 1);
    }

    #[test]
    #[ignore = "requires an authorized Databricks SQL warehouse"]
    fn live_databricks_cancel_and_reuse() {
        // An already cancelled run must never get sent. Cancellation of an
        // active statement is covered by cancel_stops_a_long_query.
        let db = live_connection();
        let cancelled = CancelToken::default();
        cancelled.ask();
        assert!(
            db.query_with("SELECT 1", &cancelled, Fetch::default())
                .is_err()
        );
        let result = db
            .query_with("SELECT 2", &CancelToken::default(), Fetch::default())
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("2"));
    }
}
