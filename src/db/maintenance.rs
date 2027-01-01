//! Statements for review in a new query tab. No maintenance runs here.
use super::{Driver, Engine, RelationKind, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TableMaintenance {
    Analyze,
    Vacuum,
    Optimize,
    Check,
    Integrity,
}

impl TableMaintenance {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Analyze => crate::i18n::t("db.maintenance.analyze_table"),
            Self::Vacuum => crate::i18n::t("db.maintenance.vacuum_table"),
            Self::Optimize => crate::i18n::t("db.maintenance.optimize_table"),
            Self::Check => crate::i18n::t("db.maintenance.check_table"),
            Self::Integrity => crate::i18n::t("db.maintenance.check_table_integrity"),
        }
    }

    pub(crate) fn advice(self, target: Target) -> &'static str {
        match self {
            Self::Integrity if target.engine == Engine::SqlServer => {
                crate::i18n::t("db.maintenance.review_before_running_checking_the_table_and")
            }
            Self::Integrity => crate::i18n::t("db.maintenance.review_the_sql_then_run_it_to"),
            Self::Vacuum => crate::i18n::t("db.maintenance.review_the_sql_then_run_outside_a"),
            Self::Optimize => {
                crate::i18n::t("db.maintenance.review_before_running_optimization_can_rebuild_and")
            }
            Self::Check => {
                crate::i18n::t("db.maintenance.review_before_running_checking_the_table_can")
            }
            Self::Analyze if matches!(target.engine, Engine::MySql | Engine::MariaDb) => {
                crate::i18n::t(
                    "db.maintenance.review_before_running_updating_statistics_can_commit",
                )
            }
            Self::Analyze => crate::i18n::t("db.maintenance.review_the_sql_then_run_it_to_2"),
        }
    }
}

