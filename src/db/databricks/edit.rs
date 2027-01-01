//! Unity Catalog keys are informational. Only a complete row of a Delta
//! table can be matched, with the count in the write's own snapshot.
use super::*;
use crate::db::{EditTarget, Engine, RowMatch, UpdateSpelling};
use crate::sql::{self, Projected};

const ENGINE: Engine = Engine::Databricks;
const WHOLE: &str = "Select every column of one Delta table once to edit its rows.";
const VERIFY: &str = "DBDelve could not verify an unmasked Delta table without row filters.";
const DESCRIBE: &str = "
SELECT c.column_name, c.full_data_type, c.is_generated, c.is_identity
FROM information_schema.tables t JOIN information_schema.columns c
USING (table_catalog, table_schema, table_name)
WHERE t.table_catalog = current_catalog() AND t.table_schema = :schema_name
AND t.table_name = :table_name AND t.table_type IN ('MANAGED', 'EXTERNAL')
AND t.data_source_format = 'DELTA'
AND NOT EXISTS (SELECT 1 FROM information_schema.column_masks m
 WHERE m.table_catalog = t.table_catalog AND m.table_schema = t.table_schema AND m.table_name = t.table_name)
AND NOT EXISTS (SELECT 1 FROM information_schema.row_filters f
 WHERE f.table_catalog = t.table_catalog AND f.table_schema = t.table_schema AND f.table_name = t.table_name)
ORDER BY c.ordinal_position";

impl Connection {
    pub(super) fn read(
        &self,
        schema: Option<&str>,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let mut result = self.submit(self.config.statement(schema, sql), cancel, fetch, false)?;
        if !fetch.skip_edit_target && !result.columns.is_empty() {
            match self.target(schema, sql, &result.columns, cancel) {
                Ok(edit) => result.edit = Some(edit),
                Err(reason) => result.read_only_reason = Some(reason.into()),
            }
        }
        Ok(result)
    }

    fn target(
        &self,
        bound: Option<&str>,
        sql: &str,
        columns: &[Column],
        cancel: &CancelToken,
    ) -> Result<EditTarget, &'static str> {
        let (read, _) = sql::table_read_or_why(ENGINE, sql).map_err(sql::Unread::reason)?;
        let (schema, table) = match read.table.as_slice() {
            [table] => (
                bound.ok_or("Choose a schema or qualify the table to edit its rows.")?,
                table,
            ),
            [schema, table] => (schema.as_str(), table),
            [catalog, schema, table] if catalog.eq_ignore_ascii_case(&self.config.catalog) => {
                (schema.as_str(), table)
            }
            _ => return Err("Only rows in the connected catalog can be edited."),
        };
        if sql::queued_statements(ENGINE, sql, None).len() != 1
            || !(read.columns == [Projected::Every]
                || read.columns.len() == columns.len()
                    && read.columns.iter().zip(columns).all(
                        |(item, col)| matches!(item, Projected::Column(name) if name == &col.name),
                    ))
        {
            return Err(WHOLE);
        }
        if schema.contains('`')
            || table.contains('`')
            || columns.iter().any(|c| c.name.contains('`'))
        {
            return Err("Databricks grid edits do not support names containing backticks.");
        }
        let mut body = self.config.statement(None, DESCRIBE);
        body["parameters"] =
            json!([{"name":"schema_name","value":schema},{"name":"table_name","value":table}]);
        let described = self
            .submit(body, cancel, Fetch::default(), false)
            .map_err(|_| VERIFY)?;
        target(schema, table, columns, &described.rows)
    }

    pub(super) fn writes(&self, sql: &str, cancel: &CancelToken) -> Result<QueryResult, DbError> {
        let statements = sql::generated_writes(ENGINE, sql)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error("Databricks could not verify this grid write."))?;
        let start = Instant::now();
        for (index, statement) in statements.iter().enumerate() {
            let result = self.submit(
                self.config.statement(None, statement),
                cancel,
                Fetch::default(),
                true,
            );
            let mut failure = match result {
                Ok(result) if result.rows_affected == Some(1) => continue,
                Ok(result) if result.rows_affected == Some(0) => error(
                    "No row changed. The original values are missing or match more than one row.",
                ),
                Ok(_) => error(
                    "Databricks succeeded but did not confirm exactly one affected row. Check the table and warehouse query history before retrying.",
                ),
                Err(err) => err,
            };
            if failure.lost_reply() || failure.stopped_waiting() {
                failure
                    .message
                    .push_str(" Check the table and warehouse query history before retrying.");
            }
            if index > 0 {
                failure.message.push_str(&format!(
                    " Statement {} of {} stopped the batch. Earlier statements already committed.",
                    index + 1,
                    statements.len()
                ));
            }
            return Err(failure);
        }
        Ok(QueryResult {
            rows_affected: Some(statements.len() as u64),
            elapsed: start.elapsed(),
            ..QueryResult::default()
        })
    }
}

fn target(
    schema: &str,
    table: &str,
    columns: &[Column],
    rows: &[Row],
) -> Result<EditTarget, &'static str> {
    if rows.is_empty() {
        return Err(VERIFY);
    }
    if columns.len() != rows.len() {
        return Err(WHOLE);
    }
    let mut described = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        if described
            .insert(row.get(0).ok_or(VERIFY)?.to_ascii_lowercase(), row)
            .is_some()
        {
            return Err(VERIFY);
        }
    }
    let mut fixed = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        let row = described
            .remove(&column.name.to_ascii_lowercase())
            .ok_or(WHOLE)?;
        let data_type = row.get(1).ok_or(VERIFY)?;
        if !column
            .data_type
            .as_ref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case(data_type))
            || !matches!(
                data_type.to_ascii_uppercase().as_str(),
                "BOOLEAN" | "TINYINT" | "SMALLINT" | "INT" | "BIGINT" | "STRING" | "DATE"
            )
        {
            return Err(
                "A column cannot be matched exactly. Databricks edits require only integer, Boolean, STRING or DATE columns.",
            );
        }
        if !matches!(row.get(2), Some("NO" | "NEVER")) || row.get(3) != Some("NO") {
            fixed.push(index);
        }
    }
    Ok(EditTarget {
        schema: schema.into(),
        table: table.into(),
        columns: columns.iter().map(|col| Some(col.name.clone())).collect(),
        keys: (0..columns.len()).collect(),
        row_match: RowMatch::EveryColumn { fixed },
        update: UpdateSpelling::Update,
    })
}

#[test]
fn missing_repeated_or_unsupported_columns_never_make_a_partial_key() {
    let column = |name: &str, kind: &str| Column {
        name: name.into(),
        data_type: Some(kind.into()),
    };
    let describe = |name, kind, identity| {
        Row::new([Some(name), Some(kind), Some("NO"), Some(identity)]).unwrap()
    };
    let rows = [
        describe("id", "bigint", "YES"),
        describe("name", "string", "NO"),
    ];
    let id = column("id", "BIGINT");
    let name = column("name", "STRING");
    let target = |cols: &[Column], rows: &[Row]| target("s", "t", cols, rows);
    assert!(target(std::slice::from_ref(&id), &rows).is_err());
    assert!(target(&[id.clone(), id.clone()], &rows).is_err());
    assert!(target(&[column("id", "STRING"), name.clone()], &rows).is_err());
    assert!(target(&[column("data", "MAP")], &[describe("data", "MAP", "NO")]).is_err());
    let edit = target(&[name, id], &rows).unwrap();
    assert_eq!(edit.keys, [0, 1]);
    assert_eq!(edit.row_match, RowMatch::EveryColumn { fixed: vec![1] });
}
