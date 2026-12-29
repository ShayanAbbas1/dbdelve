//! Prepare a reviewable database copy. Only catalog reads run here.
//! The server copies the data when the user runs the new tab.

use std::fmt::Write;
use std::path::Path;

use super::{Connection, Driver, Engine, Row, Target};

impl Target {
    pub(crate) fn duplicates_database(self) -> bool {
        self.driver == Driver::BuiltIn
            && matches!(
                self.engine,
                Engine::Postgres
                    | Engine::MySql
                    | Engine::MariaDb
                    | Engine::Sqlite
                    | Engine::Snowflake
            )
    }

    /// A database file has no server-side name. Its destination comes from
    /// the save panel, not from the server's list of databases.
    pub(crate) fn duplicate_to_file(self) -> bool {
        self.duplicates_database() && self.engine == Engine::Sqlite
    }

    pub(crate) fn duplicate_sql(
        self,
        connection: &Connection,
        source: &str,
        file: Option<&Path>,
    ) -> Result<String, String> {
        if !self.duplicates_database() {
            return Err("This connection cannot duplicate a database.".into());
        }
        if self.duplicate_to_file() {
            let file = file.ok_or("Choose a file for the copy.")?;
            if file.try_exists().map_err(|error| error.to_string())? {
                return Err(
                    "Choose a new file for the copy. The selected file already exists.".into(),
                );
            }
            let path = file
                .to_str()
                .ok_or("The file name cannot be written as SQL.")?;
            if !file.is_absolute() || path.contains(char::is_control) {
                return Err("Choose an absolute path without control characters.".into());
            }
            return review(
                self.engine,
                format!("VACUUM main INTO {};", self.engine.quote_literal(path)),
            );
        }
        if source.is_empty() || source.contains(char::is_control) {
            return Err("Choose a database with a name that can be written as SQL.".into());
        }
        match connection {
            Connection::MySql(client) => {
                // One catalog read for all tables, separate from any open
                // transaction. Neither cached filters nor a row cap may cut
                // the copy short.
                let columns = client
                    .alongside()
                    .and_then(|own| own.internal_query(&columns_sql(self.engine, source)))
                    .map_err(|error| error.message)?;
                mysql_copy(self.engine, source, &columns.rows)
            }
            Connection::Postgres(_) | Connection::Snowflake(_) => server_copy(self.engine, source),
            _ => Err("The connection changed. Choose the database again.".into()),
        }
    }
}

// Leave room for the suffix even where the server silently truncates
// identifiers. CREATE must fail on a collision, never merge with an old copy.
fn copy_name(engine: Engine, source: &str) -> String {
    let characters = |limit| {
        &source[..source
            .char_indices()
            .nth(limit)
            .map_or(source.len(), |(i, _)| i)]
    };
    let stem = match engine {
        Engine::Postgres => &source[..source.floor_char_boundary(58)],
        Engine::Snowflake => characters(250),
        _ => characters(59),
    };
    engine.quote_identifier(&format!("{stem}_copy"))
}

fn server_copy(engine: Engine, source: &str) -> Result<String, String> {
    let destination = copy_name(engine, source);
    let from = engine.quote_identifier(source);
    match engine {
        Engine::Postgres => review(
            engine,
            format!(
                "-- Run outside a transaction from a different database. Disconnect sessions using the source.\n\
             CREATE DATABASE {destination} TEMPLATE {from};"
            ),
        ),
        Engine::Snowflake => review(
            engine,
            format!("CREATE DATABASE {destination} CLONE {from};"),
        ),
        _ => Err("This connection cannot clone a database.".into()),
    }
}

fn columns_sql(engine: Engine, source: &str) -> String {
    let database = engine.quote_literal(source);
    format!(
        "SELECT t.TABLE_SCHEMA, t.TABLE_NAME, t.ENGINE, c.COLUMN_NAME, c.EXTRA, t.TABLE_TYPE
         FROM information_schema.TABLES AS t
         LEFT JOIN information_schema.COLUMNS AS c
           ON c.TABLE_SCHEMA = t.TABLE_SCHEMA AND c.TABLE_NAME = t.TABLE_NAME
         WHERE t.TABLE_SCHEMA = {database} AND t.TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED')
         ORDER BY BINARY t.TABLE_NAME, c.ORDINAL_POSITION"
    )
}

pub(super) fn local_storage(engine: Option<&str>) -> bool {
    matches!(engine, Some("InnoDB" | "MyISAM" | "Aria" | "MEMORY"))
}