impl Target {
    pub(crate) fn table_maintenance(
        self,
        kind: RelationKind,
        full: bool,
    ) -> &'static [TableMaintenance] {
        use TableMaintenance::*;
        if self.driver != Driver::BuiltIn
            || !matches!(kind, RelationKind::Table | RelationKind::PartitionedTable)
        {
            return &[];
        }
        match self.engine {
            Engine::Postgres if full => &[Analyze, Vacuum],
            // CHECK TABLE also implicitly commits an open transaction.
            Engine::MySql | Engine::MariaDb if full => &[Analyze, Optimize, Check],
            Engine::Sqlite if full => &[Analyze, Integrity],
            Engine::Sqlite => &[Integrity],
            // DuckDB accepts VACUUM for compatibility but it does nothing.
            Engine::DuckDb if full => &[Analyze],
            Engine::SqlServer if full => &[Integrity],
            _ => &[],
        }
    }

    pub(crate) fn maintenance_sql(
        self,
        kind: RelationKind,
        full: bool,
        action: TableMaintenance,
        schema: &str,
        table: &str,
    ) -> Result<String, &'static str> {
        use TableMaintenance::*;
        if !self.table_maintenance(kind, full).contains(&action) {
            return Err("Table maintenance is unavailable for this table or access mode.");
        }
        if [schema, table]
            .iter()
            .any(|name| name.is_empty() || name.contains(char::is_control))
        {
            return Err("Maintenance requires table and schema names without control characters.");
        }
        let engine = self.engine;
        let name = engine.qualified(schema, table);
        let sql = match action {
            Analyze if matches!(engine, Engine::MySql | Engine::MariaDb) => {
                format!("ANALYZE TABLE {name};")
            }
            Analyze => format!("ANALYZE {name};"),
            Vacuum => format!("VACUUM {name};"),
            Optimize => format!("OPTIMIZE TABLE {name};"),
            Check => format!("CHECK TABLE {name};"),
            Integrity if engine == Engine::SqlServer => {
                // DBCC takes an object name inside a string. Protect both the
                // bracketed identifiers and the enclosing Unicode literal.
                let bracket = |part: &str| format!("[{}]", part.replace(']', "]]"));
                let object = format!("{}.{}", bracket(schema), bracket(table));
                format!("DBCC CHECKTABLE ({});", engine.quote_literal(&object))
            }
            // A table-valued pragma accepts both names as data. Omitting
            // the first argument would check the entire database.
            Integrity => format!(
                "SELECT * FROM main.pragma_integrity_check({}, {});",
                engine.quote_literal(table),
                engine.quote_literal(schema)
            ),
        };
        // A partial parse of VACUUM or ANALYZE can widen it to a database.
        let ranges = crate::sql::queued_statements(engine, &sql, None);
        if !matches!(ranges.as_slice(), [range] if range.start == 0 && range.end >= sql.len() - 1) {
            return Err("The editor cannot safely isolate the complete maintenance statement.");
        }
        Ok(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::{TableMaintenance::*, *};
    use RelationKind::*;

    #[test]
    fn table_maintenance_uses_one_qualified_statement_per_action() {
        for (engine, action, expected) in [
            (Engine::Postgres, Analyze, r#"ANALYZE "s"."a""b";"#),
            (Engine::Postgres, Vacuum, r#"VACUUM "s"."a""b";"#),
            (Engine::DuckDb, Analyze, r#"ANALYZE "s"."a""b";"#),
            (Engine::Sqlite, Analyze, r#"ANALYZE "s"."a""b";"#),
            (
                Engine::SqlServer,
                Integrity,
                r#"DBCC CHECKTABLE (N'[s].[a"b]');"#,
            ),
        ] {
            let target = Target::built_in(engine);
            assert_eq!(
                target.maintenance_sql(Table, true, action, "s", "a\"b"),
                Ok(expected.into())
            );
            assert!(
                target
                    .maintenance_sql(Table, false, action, "s", "a")
                    .is_err()
            );
        }
        assert_eq!(
            Target::built_in(Engine::SqlServer)
                .maintenance_sql(Table, true, Integrity, "dbo", "李]'s"),
            Ok("DBCC CHECKTABLE (N'[dbo].[李]]''s]');".into())
        );
        for engine in [Engine::MySql, Engine::MariaDb] {
            let target = Target::built_in(engine);
            for (action, name, expected) in [
                (Analyze, "a b", "ANALYZE TABLE `s`.`a b`;"),
                (Optimize, "a`b", "OPTIMIZE TABLE `s`.`a``b`;"),
                (Check, "a`b", "CHECK TABLE `s`.`a``b`;"),
            ] {
                assert_eq!(
                    target.maintenance_sql(Table, true, action, "s", name),
                    Ok(expected.into())
                );
                assert!(
                    target
                        .maintenance_sql(Table, false, action, "s", "a")
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn table_maintenance_refuses_wrong_targets_and_unsafe_names() {
        let pg = Target::built_in(Engine::Postgres);
        assert_eq!(
            pg.table_maintenance(PartitionedTable, true),
            &[Analyze, Vacuum]
        );
        for kind in [View, MaterializedView, ForeignTable, Dictionary] {
            assert!(pg.table_maintenance(kind, true).is_empty());
        }
        assert!(
            Target::built_in(Engine::Redis)
                .table_maintenance(Table, true)
                .is_empty()
        );
        let remote = Target {
            driver: Driver::SshFile,
            engine: Engine::Sqlite,
        };
        assert!(remote.table_maintenance(Table, true).is_empty());
        assert!(pg.maintenance_sql(Table, true, Check, "s", "t").is_err());
        for name in ["", "t\0", "a\nGO", "x\r"] {
            assert!(pg.maintenance_sql(Table, true, Vacuum, name, "t").is_err());
            assert!(pg.maintenance_sql(Table, true, Vacuum, "s", name).is_err());
        }
    }

    #[test]
    fn table_maintenance_checks_only_the_named_sqlite_table() {
        let target = Target::built_in(Engine::Sqlite);
        assert_eq!(target.table_maintenance(Table, false), &[Integrity]);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE \"it's here\" (id INTEGER); CREATE TABLE other (id INTEGER);",
        )
        .unwrap();
        let sql = |action| {
            target
                .maintenance_sql(Table, true, action, "main", "it's here")
                .unwrap()
        };
        let check = sql(Integrity);
        assert_eq!(
            check,
            "SELECT * FROM main.pragma_integrity_check('it''s here', 'main');"
        );
        assert_eq!(
            db.query_row(&check, [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        db.execute_batch(&sql(Analyze)).unwrap();
    }
}
