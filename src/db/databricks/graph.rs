//! Unity Catalog keys are declarations. The warehouse does not enforce them.
use super::*;
use crate::db::{SchemaGraph, assemble_schema_graph};

const COLUMNS: &str = "
SELECT c.table_schema, c.table_name, c.column_name, c.full_data_type AS data_type,
       lower(c.is_nullable) AS nullable
FROM information_schema.columns c
JOIN information_schema.tables t
  ON (t.table_catalog, t.table_schema, t.table_name) =
     (c.table_catalog, c.table_schema, c.table_name)
WHERE c.table_catalog = current_catalog() AND c.table_schema IN ({schemas})
  AND t.table_type NOT IN ('VIEW', 'MATERIALIZED_VIEW')
ORDER BY c.table_schema, c.table_name, c.ordinal_position";

const UNIQUE_KEYS: &str = "
SELECT k.table_schema, k.table_name, k.constraint_name, k.column_name,
       CASE WHEN t.constraint_type = 'PRIMARY KEY' THEN 'primary' ELSE 'unique' END AS key_kind
FROM information_schema.key_column_usage k
JOIN information_schema.table_constraints t
  ON (t.constraint_catalog, t.constraint_schema, t.constraint_name) =
     (k.constraint_catalog, k.constraint_schema, k.constraint_name)
WHERE k.table_catalog = current_catalog() AND k.table_schema IN ({schemas})
  AND t.constraint_type IN ('PRIMARY KEY', 'UNIQUE')
ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position";

const FOREIGN_KEYS: &str = "
SELECT k.table_schema, k.table_name, k.constraint_name, k.column_name,
       p.table_schema AS referenced_schema, p.table_name AS referenced_table,
       p.column_name AS referenced_column
FROM information_schema.key_column_usage k
JOIN information_schema.referential_constraints r
  ON (r.constraint_catalog, r.constraint_schema, r.constraint_name) =
     (k.constraint_catalog, k.constraint_schema, k.constraint_name)
JOIN information_schema.key_column_usage p
  ON (p.constraint_catalog, p.constraint_schema, p.constraint_name) =
     (r.unique_constraint_catalog, r.unique_constraint_schema, r.unique_constraint_name)
 AND p.ordinal_position = coalesce(k.position_in_unique_constraint, k.ordinal_position)
WHERE k.table_catalog = current_catalog() AND k.table_schema IN ({schemas})
  AND p.table_catalog = current_catalog()
ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position";

impl Connection {
    pub(in crate::db) fn schema_graph(
        &self,
        schemas: &[String],
        cancel: &CancelToken,
    ) -> Result<SchemaGraph, DbError> {
        let names: Vec<_> = (0..schemas.len()).map(|i| format!("schema_{i}")).collect();
        let markers = names
            .iter()
            .map(|name| format!(":{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let parameters: Vec<_> = names
            .iter()
            .zip(schemas)
            .map(|(name, schema)| json!({"name":name, "value":schema}))
            .collect();
        let read = |template: &str| {
            let mut body = self
                .config
                .statement(None, &template.replace("{schemas}", &markers));
            body["parameters"] = json!(parameters);
            self.submit(body, cancel, Fetch::default(), false)
        };
        assemble_schema_graph(
            schemas,
            &read(COLUMNS)?,
            &read(UNIQUE_KEYS)?,
            &read(FOREIGN_KEYS)?,
        )
    }
}