/// Fail the INSERT if an AUTO_INCREMENT zero would be renumbered. Check on
/// the execution session, since its mode and the source rows can both change
/// after preview. A scalar subquery returning two rows raises error 1242.
pub(super) fn mysql_zero_guard(quoted_column: &str) -> String {
    format!(
        " WHERE IF({quoted_column} = 0 AND FIND_IN_SET('NO_AUTO_VALUE_ON_ZERO', @@SESSION.sql_mode) = 0, (SELECT 1 UNION ALL SELECT 2), 1)"
    )
}

fn mysql_copy(engine: Engine, source: &str, rows: &[Row]) -> Result<String, String> {
    if rows.is_empty() {
        return Err("No readable base tables were found in this database.".into());
    }
    let destination = copy_name(engine, source);
    let mut sql = format!(
        "-- Select all and run together. Each table is copied separately, without a shared snapshot.\n\
         -- Copies only visible base tables and columns. Excludes foreign keys, views, routines, triggers and grants.\n\
         -- A zero AUTO_INCREMENT value requires NO_AUTO_VALUE_ON_ZERO. Otherwise error 1242 stops that insert.\n\
         -- DDL commits immediately. If a statement fails, do not choose Continue. Later statements can write into an existing database of this name.\n\
         CREATE DATABASE {destination};\n"
    );
    // Bound the scratch buffer before it reaches the editor and syntax tree.
    const REVIEW_LIMIT: usize = 2 * 1024 * 1024;
    for table in rows.chunk_by(|left, right| left.get(1) == right.get(1)) {
        let name = table[0].get(1).ok_or("Missing table name.")?;
        if table[0].get(5) == Some("SYSTEM VERSIONED") {
            return Err(format!(
                "Cannot duplicate system-versioned table {name} and its history. Use a native backup instead."
            ));
        }
        // A FEDERATED table could write straight back to its source.
        if !local_storage(table[0].get(2)) {
            return Err(format!(
                "The storage engine of {name} cannot be copied safely."
            ));
        }
        let mut columns = Vec::new();
        let mut guard = String::new();
        for row in table {
            if row.get(0) != Some(source) {
                return Err("The catalog returned tables from another database.".into());
            }
            let column = row.get(3).ok_or("Missing column name.")?;
            let extra = row.get(4).ok_or("Missing column attributes.")?;
            if name.contains(char::is_control) || column.contains(char::is_control) {
                return Err("A table or column name contains control characters.".into());
            }
            // DEFAULT_GENERATED is a writable column with a default.
            if !extra.contains("VIRTUAL GENERATED") && !extra.contains("STORED GENERATED") {
                let quoted = engine.quote_identifier(column);
                if extra
                    .split_whitespace()
                    .any(|attr| attr.eq_ignore_ascii_case("auto_increment"))
                {
                    guard = mysql_zero_guard(&quoted);
                }
                columns.push(quoted);
            }
        }
        if columns.is_empty() {
            return Err(format!("There are no writable columns in {name}."));
        }
        let columns = columns.join(", ");
        let from = engine.qualified(source, name);
        let to = format!("{destination}.{}", engine.quote_identifier(name));
        writeln!(sql, "\nCREATE TABLE {to} LIKE {from};").unwrap();
        writeln!(
            sql,
            "INSERT INTO {to} ({columns}) SELECT {columns} FROM {from}{guard};"
        )
        .unwrap();
        if sql.len() > REVIEW_LIMIT {
            return Err("The SQL exceeds 2 MiB. Use Back Up Database for a larger copy.".into());
        }
    }
    review(engine, sql)
}

