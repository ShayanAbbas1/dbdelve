//! Table duplication stays on the server.
use crate::db::{ColumnDefinition, Connection, Driver, Engine, Target};

impl Target {
    pub(crate) fn copies_table(self) -> bool {
        match self.engine {
            Engine::Sqlite => self.driver == Driver::BuiltIn,
            Engine::ClickHouse => false,
            _ => self.exports_schema().is_some(),
        }
    }

    // SQLite and DuckDB compare even quoted identifiers without regard
    // to ASCII case. Leave server-dependent collations to the server.
    fn same_table_name(self, left: &str, right: &str) -> bool {
        match self.engine {
            Engine::Sqlite | Engine::DuckDb => left.eq_ignore_ascii_case(right),
            _ => left == right,
        }
    }

    pub(crate) fn copy_name_taken(
        self,
        catalog: &crate::db::Catalog,
        schema: &str,
        name: &str,
    ) -> bool {
        catalog
            .schemas
            .iter()
            .find(|entry| entry.name == schema)
            .is_some_and(|entry| {
                entry
                    .relations
                    .iter()
                    .any(|relation| self.same_table_name(&relation.name, name))
            })
            || catalog.hidden_relations.get(schema).is_some_and(|hidden| {
                hidden
                    .iter()
                    .any(|(other, _)| self.same_table_name(other, name))
            })
    }

    /// Server-side copies never round-trip the rows through the editor.
    /// CREATE ... LIKE preserves indexes but not foreign keys. Engines with
    /// SELECT INTO or CTAS only copy the result columns.
    pub(crate) fn check_table_name(
        self,
        schema: &str,
        source: &str,
        name: &str,
    ) -> Result<(), &'static str> {
        if !self.copies_table() {
            return Err("This target cannot duplicate tables.");
        }
        let engine = self.engine;
        if schema.contains(char::is_control)
            || source.contains(char::is_control)
            || name.trim().is_empty()
            || name.chars().any(char::is_control)
            || self.same_table_name(name, source)
        {
            return Err("Choose a different, nonempty table name without control characters.");
        }
        if engine == Engine::Postgres && name.len() > 63 {
            return Err("Choose a table name of 63 bytes or fewer to avoid truncation.");
        }

        Ok(())
    }

    pub(crate) fn duplicate_table_sql(
        self,
        connection: &Connection,
        schema: &str,
        source: &str,
        name: &str,
        rows: bool,
    ) -> Result<String, String> {
        self.check_table_name(schema, source, name)?;
        let own = connection.apart().map_err(|error| error.message)?;
        own.check_copy_storage(self.engine, schema, source)?;
        let create = match &own {
            Connection::Sqlite(client) => Some(
                client
                    .copy_create(schema, source, name)
                    .map_err(|error| error.message)?,
            ),
            _ => None,
        };
        let columns = if rows {
            Some(
                own.structure(schema, source)
                    .map_err(|error| error.message)?
                    .columns,
            )
        } else {
            None
        };
        let draft =
            self.duplicate_sql_for_columns(schema, source, name, columns.as_deref(), create)?;
        if draft.len() > 2 * 1024 * 1024 {
            return Err("The duplicate SQL exceeds the 2 MiB editor preview.".into());
        }
        let statements = crate::sql::queued_statements(self.engine, &draft, None);
        if statements.len()
            != 1 + usize::from(rows && !matches!(self.engine, Engine::DuckDb | Engine::SqlServer))
        {
            return Err("The editor cannot separate this table's statements safely.".into());
        }
        Ok(draft)
    }

    fn duplicate_sql_for_columns(
        self,
        schema: &str,
        source: &str,
        name: &str,
        rows: Option<&[ColumnDefinition]>,
        create: Option<String>,
    ) -> Result<String, &'static str> {
        let engine = self.engine;
        let from = engine.qualified(schema, source);
        let to = engine.qualified(schema, name);
        let empty = if rows.is_none() { " WHERE 1 = 0" } else { "" };
        let mut sql = match engine {
            Engine::Postgres => format!("CREATE TABLE {to} (LIKE {from} INCLUDING ALL);"),
            Engine::MySql | Engine::MariaDb => format!("CREATE TABLE {to} LIKE {from};"),
            Engine::Sqlite => create.ok_or("The table definition is missing.")?,
            Engine::DuckDb => {
                return Ok(format!("CREATE TABLE {to} AS SELECT * FROM {from}{empty};"));
            }
            Engine::SqlServer => return Ok(format!("SELECT * INTO {to} FROM {from}{empty};")),
            _ => return Err("This target cannot duplicate tables."),
        };
        if let Some(columns) = rows {
            if columns
                .iter()
                .any(|column| column.name.contains(char::is_control))
            {
                return Err("A column name contains control characters.");
            }
            let writable = columns
                .iter()
                .filter(|column| !engine.spec().computes(column));
            let names = writable
                .map(|column| engine.quote_identifier(&column.name))
                .collect::<Vec<_>>()
                .join(", ");
            if names.is_empty() {
                return Err("There are no columns to copy.");
            }
            let numbered = columns.iter().find(|column| engine.spec().numbers(column));
            let overriding = if engine == Engine::Postgres && numbered.is_some() {
                " OVERRIDING SYSTEM VALUE"
            } else {
                ""
            };
            let guard = match (engine, numbered) {
                (Engine::MySql | Engine::MariaDb, Some(column)) => {
                    crate::db::duplicate_database::mysql_zero_guard(
                        &engine.quote_identifier(&column.name),
                    )
                }
                _ => String::new(),
            };
            sql.push_str(&format!(
                "\nINSERT INTO {to} ({names}){overriding} SELECT {names} FROM {from}{guard};"
            ));
        }
        Ok(sql)
    }

    pub(crate) fn duplicate_table_note(self) -> &'static str {
        match self.engine {
            Engine::Postgres => {
                "LIKE includes indexes and defaults, but omits foreign keys. Serial defaults can share a sequence. Check identity counters after copying rows."
            }
            Engine::MySql | Engine::MariaDb => {
                "LIKE omits foreign keys and triggers. Copying zero AUTO_INCREMENT keys requires NO_AUTO_VALUE_ON_ZERO."
            }
            Engine::Sqlite => {
                "Copies the table definition without triggers or separate indexes. Foreign keys keep their original targets."
            }
            Engine::SqlServer => {
                "SELECT INTO retains column types, nullability and directly selected identity columns. It omits indexes, defaults, keys and other constraints."
            }
            _ => {
                "Only columns and their types are copied. Indexes, defaults, keys and constraints are omitted."
            }
        }
    }
}

impl Connection {
    fn check_copy_storage(&self, engine: Engine, schema: &str, table: &str) -> Result<(), String> {
        if let Self::MySql(client) = self {
            let sql = format!(
                "SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND TABLE_TYPE = 'BASE TABLE'",
                engine.quote_literal(schema),
                engine.quote_literal(table)
            );
            let result = client.internal_query(&sql).map_err(|error| error.message)?;
            if !matches!(result.rows.as_slice(), [row] if crate::db::duplicate_database::local_storage(row.get(0)))
            {
                return Err("This storage engine cannot be copied safely.".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, default: Option<&str>) -> ColumnDefinition {
        ColumnDefinition {
            name: name.to_owned(),
            data_type: "integer".into(),
            default: default.map(str::to_owned),
            nullable: false,
            comment: None,
            choices: vec![],
        }
    }

    #[test]
    fn like_copies_only_writable_columns_and_quotes_each_name() {
        let pg = Target::built_in(Engine::Postgres);
        let columns = [
            column("id", Some("GENERATED ALWAYS AS IDENTITY")),
            column("a\"b", None),
            column("derived", Some("GENERATED ALWAYS AS (1) STORED")),
        ];
        let draft = pg
            .duplicate_sql_for_columns("a.b", "t", "copy", Some(&columns), None)
            .unwrap();
        assert_eq!(
            draft,
            "CREATE TABLE \"a.b\".\"copy\" (LIKE \"a.b\".\"t\" INCLUDING ALL);\nINSERT INTO \"a.b\".\"copy\" (\"id\", \"a\"\"b\") OVERRIDING SYSTEM VALUE SELECT \"id\", \"a\"\"b\" FROM \"a.b\".\"t\";"
        );
        for engine in [Engine::MySql, Engine::MariaDb] {
            let target = Target::built_in(engine);
            let draft = target
                .duplicate_sql_for_columns("a.b", "t", "a`b", None, None)
                .unwrap();
            assert_eq!(draft, "CREATE TABLE `a.b`.`a``b` LIKE `a.b`.`t`;");
        }
        assert!(pg.check_table_name("public", "t", "T").is_ok());
        assert!(pg.check_table_name("public", "t", "t").is_err());
        assert!(
            Target::built_in(Engine::Sqlite)
                .check_table_name("main", "t", "T")
                .is_err()
        );
        assert!(pg.check_table_name("public", "t", "t\n2").is_err());
        assert!(pg.check_table_name("public", "t", &"é".repeat(32)).is_err());
        assert!(!Target::built_in(Engine::ClickHouse).copies_table());
    }

    #[test]
    fn mysql_table_copies_guard_auto_increment_and_skip_show_generated_columns() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let target = Target::built_in(engine);
            let columns = [
                column("id", Some("AUTO_INCREMENT")),
                column("body", None),
                column("virtual_col", Some("VIRTUAL GENERATED")),
                column("stored_col", Some("STORED GENERATED")),
                column("expression", Some("GENERATED ALWAYS AS (id * 2) STORED")),
            ];
            let draft = target
                .duplicate_sql_for_columns("s", "t", "copy", Some(&columns), None)
                .unwrap();
            assert!(
                draft.contains(
                    "INSERT INTO `s`.`copy` (`id`, `body`) SELECT `id`, `body` FROM `s`.`t` WHERE "
                ),
                "{draft}"
            );
            assert!(draft.contains("NO_AUTO_VALUE_ON_ZERO"));
            assert_eq!(crate::sql::queued_statements(engine, &draft, None).len(), 2);
            let plain = target
                .duplicate_sql_for_columns("s", "t", "copy", Some(&columns[1..]), None)
                .unwrap();
            assert!(plain.ends_with("INSERT INTO `s`.`copy` (`body`) SELECT `body` FROM `s`.`t`;"));
        }
    }
}