// Every statement we wrote occupies one complete line. Refuse a name
// whose quoting would make Run Selection merge or fragment those lines.
fn review(engine: Engine, sql: String) -> Result<String, String> {
    let expected = sql.lines().filter_map(|line| line.strip_suffix(';'));
    if !crate::sql::queued_statements(engine, &sql, None)
        .into_iter()
        .map(|range| &sql[range])
        .eq(expected)
    {
        return Err(
            "The query editor cannot separate the statements for these names safely.".into(),
        );
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{CancelToken, ConnectionConfig, Fetch};

    #[test]
    fn server_clones_quote_both_names_and_leave_room_for_the_suffix() {
        let pg = server_copy(Engine::Postgres, "a\"b").unwrap();
        assert!(pg.ends_with("CREATE DATABASE \"a\"\"b_copy\" TEMPLATE \"a\"\"b\";"));
        assert_eq!(
            server_copy(Engine::Snowflake, "a\"b").unwrap(),
            "CREATE DATABASE \"a\"\"b_copy\" CLONE \"a\"\"b\";"
        );
        let long = copy_name(Engine::Postgres, &"猫".repeat(21));
        assert!(long.ends_with("_copy\""));
        assert!(long.len() <= 65);
        assert!(
            !Target {
                engine: Engine::Sqlite,
                driver: Driver::SshFile
            }
            .duplicates_database()
        );
    }

    #[test]
    fn a_copy_line_must_be_exactly_one_statement() {
        assert!(review(Engine::MySql, "SELECT 1; SELECT 2;".into()).is_err());
        assert!(review(Engine::MySql, "SELECT 'a;b';".into()).is_ok());
    }

    #[test]
    fn mariadb_refuses_to_silently_omit_versioned_tables() {
        assert!(columns_sql(Engine::MariaDb, "sales").contains("'SYSTEM VERSIONED'"));
        let rows = ["BASE TABLE", "SYSTEM VERSIONED"].map(|kind| {
            let table = if kind == "BASE TABLE" {
                "items"
            } else {
                "payments"
            };
            Row::new(["sales", table, "InnoDB", "id", "", kind].map(Some)).unwrap()
        });
        let problem = mysql_copy(Engine::MariaDb, "sales", &rows).unwrap_err();
        assert!(
            problem.contains("system-versioned table payments"),
            "{problem}"
        );
    }

    #[test]
    fn mysql_copies_stored_values_by_name_including_invisible_columns() {
        let row = |table, column, extra| {
            Row::new(["a b", table, "InnoDB", column, extra].map(Some)).unwrap()
        };
        let rows = [
            row("t", "id", "auto_increment INVISIBLE"),
            row("t", "total", "STORED GENERATED"),
            row("t", "generated", "VIRTUAL GENERATED"),
            row("t", "a x", "INVISIBLE"),
            row("v", "created", "DEFAULT_GENERATED"),
        ];
        for engine in [Engine::MySql, Engine::MariaDb] {
            let sql = mysql_copy(engine, "a b", &rows).unwrap();
            assert!(sql.contains("CREATE DATABASE `a b_copy`;"));
            assert!(sql.contains("CREATE TABLE `a b_copy`.`t` LIKE `a b`.`t`;"));
            assert!(sql.contains(
                "INSERT INTO `a b_copy`.`t` (`id`, `a x`) SELECT `id`, `a x` FROM `a b`.`t` WHERE IF(`id` = 0 AND FIND_IN_SET('NO_AUTO_VALUE_ON_ZERO', @@SESSION.sql_mode) = 0, (SELECT 1 UNION ALL SELECT 2), 1);"
            ));
            assert!(sql.contains("SELECT `created` FROM `a b`.`v`;"));
            assert_eq!(crate::sql::queued_statements(engine, &sql, None).len(), 5);
            assert!(mysql_copy(engine, "other", &rows).is_err());
            assert!(mysql_copy(engine, "a b", &rows[1..3]).is_err());
        }
        let remote = Row::new(["shop", "t", "FEDERATED", "id", ""].map(Some)).unwrap();
        assert!(mysql_copy(Engine::MySql, "shop", &[remote]).is_err());
    }

    #[test]
    fn sqlite_duplicate_is_only_a_draft_until_run_and_does_not_replace_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Bob's; copy.db");
        let source = dir.path().join("source.db");
        rusqlite::Connection::open(&source)
            .unwrap()
            .execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (42);")
            .unwrap();
        let config = ConnectionConfig::Sqlite {
            path: source.to_string_lossy().into_owned(),
            statement_timeout: 0,
        };
        let target = config.target();
        let connection = Connection::open(config).unwrap();
        let sql = target.duplicate_sql(&connection, "", Some(&path)).unwrap();
        assert!(!path.exists());
        assert_eq!(
            crate::sql::queued_statements(target.engine, &sql, None).len(),
            1
        );
        connection
            .query(&sql, &CancelToken::default(), Fetch::default())
            .unwrap();
        assert!(target.duplicate_sql(&connection, "", Some(&path)).is_err());
        let copy = rusqlite::Connection::open(path).unwrap();
        assert_eq!(
            copy.query_row("SELECT id FROM t", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            42
        );
    }
}
