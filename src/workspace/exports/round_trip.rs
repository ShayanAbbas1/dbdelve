//! Whether a file of `INSERT`s puts back what it was exported from: a throwaway
//! table per engine, a column of every type it has, exported through the real
//! path, emptied, run back and read again cell by cell.
//!
//! What a cell's text cannot carry is left out of the fixtures, each with a
//! comment beside the column, since a value the grid spells the same either
//! way would pass here and still be gone. Snowflake and Turso are not covered.

use super::schema::{SchemaRequest, export_schema};
use super::*;
use crate::db::{ConnectionConfig, Fetch, ForeignKeyReplay, Target};

const AWKWARD_TEXTS: [&str; 14] = [
    "it's a \"quote\"",
    r"C:\temp\new",
    r"ends with \",
    "line one\nline two\r\nline three\ttabbed",
    "Zoë 李 🐉",
    "",
    "NULL",
    "; -- no comment /* here */",
    r"\N",
    "0xABCD",
    "x'ABCD'",
    "'",
    "''",
    r"\'",
];

const FIRST_TEXT_ID: usize = 100;

/// A table of the test's own, dropped when the test ends, however it ends.
struct Throwaway {
    connection: Connection,
    engine: Engine,
    schema: &'static str,
    name: String,
    directory: PathBuf,
    drops: Vec<String>,
    /// A column the server rewrites with every row, so no read of it compares.
    restamped: Option<&'static str>,
}

impl Drop for Throwaway {
    fn drop(&mut self) {
        for statement in &self.drops {
            let _ = self
                .connection
                .query(statement, &CancelToken::default(), Fetch::default());
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Throwaway {
    fn new(connection: Connection, engine: Engine, schema: &'static str, tag: &str) -> Self {
        let name = format!(
            "dbdelve_export_{}_{tag}_{}",
            engine.spec().id,
            std::process::id()
        );
        let directory = std::env::temp_dir().join(&name);
        _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let mut table = Self {
            connection,
            engine,
            schema,
            name,
            directory,
            drops: Vec::new(),
            restamped: None,
        };
        table.drop_after("DROP TABLE IF EXISTS {table}");
        table
    }

    fn drop_after(&mut self, statement: &str) {
        let statement = self.named(statement);
        self.drops.push(statement);
    }

    fn named(&self, sql: &str) -> String {
        sql.replace("{table}", &self.engine.qualified(self.schema, &self.name))
            .replace("{name}", &self.name)
            .replace("{schema}", self.schema)
    }

    fn run(&self, sql: &str) -> QueryResult {
        let sql = self.named(sql);
        self.connection
            .query(&sql, &CancelToken::default(), Fetch::default())
            .unwrap_or_else(|error| panic!("{:?}: `{sql}` failed: {error}", self.engine))
    }

    /// Read as a relation tab reads it, which on SQL Server is the only way
    /// into a table holding a type its driver cannot decode.
    fn rows(&self) -> QueryResult {
        let sql = self.named("SELECT * FROM {table} ORDER BY id");
        self.connection
            .generated(&sql, &CancelToken::default(), None, None)
            .unwrap_or_else(|error| panic!("{:?}: `{sql}` failed: {error}", self.engine))
    }

    fn seed_awkward_texts(&self, column: &str) {
        for (index, text) in AWKWARD_TEXTS.iter().enumerate() {
            self.run(&format!(
                "INSERT INTO {{table}} (id, {column}) VALUES ({}, {})",
                FIRST_TEXT_ID + index,
                self.engine.quote_literal(text)
            ));
        }
    }

    fn target(&self) -> InsertTarget {
        InsertTarget {
            relation: Some((self.schema.into(), self.name.clone())),
            ..InsertTarget::default()
        }
    }

    /// The file a sidebar export of the whole table would write.
    fn exported(&self) -> Result<(usize, String), Ended> {
        let path = self.directory.join("rows.sql");
        let refetch = relation_refetch(self.engine, self.schema, &self.name, "", &[], &[])
            .expect("a relation of this name is read in one query");
        let written = export_every_row(
            &self.connection,
            &refetch,
            &self.target(),
            ExportFormat::Inserts,
            false,
            self.engine,
            &path,
            &ExportProgress::default(),
            &Delimited::default(),
        )?;
        Ok((written, std::fs::read_to_string(&path).unwrap()))
    }

    /// The file exporting the rows of a relation tab's grid would write.
    fn exported_as_shown(&self, result: &QueryResult, target: &InsertTarget) -> String {
        let path = self.directory.join("shown.sql");
        let target =
            knowing_the_table(&self.connection, target, ExportFormat::Inserts, self.engine);
        write_shown(
            result,
            ExportFormat::Inserts,
            &target,
            self.engine,
            &path,
            &Delimited::default(),
        )
        .expect("the export finishes");
        std::fs::read_to_string(&path).unwrap()
    }

    /// `file` run in order on the one session, a unit at a time as a query tab
    /// would send it, each failure said rather than stopping at the first:
    /// one bad value only costs its row.
    fn replay(&self, file: &str) -> Vec<String> {
        sql::queued_statements(self.engine, file, None)
            .into_iter()
            .filter_map(|range| {
                let statement = &file[range];
                // The gate's parser has no `OVERRIDING`, so a query tab asks
                // once before running such a file. Nor `OWNED BY`, which a
                // schema file ties each sequence to its column with, nor an
                // identity column's `SET INCREMENT BY …`, nor SQL Server's
                // `WITH NOCHECK` for a key or a CHECK that does not check its
                // rows: the file is for whoever runs it back, and DBDelve
                // never runs it.
                let verdict = sql::classify(self.engine, statement);
                assert!(
                    statement.contains(" OVERRIDING SYSTEM VALUE ")
                        || (statement.starts_with("ALTER SEQUENCE ")
                            && statement.contains(" OWNED BY "))
                        || (statement.starts_with("ALTER TABLE ")
                            && statement.contains(" SET INCREMENT BY "))
                        || statement.contains(" WITH NOCHECK ADD CONSTRAINT ")
                        || statement.contains(" WITH NOCHECK CHECK CONSTRAINT ")
                        || !verdict.destructive.contains(&Destructive::Unreadable),
                    "{:?} cannot read `{statement}`",
                    self.engine
                );
                let ran =
                    self.connection
                        .query(statement, &CancelToken::default(), Fetch::default());
                ran.err()
                    .map(|error| format!("`{statement}` failed: {error}"))
            })
            .collect()
    }
}

/// Every cell of `before` against `after`, matched on the first column.
fn differences(before: &QueryResult, after: &QueryResult, restamped: Option<&str>) -> Vec<String> {
    let mut differences = Vec::new();
    if after.rows.len() != before.rows.len() {
        differences.push(format!(
            "{} rows came back of {}",
            after.rows.len(),
            before.rows.len()
        ));
    }
    let key = |row: &Row| row.get(0).map(str::to_string);
    for row in &before.rows {
        let Some(back) = after.rows.iter().find(|back| key(back) == key(row)) else {
            differences.push(format!("row {:?} did not come back", key(row)));
            continue;
        };
        for (index, column) in before.columns.iter().enumerate() {
            if row.get(index) != back.get(index) && restamped != Some(column.name.as_str()) {
                differences.push(format!(
                    "row {:?}, {} ({:?}): {:?} came back as {:?}",
                    key(row),
                    column.name,
                    column.data_type,
                    row.get(index),
                    back.get(index),
                ));
            }
        }
    }
    differences
}

/// `exact` is a read keyed and ordered by id, for what a cell's text does not
/// show: a value the grid spells the same either way is caught only by a
/// column that spells it exactly. Both ways of exporting are run back.
fn assert_runs_back(table: &Throwaway, exact: &str) {
    let (before, exact_before) = (table.rows(), table.run(exact));
    let (written, file) = table.exported().expect("the export finishes");
    assert_eq!(written, before.rows.len(), "{:?}", table.engine);
    let statements = sql::Buffer::for_engine(table.engine, &file)
        .statements()
        .len();
    let switches = file
        .lines()
        .filter(|line| line.starts_with("SET IDENTITY_INSERT"));
    assert_eq!(
        statements,
        written + switches.count(),
        "{:?}: {file}",
        table.engine
    );
    for file in [file, table.exported_as_shown(&before, &table.target())] {
        table.run("TRUNCATE TABLE {table}");
        let mut problems = table.replay(&file);
        problems.extend(differences(&before, &table.rows(), table.restamped));
        problems.extend(differences(&exact_before, &table.run(exact), None));
        assert!(
            problems.is_empty(),
            "{:?}:\n{}",
            table.engine,
            problems.join("\n")
        );
    }
}

/// A query tab's rows, over renamed columns and in an order of their own:
/// matched to the table by each one's real source, never by its position.
fn assert_a_query_runs_back(table: &Throwaway, query: &str) {
    let before = table.rows();
    let result = table.run(query);
    let target = result.edit.as_ref().expect("the query names its table");
    let target = InsertTarget::read_from(target, &result.columns);
    let file = table.exported_as_shown(&result, &target);
    table.run("TRUNCATE TABLE {table}");
    let mut problems = table.replay(&file);
    problems.extend(differences(&before, &table.rows(), table.restamped));
    assert!(
        problems.is_empty(),
        "{:?}:\n{file}\n{}",
        table.engine,
        problems.join("\n")
    );
}

fn assert_awkward_texts_read_as_written(table: &Throwaway, column: usize) {
    let read = table.rows();
    for (index, text) in AWKWARD_TEXTS.iter().enumerate() {
        let id = (FIRST_TEXT_ID + index).to_string();
        let row = read
            .rows
            .iter()
            .find(|row| row.get(0) == Some(id.as_str()))
            .unwrap_or_else(|| panic!("{:?}: no row {id}", table.engine));
        assert_eq!(row.get(column), Some(*text), "{:?}", table.engine);
    }
}

/// A text around a NUL, in each place one can fall, read as written and run
/// back from a file that holds no raw NUL to cut a statement short.
fn assert_nul_in_text_runs_back(table: &Throwaway) {
    let long = format!("{}\0{}", "x".repeat(3_000), "y".repeat(3_000));
    let texts = ["a\0b", "\0leads", "trails\0", "\0", "two\0\0nuls", &long];
    for (index, text) in texts.iter().enumerate() {
        let literal = table
            .engine
            .spec()
            .text_around_breaks(text, None, false)
            .unwrap();
        table.run(&format!(
            "INSERT INTO {{table}} (id, body) VALUES ({index}, {literal})"
        ));
    }
    let read = table.rows();
    for (row, text) in read.rows.iter().zip(texts) {
        assert_eq!(row.get(1), Some(text), "{:?}", table.engine);
    }
    let (_, file) = table.exported().expect("the export finishes");
    assert!(!file.contains('\0'), "{:?}: {file:?}", table.engine);
    assert_runs_back(table, "SELECT id FROM {table} ORDER BY id");
}

/// A file with nothing to say is an empty one, and it says so as a success.
fn assert_an_empty_table_exports_an_empty_file(table: &Throwaway) {
    assert_eq!(
        table.exported(),
        Ok((0, String::new())),
        "{:?}",
        table.engine
    );
}

fn open(variable: &str) -> Connection {
    let url = std::env::var(variable).unwrap_or_else(|_| panic!("{variable} is required"));
    let config = ConnectionConfig::from_url(&url).expect("the URL should parse");
    Connection::open(config).expect("connection should open")
}

fn postgres() -> Connection {
    let variable =
        |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is required"));
    let url = format!(
        "postgres://{}:{}@{}:{}/{}?sslmode=disable",
        variable("PGUSER"),
        variable("PGPASSWORD"),
        variable("PGHOST"),
        variable("PGPORT"),
        variable("PGDATABASE"),
    );
    let config = ConnectionConfig::from_url(&url).expect("the URL should parse");
    Connection::open(config).expect("connection should open")
}

#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_relation_exported_as_sql_runs_back_on_postgres() {
    let mut table = Throwaway::new(postgres(), Engine::Postgres, "public", "types");
    // `shape` holds no SRID: the grid's WKT has no way to say one, so a column
    // that does not fix its own, as `spot` and `globe` do, comes back with 0.
    table.drop_after("DROP TYPE IF EXISTS \"{schema}\".\"{name}_mood\"");
    table.run("CREATE TYPE \"{schema}\".\"{name}_mood\" AS ENUM ('sad', 'it''s ok', 'a,b')");
    table.run(
        "CREATE TABLE {table} (
            id int PRIMARY KEY,
            small smallint, whole int, big bigint,
            exact numeric(60, 30), free numeric,
            single real, doubled double precision,
            flag boolean, bits bit(8), varbits varbit(16),
            body text, label varchar(50), letter char(3),
            day date, clock time, clock_tz timetz, moment timestamp, instant timestamptz,
            span interval, ident uuid, doc json, docb jsonb, bytes bytea,
            mood \"{schema}\".\"{name}_mood\",
            ints int[], texts text[], stamps timestamp[], blobs bytea[],
            address inet, network cidr, mac macaddr, cost money,
            plane point, reach int4range, words tsvector, markup xml,
            shape geometry, spot geometry(Point, 4326), globe geography
        )",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run(
        "INSERT INTO {table} VALUES (
            1, 32767, 2147483647, 9223372036854775807,
            123456789012345678901234567890.123456789012345678901234567890, 1e1000,
            3.4028235e38, 1.7976931348623157e308,
            true, B'10100101', B'101',
            'plain', 'label', 'abc',
            '2024-02-29', '23:59:59.999999', '12:34:56+05:30', '2024-02-29 12:34:56.789012',
            '2024-03-10 12:34:56.789012+05:30',
            '1 year 2 mons 3 days 04:05:06.789', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
            '{\"a\": [1, 2.50, null], \"q\": \"it''s\\n\"}',
            '{\"a\": [1, 2.50, null], \"q\": \"it''s\\n\"}',
            '\\x00ff27275c0a', 'it''s ok',
            ARRAY[1, NULL, 3], ARRAY['a,b', 'q\"uote', 'it''s', NULL, 'NULL', 'back\\slash', ''],
            ARRAY['2024-01-02 03:04:05'::timestamp], ARRAY['\\xdead'::bytea],
            '192.168.0.1/24', '10.0.0.0/8', '08:00:2b:01:02:03', '$1,234.56',
            '(1.5,2.5)', '[1,5)', 'a:1 it''s:2', '<a>it''s &amp; b</a>',
            ST_GeomFromText('LINESTRING(1 2, 3 4)'),
            ST_GeomFromEWKT('SRID=4326;POINT(1.5 2.5)'),
            ST_GeogFromText('SRID=4326;POINT(10 20)')
        ), (
            2, -32768, -2147483648, -9223372036854775808,
            -0.000000000000000000000000000001, 'NaN',
            'NaN', 'Infinity',
            false, B'00000000', B'',
            '', '', '   ',
            'infinity', '00:00:00', '00:00:00+00', 'infinity', '-infinity',
            '-178956970 years -8 mons -6 hours', '00000000-0000-0000-0000-000000000000',
            '[]', '{}', '', 'a,b', '{}', '{}', '{}', '{}',
            '::1', '::/0', '00:00:00:00:00:00', '-$92,233,720,368,547,758.08',
            '(-1,0)', 'empty', '', '<a/>',
            ST_GeomFromText('POLYGON EMPTY'), NULL, NULL
        ), (
            3, 0, 0, 0, 0, 0, 'Infinity', '-Infinity', NULL, NULL, NULL,
            NULL, NULL, NULL, '0001-01-01 BC', NULL, NULL, '0001-01-01 00:00:00 BC', NULL,
            NULL, NULL, NULL, NULL, NULL, 'sad', ARRAY[]::int[], ARRAY[NULL]::text[], NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        )",
    );
    table.run(
        "INSERT INTO {table} (id, single, doubled) VALUES (4, 1.17549e-38, 5e-324), (5, NULL, NULL)",
    );
    table.seed_awkward_texts("body");
    assert_awkward_texts_read_as_written(&table, 11);
    assert_runs_back(
        &table,
        "SELECT id, ST_AsEWKT(shape), ST_AsEWKT(spot), ST_AsEWKT(globe) FROM {table} ORDER BY id",
    );
}

/// `single` holds only what six digits can say: the text protocol prints a
/// `FLOAT` no further, so `1.2345678` runs back as `1.23457`.
const MYSQL_COLUMNS: &str = "
    id INT PRIMARY KEY,
    tiny TINYINT, flag BOOLEAN, small SMALLINT, medium MEDIUMINT, whole INT,
    big BIGINT, ubig BIGINT UNSIGNED,
    exact DECIMAL(65, 30), single FLOAT, doubled DOUBLE,
    bits BIT(8), wide_bits BIT(64), yr YEAR,
    body TEXT, label VARCHAR(100), letter CHAR(3), long_body LONGTEXT,
    day DATE, clock TIME(6), moment DATETIME(6), stamp TIMESTAMP(6) NULL,
    doc JSON, kind ENUM('a', 'b,c', 'it''s'), tags SET('x', 'y', 'z'),
    bytes VARBINARY(32), fixed BINARY(4), blobby BLOB,
    shape GEOMETRY, spot POINT";

fn mysql_rows(engine: Engine, table: &Throwaway, extra: [&str; 4]) {
    let [first, second, third, fourth] = extra;
    let srid = match engine {
        Engine::MariaDb => "ST_GeomFromText('POINT(1.5 2.5)', 4326)",
        _ => "ST_GeomFromText('POINT(1.5 2.5)', 4326, 'axis-order=long-lat')",
    };
    table.run(&format!(
        "INSERT INTO {{table}} VALUES (
            1, 127, TRUE, 32767, 8388607, 2147483647,
            9223372036854775807, 18446744073709551615,
            12345678901234567890123456789012345.123456789012345678901234567890,
            1.5, 1.7976931348623157e308,
            b'10100101', b'1111111111111111111111111111111111111111111111111111111111111111',
            2155,
            'plain', 'label', 'abc', 'long',
            '2024-02-29', '-838:59:59.000000', '2024-02-29 12:34:56.789012',
            '2024-02-29 12:34:56.789012',
            '{{\"a\": [1, 2.5, null], \"q\": \"it''s\\\\n\"}}', 'it''s', 'x,z',
            x'00FF27275C0A', x'DEADBEEF', x'00FF',
            ST_GeomFromText('LINESTRING(1 2, 3 4)'), {srid}{first}
        ), (
            2, -128, FALSE, -32768, -8388608, -2147483648,
            -9223372036854775808, 0,
            -0.000000000000000000000000000001,
            -2.5, 5e-324,
            b'00000000', b'0', 1901,
            '', '', '', '',
            '1000-01-01', '838:59:59.000000', '1000-01-01 00:00:00.000000',
            '1970-01-02 00:00:00.000001',
            '[]', 'b,c', '',
            x'', x'', x'',
            ST_GeomFromText('POINT(0 0)'), NULL{second}
        ), (
            3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL{third}
        ), (
            4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'1', b'1', 0,
            'x', 'x', 'x', 'x', '9999-12-31', '00:00:00', '9999-12-31 23:59:59.999999', NULL,
            '{{}}', 'a', 'x,y,z', x'41', x'41424344', x'41', NULL, NULL{fourth}
        )"
    ));
}

#[test]
#[ignore = "needs the dev MySQL"]
fn live_a_relation_exported_as_sql_runs_back_on_mysql() {
    let engine = Engine::MySql;
    let table = Throwaway::new(open("dbdelve_MYSQL_URL"), engine, "dbdelve_dev", "types");
    table.run(&format!("CREATE TABLE {{table}} ({MYSQL_COLUMNS})"));
    assert_an_empty_table_exports_an_empty_file(&table);
    mysql_rows(engine, &table, ["", "", "", ""]);
    table.seed_awkward_texts("body");
    assert_awkward_texts_read_as_written(&table, 14);
    assert_runs_back(
        &table,
        "SELECT id, ST_AsText(shape), ST_SRID(shape), ST_SRID(spot), HEX(bytes), \
         HEX(bits), HEX(wide_bits), CAST(single AS DOUBLE) FROM {table} ORDER BY id",
    );
}

#[test]
#[ignore = "needs the dev MariaDB"]
fn live_a_relation_exported_as_sql_runs_back_on_mariadb() {
    let engine = Engine::MariaDb;
    let table = Throwaway::new(open("dbdelve_MARIADB_URL"), engine, "dbdelve_dev", "types");
    table.run(&format!(
        "CREATE TABLE {{table}} ({MYSQL_COLUMNS}, ident UUID, v6 INET6, v4 INET4)"
    ));
    assert_an_empty_table_exports_an_empty_file(&table);
    mysql_rows(
        engine,
        &table,
        [
            ", 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '2001:db8::1', '192.168.0.1'",
            ", '00000000-0000-0000-0000-000000000000', '::', '0.0.0.0'",
            ", NULL, NULL, NULL",
            ", NULL, NULL, NULL",
        ],
    );
    table.seed_awkward_texts("body");
    assert_awkward_texts_read_as_written(&table, 14);
    assert_runs_back(
        &table,
        "SELECT id, ST_AsText(shape), ST_SRID(shape), ST_SRID(spot), HEX(bytes), \
         HEX(bits), HEX(wide_bits) FROM {table} ORDER BY id",
    );
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_a_relation_exported_as_sql_runs_back_on_sql_server() {
    // The driver decodes `money` to an `f64`, so `cost` stays below where that
    // holds four decimals: `1000000000000.0001` runs back without its last
    // digit, and the type's extremes round past its range and fail to.
    //
    // `shape` holds no SRID and `variant` only text: the relation's read turns
    // both to text first, so another SRID comes back 0 and any other base type
    // comes back `nvarchar`.
    let table = Throwaway::new(open("dbdelve_MSSQL_URL"), Engine::SqlServer, "dbo", "types");
    table.run(
        "CREATE TABLE {table} (
            id int PRIMARY KEY,
            tiny tinyint, small smallint, whole int, big bigint,
            exact decimal(38, 10), huge numeric(38, 0),
            single real, doubled float, flag bit,
            cost money, small_cost smallmoney,
            body nvarchar(max), label nvarchar(100), ansi varchar(100), letter char(3),
            wide_letter nchar(3), old_text text, old_ntext ntext,
            day date, clock time(7), old datetime, small_old smalldatetime,
            moment datetime2(7), instant datetimeoffset(7),
            ident uniqueidentifier, bytes varbinary(max), fixed binary(4), short varbinary(16),
            picture image, markup xml, variant sql_variant,
            shape geometry, globe geography, path hierarchyid
        )",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run(
        "INSERT INTO {table} VALUES (
            1, 255, 32767, 2147483647, 9223372036854775807,
            1234567890123456789012345678.0123456789, 99999999999999999999999999999999999999,
            CAST(3.4028235E+38 AS real), 1.7976931348623157E+308, 1,
            123456789.1234, 214748.3647,
            N'plain', N'label', 'ansi', 'abc', N'李小龙', 'old', N'old 李',
            '2024-02-29', '23:59:59.9999999', '2024-02-29 12:34:56.997',
            '2024-02-29 12:34:00', '2024-02-29 12:34:56.1234567',
            '2024-02-29 12:34:56.1234567 +05:30',
            'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11', 0x00FF27275C0A, 0xDEADBEEF, 0x00,
            0x00FF, N'<a>it''s &amp; b 李</a>', N'variant',
            geometry::STGeomFromText('LINESTRING(1 2, 3 4)', 0),
            geography::STGeomFromText('POINT(10 20)', 4326),
            hierarchyid::Parse('/1/2/')
        ), (
            2, 0, -32768, -2147483648, -9223372036854775808,
            -0.0000000001, -99999999999999999999999999999999999999,
            -1.5, 5E-324, 0,
            -123456789.1234, -214748.3648,
            N'', N'', '', '', N'', '', N'',
            '0001-01-01', '00:00:00', '1753-01-01 00:00:00',
            '1900-01-01 00:00:00', '0001-01-01 00:00:00',
            '0001-01-01 00:00:00 -14:00',
            '00000000-0000-0000-0000-000000000000', 0x, 0x00000000, 0x,
            0x, N'<a/>', NULL, NULL, NULL, NULL
        ), (
            3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        ), (
            4, NULL, NULL, NULL, NULL, NULL, NULL, 0, 0, NULL, 0, 0,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, '9999-12-31', NULL,
            '9999-12-31 23:59:59.997', '2079-06-06 23:59:00', '9999-12-31 23:59:59.9999999',
            '9999-12-31 23:59:59.9999999 +14:00',
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        )",
    );
    table.seed_awkward_texts("body");
    assert_awkward_texts_read_as_written(&table, 12);
    assert_runs_back(
        &table,
        "SELECT id, shape.STSrid AS shape_srid, globe.STSrid AS globe_srid, \
         CAST(SQL_VARIANT_PROPERTY(variant, 'BaseType') AS nvarchar(40)) AS variant_type \
         FROM {table} ORDER BY id",
    );
}

#[test]
#[ignore = "needs the dev ClickHouse"]
fn live_a_relation_exported_as_sql_runs_back_on_clickhouse() {
    // Every string here is UTF-8: bytes that are not read as `0x…`, and the text
    // of that is what `plain` would run back as, while a `FixedString` refuses
    // it for its length and an `AggregateFunction` state for its bytes.
    //
    // `loose` and `either` hold strings: a cell does not say which of their types
    // it is, so a number in one comes back as the string that spells it.
    let table = Throwaway::new(
        open("dbdelve_CLICKHOUSE_URL"),
        Engine::ClickHouse,
        "dbdelve_dev",
        "types",
    );
    table.run(
        "CREATE TABLE {table} (
            id Int32,
            i8 Nullable(Int8), i64 Nullable(Int64), u64 Nullable(UInt64),
            i128 Nullable(Int128), u256 Nullable(UInt256), i256 Int256,
            exact Nullable(Decimal(38, 18)), wide Nullable(Decimal(76, 38)),
            f32 Nullable(Float32), f64 Nullable(Float64), flag Nullable(Bool),
            body Nullable(String), plain String, low LowCardinality(String),
            low_null LowCardinality(Nullable(String)), fixed Nullable(FixedString(4)),
            day Nullable(Date), day32 Nullable(Date32), moment Nullable(DateTime),
            precise Nullable(DateTime64(3)), tokyo Nullable(DateTime64(6, 'Asia/Tokyo')),
            ident Nullable(UUID), v4 Nullable(IPv4), v6 Nullable(IPv6),
            kind Nullable(Enum8('a' = 1, 'it''s' = 2)),
            ints Array(Int32), texts Array(String), maybe Array(Nullable(String)),
            grid Array(Array(Int32)), counts Map(String, Int32), labels Map(String, String),
            pair Tuple(Int32, String), named Tuple(a Int32, b String),
            spot Point, doc JSON, loose Dynamic, either Variant(Int64, String)
        ) ENGINE = MergeTree ORDER BY id",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run(
        r#"INSERT INTO {table} VALUES (
            1, 127, 9223372036854775807, 18446744073709551615,
            170141183460469231731687303715884105727,
            115792089237316195423570985008687907853269984665640564039457584007913129639935,
            57896044618658097711785492504343953926634992332820282019728792003956564819967,
            12345678901234567890.123456789012345678,
            12345678901234567890123456789012345678.12345678901234567890123456789012345678,
            3.4028235e38, 1.7976931348623157e308, true,
            'plain', 'plain', 'low', 'low', 'abcd',
            '2024-02-29', '2024-02-29', '2024-02-29 12:34:56', '2024-02-29 12:34:56.789',
            '2024-02-29 12:34:56.789012',
            'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '192.168.0.1', '2001:db8::1', 'it''s',
            [1, -2], ['a,b', 'it''s', 'q"uote', 'back\\slash', 'line\none', '', 'NULL'],
            ['x', NULL, 'NULL'], [[1, 2], [], [3]],
            map('a', 1, 'it''s', 2), map('k', 'v''s', 'n', 'line\nbreak'),
            (1, 'it''s'), (2, 'b\\c'),
            (1.5, 2.5), '{"a": [1, 2.5], "q": "it''s\\n"}', 'loose', 'seven'
        ), (
            2, -128, -9223372036854775808, 0,
            -170141183460469231731687303715884105728, 0,
            -57896044618658097711785492504343953926634992332820282019728792003956564819968,
            -0.000000000000000001, 0, nan, -inf, false,
            '', '', '', '', 'ab',
            '1970-01-01', '1900-01-01', '1970-01-01 00:00:00', '1900-01-01 00:00:00.000',
            '1970-01-01 00:00:00.000000',
            '00000000-0000-0000-0000-000000000000', '0.0.0.0', '::', 'a',
            [], [], [], [], map(), map(), (0, ''), (0, ''),
            (0, 0), '{}', 'twelve', 'text'
        ), (
            3, NULL, NULL, NULL, NULL, NULL, 0, NULL, NULL, inf, NULL, NULL,
            NULL, 'x', 'x', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            [], [], [], [], map(), map(), (0, ''), (0, ''), (0, 0), '{}', NULL, NULL
        )"#,
    );
    table.seed_awkward_texts("body");
    assert_awkward_texts_read_as_written(&table, 12);
    assert_runs_back(
        &table,
        "SELECT id, hex(fixed), hex(plain), dynamicType(loose), variantType(either) FROM {table} ORDER BY id",
    );
}

/// A database file of its own, gone with it.
struct DuckDbFile(PathBuf);

impl DuckDbFile {
    fn new(tag: &str) -> Self {
        let name = format!("dbdelve-export-duckdb-{tag}-{}", std::process::id());
        let directory = std::env::temp_dir().join(name);
        _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        Self(directory)
    }

    fn open(&self) -> Connection {
        let path = self.0.join("rows.duckdb");
        drop(::duckdb::Connection::open(&path).unwrap());
        let path = path.to_string_lossy().into_owned();
        Connection::open(ConnectionConfig::duckdb(path, 0)).unwrap()
    }
}

impl Drop for DuckDbFile {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_a_nul_in_text_exported_as_sql_runs_back_on_sql_server() {
    let table = Throwaway::new(open("dbdelve_MSSQL_URL"), Engine::SqlServer, "dbo", "nul");
    table.run("CREATE TABLE {table} (id INT PRIMARY KEY, body NVARCHAR(MAX))");
    assert_nul_in_text_runs_back(&table);
}

/// A schema's tables as the round trips build them: a parent, a child whose
/// key points at it, an empty table, a table whose rows point at each other and,
/// where the engine can declare one, two tables that point at each other.
struct Fixture {
    // Dropped in the order declared, each table before the ones it points at.
    /// The table `b` and then `a`, whose key to `b` is added once both exist.
    /// None on DuckDB, which adds no foreign key by `ALTER TABLE`, so no two of
    /// its tables can point at each other.
    cycle: Option<(Throwaway, Throwaway)>,
    employees: Throwaway,
    empty: Throwaway,
    child: Throwaway,
    parent: Throwaway,
}

impl Fixture {
    /// `tag` keeps the tables of two tests running at once apart.
    fn new(connection: Connection, engine: Engine, schema: &'static str, tag: &str) -> Self {
        let table = |name: &str| {
            Throwaway::new(connection.clone(), engine, schema, &format!("{tag}_{name}"))
        };
        // Declared parent first, so it is dropped last: the child's key holds it.
        let parent = table("parent");
        let child = table("child");
        let empty = table("empty");
        let employees = table("employees");
        let body = match engine {
            Engine::SqlServer => "NVARCHAR(MAX)",
            _ => "TEXT",
        };
        // A table-level key: MySQL parses a column's `REFERENCES` and enforces none.
        parent.run(&format!(
            "CREATE TABLE {{table}} (id INTEGER PRIMARY KEY, body {body})"
        ));
        child.run(&format!(
            "CREATE TABLE {{table}} (id INTEGER PRIMARY KEY, parent_id INTEGER, \
             FOREIGN KEY (parent_id) REFERENCES {} (id))",
            engine.qualified(schema, &parent.name)
        ));
        empty.run("CREATE TABLE {table} (id INTEGER PRIMARY KEY)");
        employees.run(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, manager_id INTEGER, \
             FOREIGN KEY (manager_id) REFERENCES {table} (id))",
        );
        parent.seed_awkward_texts("body");
        child.run(&format!(
            "INSERT INTO {{table}} VALUES (1, {FIRST_TEXT_ID}), (2, NULL)"
        ));
        // Manager 1 comes before its report, manager 4 after its report 3.
        for row in ["(1, NULL)", "(2, 1)", "(4, 1)", "(3, 4)"] {
            employees.run(&format!("INSERT INTO {{table}} VALUES {row}"));
        }
        let cycle = (engine != Engine::DuckDb).then(|| {
            let first = table("cycle_a");
            let mut second = table("cycle_b");
            first.run("CREATE TABLE {table} (id INTEGER PRIMARY KEY, b_id INTEGER)");
            second.run(&format!(
                "CREATE TABLE {{table}} (id INTEGER PRIMARY KEY, a_id INTEGER, \
                 FOREIGN KEY (a_id) REFERENCES {} (id))",
                engine.qualified(schema, &first.name)
            ));
            first.run(&format!(
                "ALTER TABLE {{table}} ADD CONSTRAINT {{name}}_to_b \
                 FOREIGN KEY (b_id) REFERENCES {} (id)",
                engine.qualified(schema, &second.name)
            ));
            // Whichever goes first is held by the other's key, so `b` takes
            // `a`'s with it.
            let unkeyed = first.named(match engine {
                Engine::MySql | Engine::MariaDb => {
                    "ALTER TABLE {table} DROP FOREIGN KEY {name}_to_b"
                }
                _ => "ALTER TABLE {table} DROP CONSTRAINT {name}_to_b",
            });
            second.drops.insert(0, unkeyed);
            first.run("INSERT INTO {table} VALUES (1, NULL)");
            second.run("INSERT INTO {table} VALUES (1, 1)");
            first.run("UPDATE {table} SET b_id = 1");
            (second, first)
        });
        Self {
            cycle,
            employees,
            empty,
            child,
            parent,
        }
    }

    /// `tables` dropped, keys and all, so the file has to bring them back.
    fn drop_tables(&self, tables: &[&Throwaway]) {
        if let Some((second, _)) = &self.cycle {
            second.run(&second.drops[0]);
        }
        for table in tables {
            table.run("DROP TABLE {table}");
        }
    }

    /// The tables of the cycles, named in the order `dependency_order` meets them.
    fn cyclic(&self) -> Vec<&Throwaway> {
        let mut cyclic = vec![&self.employees];
        if let Some((second, first)) = &self.cycle {
            cyclic.extend([second, first]);
        }
        cyclic
    }

    /// Every table, each before none it points at.
    fn everything(&self) -> Vec<&Throwaway> {
        let mut tables = vec![&self.child, &self.empty];
        tables.extend(self.cyclic());
        tables.push(&self.parent);
        tables
    }

    fn export(&self, tables: &[&Throwaway], structure: bool, rows: bool) -> Result<String, Ended> {
        let path = self.parent.directory.join("schema.sql");
        _ = std::fs::remove_file(&path);
        let request = SchemaRequest {
            tables: tables.iter().map(|table| table.name.clone()).collect(),
            structure,
            rows,
            partitioned: Vec::new(),
        };
        let written = export_schema(
            &self.parent.connection,
            self.parent.schema,
            &request,
            false,
            self.parent.engine,
            &path,
            &ExportProgress::default(),
        )?;
        let rows_in = tables.iter().map(|table| table.rows().rows.len()).sum();
        assert_eq!(written, if rows { rows_in } else { 0 });
        Ok(std::fs::read_to_string(&path).unwrap())
    }
}

/// The fixture exported as one schema with every table named before the ones
/// it points at, dropped, and run back. An engine that refuses a cycle must
/// name just its tables, and still run back the rest.
fn assert_a_schema_runs_back(connection: Connection, engine: Engine, schema: &'static str) {
    let fixture = Fixture::new(connection, engine, schema, "schema");
    let replay = Target::built_in(engine)
        .exports_schema()
        .expect("the engine exports a schema");
    let mut tables = fixture.everything();
    if replay.foreign_keys == ForeignKeyReplay::RefusesCycles {
        match fixture.export(&tables, true, true) {
            Err(Ended::Failed(message)) => {
                for table in &tables {
                    let cyclic = fixture.cyclic().iter().any(|each| each.name == table.name);
                    assert_eq!(message.contains(&table.name), cyclic, "{message}");
                }
            }
            other => panic!("{engine:?}: {other:?}"),
        }
        let cyclic = fixture.cyclic();
        tables.retain(|table| !cyclic.iter().any(|each| each.name == table.name));
    }
    let befores: Vec<QueryResult> = tables.iter().map(|table| table.rows()).collect();
    let sql = fixture
        .export(&tables, true, true)
        .expect("the export finishes");
    let count = match tables.len() {
        1 => "1 table".to_string(),
        count => format!("{count} tables"),
    };
    assert!(
        sql.starts_with(&format!(
            "-- Schema \"{schema}\" exported by DBDelve: {count}, structure and rows."
        )),
        "{sql}"
    );
    // The rows land where the `CREATE` before them put the table, whichever
    // schema the file is run in.
    let qualified = format!("INSERT INTO {}.", engine.quote_identifier(schema));
    assert_eq!(
        sql.contains(&qualified),
        replay.names.qualifies(schema),
        "{engine:?}: {sql}"
    );

    fixture.drop_tables(&tables);
    let problems = fixture.parent.replay(&sql);
    assert!(
        problems.is_empty(),
        "{engine:?}: {sql}\n{}",
        problems.join("\n")
    );
    for (table, before) in tables.iter().zip(&befores) {
        let problems = differences(before, &table.rows(), None);
        assert!(problems.is_empty(), "{engine:?}: {}", problems.join("\n"));
    }
    // Every key is back: a row naming no row is refused.
    let mut keyed = vec![("parent_id", &fixture.child)];
    if tables
        .iter()
        .any(|table| table.name == fixture.employees.name)
    {
        keyed.push(("manager_id", &fixture.employees));
    }
    if let Some((second, first)) = &fixture.cycle {
        keyed.extend([("b_id", first), ("a_id", second)]);
    }
    for (column, table) in keyed {
        let sql = table.named(&format!(
            "INSERT INTO {{table}} (id, {column}) VALUES (999, 1000)"
        ));
        let inserted = table
            .connection
            .query(&sql, &CancelToken::default(), Fetch::default());
        assert!(inserted.is_err(), "{engine:?}: `{sql}` ran with no key");
    }
}

#[test]
fn a_schema_exported_as_sql_runs_back_on_duckdb() {
    let file = DuckDbFile::new("schema");
    assert_a_schema_runs_back(file.open(), Engine::DuckDb, "main");
}

/// DuckDB's DDL names a table outside `main` with its schema, so each `INSERT`
/// has to as well, or the rows fill a table of the same name in `main`.
#[test]
fn a_schema_outside_main_fills_its_own_tables_on_duckdb() {
    let file = DuckDbFile::new("outside");
    let connection = file.open();
    let table = Throwaway::new(connection.clone(), Engine::DuckDb, "analytics", "outside");
    table.run("CREATE SCHEMA IF NOT EXISTS {schema}");
    table.run("CREATE TABLE {table} (id integer PRIMARY KEY, body varchar)");
    table.run("INSERT INTO {table} VALUES (1, 'one'), (2, 'two')");
    table.run("CREATE TABLE main.\"{name}\" (id integer PRIMARY KEY, body varchar)");
    let before = table.rows();
    let path = table.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: vec![table.name.clone()],
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &connection,
        "analytics",
        &request,
        false,
        Engine::DuckDb,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();

    table.run("DROP TABLE {table}");
    let problems = table.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let problems = differences(&before, &table.rows(), None);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let in_main = table.run("SELECT count(*) FROM main.\"{name}\"");
    assert_eq!(in_main.rows[0].get(0), Some("0"), "{sql}");
}

#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_schema_exported_as_sql_runs_back_on_postgres() {
    assert_a_schema_runs_back(postgres(), Engine::Postgres, "public");
}

/// The export's session has the profile's schema first on its path, and
/// Postgres names a schema only where the path does not reach it. The file
/// runs back on a session whose path the schema is not on.
#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_schema_on_the_path_is_named_throughout_on_postgres() {
    let schema: &'static str =
        Box::leak(format!("dbdelve_export_path_{}", std::process::id()).into_boxed_str());
    let exporting = postgres();
    let mut parent = Throwaway::new(exporting.clone(), Engine::Postgres, schema, "parent");
    let child = Throwaway::new(exporting.clone(), Engine::Postgres, schema, "child");
    parent.run("DROP SCHEMA IF EXISTS {schema} CASCADE");
    parent.run("CREATE SCHEMA {schema}");
    parent.drop_after("DROP SCHEMA IF EXISTS {schema} CASCADE");
    exporting.set_schema(Some(schema));
    parent.run("CREATE TYPE {schema}.mood AS ENUM ('calm', 'cross')");
    parent.run("CREATE TABLE {table} (id int PRIMARY KEY)");
    parent.run("INSERT INTO {table} VALUES (1)");
    child.run(&format!(
        "CREATE TABLE {{table}} (id serial PRIMARY KEY, \
         parent_id int REFERENCES {} (id), mood {schema}.mood)",
        parent.named("{table}")
    ));
    child.run("CREATE INDEX ON {table} (parent_id)");
    child.run("INSERT INTO {table} (parent_id, mood) VALUES (1, 'calm'), (1, 'cross')");
    let befores = [parent.rows(), child.rows()];

    let path = parent.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: vec![child.name.clone(), parent.name.clone()],
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &exporting,
        schema,
        &request,
        false,
        Engine::Postgres,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();

    child.run("DROP TABLE {table}");
    parent.run("DROP TABLE {table}");
    // A session of its own, on the server's default path; the enum, which
    // the export does not write, is still there.
    let replaying = Throwaway::new(postgres(), Engine::Postgres, schema, "replay");
    let path_now = replaying.run("SHOW search_path");
    assert!(
        !path_now.rows[0].get(0).unwrap_or_default().contains(schema),
        "{path_now:?}"
    );
    let problems = replaying.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    for (table, before) in [&parent, &child].iter().zip(&befores) {
        let problems = differences(before, &table.rows(), None);
        assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    }
}

#[test]
#[ignore = "needs the dev MySQL"]
fn live_a_schema_exported_as_sql_runs_back_on_mysql() {
    let connection = open("dbdelve_MYSQL_URL");
    assert_a_schema_runs_back(connection.clone(), Engine::MySql, "dbdelve_dev");
    let checks = connection
        .query(
            "SELECT @@FOREIGN_KEY_CHECKS",
            &CancelToken::default(),
            Fetch::default(),
        )
        .unwrap();
    assert_eq!(checks.rows[0].get(0), Some("1"));
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_a_schema_exported_as_sql_runs_back_on_sql_server() {
    assert_a_schema_runs_back(open("dbdelve_MSSQL_URL"), Engine::SqlServer, "dbo");
}

#[test]
#[ignore = "needs the dev MySQL"]
fn live_a_rows_only_file_turns_checks_off_where_the_engine_does() {
    let fixture = Fixture::new(
        open("dbdelve_MYSQL_URL"),
        Engine::MySql,
        "dbdelve_dev",
        "rows",
    );
    assert_eq!(
        Target::built_in(Engine::MySql)
            .exports_schema()
            .map(|export| export.foreign_keys),
        Some(ForeignKeyReplay::ChecksOff)
    );
    let (off, on) = crate::db::checks_off(Engine::MySql).expect("MySQL turns its checks off");
    let sql = fixture
        .export(&fixture.everything(), false, true)
        .expect("the export finishes");
    let (header, body) = sql.split_once("\n\n").expect("a header");
    assert!(header.contains("rows only"), "{sql}");
    // With the checks off, the order the rows come in cannot fail them.
    assert!(!header.contains("reference each other"), "{sql}");
    assert!(body.starts_with(off), "{sql}");
    assert!(body.trim_end().ends_with(on), "{sql}");
    assert!(!sql.contains("CREATE TABLE"), "{sql}");
}

#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_schema_with_sequences_runs_back_on_postgres() {
    let mut serial = Throwaway::new(postgres(), Engine::Postgres, "public", "serial");
    // Left behind if the file stops before its `OWNED BY` ties it to the table.
    serial.drop_after("DROP SEQUENCE IF EXISTS \"{schema}\".\"{name}_id_seq\"");
    let identity = Throwaway::new(postgres(), Engine::Postgres, "public", "identity");
    // Its `CREATE TABLE` names none of these options, so a file that left them
    // out would make an ascending sequence and refuse the `setval` to -5.
    let descending = Throwaway::new(postgres(), Engine::Postgres, "public", "descending");
    serial.run("CREATE TABLE {table} (id serial PRIMARY KEY, body text)");
    identity.run(
        "CREATE TABLE {table} (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, body text)",
    );
    descending.run(
        "CREATE TABLE {table} (id integer GENERATED ALWAYS AS IDENTITY \
         (START WITH -1 INCREMENT BY -1) PRIMARY KEY, body text)",
    );
    let tables = [&serial, &identity, &descending];
    for table in tables {
        table.run("INSERT INTO {table} (body) VALUES ('one'), ('two'), ('three')");
        // A gap, so the next id comes from the sequence and not the row count,
        // and two values taken and never written, so not from `MAX(id)` either.
        table.run("DELETE FROM {table} WHERE id IN (2, -2)");
        table.run("SELECT nextval(pg_catalog.pg_get_serial_sequence('{table}', 'id'))");
        table.run("SELECT nextval(pg_catalog.pg_get_serial_sequence('{table}', 'id'))");
    }
    let path = serial.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: tables.iter().map(|table| table.name.clone()).collect(),
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &serial.connection,
        "public",
        &request,
        false,
        Engine::Postgres,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();
    assert!(
        sql.contains("Only tables and the sequences their columns use are written"),
        "{sql}"
    );

    for table in tables {
        table.run("DROP TABLE {table}");
    }
    let problems = serial.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    for (table, expected) in tables.into_iter().zip(["6", "6", "-6"]) {
        let next = table.run("INSERT INTO {table} (body) VALUES ('next') RETURNING id");
        assert_eq!(next.rows[0].get(0), Some(expected), "{sql}");
    }
}

/// A default may name a sequence no exported table owns: one an unticked
/// table owns, or one owned by nothing. The file creates it all the same, and
/// sets it where it stood.
#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_sequence_no_exported_table_owns_is_created_on_postgres() {
    let mut owner = Throwaway::new(postgres(), Engine::Postgres, "public", "seq_owner");
    owner.drop_after("DROP SEQUENCE IF EXISTS \"{schema}\".\"{name}_id_seq\"");
    let mut user = Throwaway::new(postgres(), Engine::Postgres, "public", "seq_user");
    user.drop_after("DROP SEQUENCE IF EXISTS \"{schema}\".\"{name}_shared\"");
    owner.run("CREATE TABLE {table} (id serial PRIMARY KEY)");
    user.run("CREATE SEQUENCE \"{schema}\".\"{name}_shared\" START WITH 40");
    user.run(&format!(
        "CREATE TABLE {{table}} (\
         id integer DEFAULT nextval('\"{0}_id_seq\"') PRIMARY KEY, \
         other integer DEFAULT nextval('\"{{name}}_shared\"'))",
        owner.name
    ));
    user.run("INSERT INTO {table} DEFAULT VALUES");
    user.run("INSERT INTO {table} DEFAULT VALUES");
    let before = user.rows();

    let path = user.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: vec![user.name.clone()],
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &user.connection,
        "public",
        &request,
        false,
        Engine::Postgres,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();
    assert!(!sql.contains(" OWNED BY "), "{sql}");

    // Into a database where neither the owner nor the shared sequence is.
    user.run("DROP TABLE {table}");
    owner.run("DROP TABLE {table}");
    user.run("DROP SEQUENCE \"{schema}\".\"{name}_shared\"");
    let problems = user.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let problems = differences(&before, &user.rows(), None);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let next = user.run("INSERT INTO {table} DEFAULT VALUES RETURNING id, other");
    assert_eq!(next.rows[0].get(0), Some("3"), "{sql}");
    assert_eq!(next.rows[0].get(1), Some("42"), "{sql}");
}

/// An identity column's sequence is made by its table's `CREATE` under a
/// name of the server's choosing, so a default naming it cannot be written
/// with it; without its owner, the sequence is created on its own.
#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_default_on_an_identity_sequence_is_refused_with_its_owner_on_postgres() {
    let mut owner = Throwaway::new(postgres(), Engine::Postgres, "public", "identity_owner");
    owner.drop_after("DROP SEQUENCE IF EXISTS \"{schema}\".\"{name}_counter\"");
    let borrower = Throwaway::new(postgres(), Engine::Postgres, "public", "identity_borrower");
    owner.run(
        "CREATE TABLE {table} (id integer GENERATED BY DEFAULT AS IDENTITY \
         (SEQUENCE NAME \"{schema}\".\"{name}_counter\") PRIMARY KEY)",
    );
    borrower.run(&format!(
        "CREATE TABLE {{table}} (id integer DEFAULT nextval('\"{}_counter\"') PRIMARY KEY)",
        owner.name
    ));
    owner.run("INSERT INTO {table} DEFAULT VALUES");
    borrower.run("INSERT INTO {table} DEFAULT VALUES");

    let export = |tables: Vec<String>| {
        let request = SchemaRequest {
            tables,
            structure: true,
            rows: true,
            partitioned: Vec::new(),
        };
        let path = borrower.directory.join("schema.sql");
        export_schema(
            &borrower.connection,
            "public",
            &request,
            false,
            Engine::Postgres,
            &path,
            &ExportProgress::default(),
        )
        .map(|_| std::fs::read_to_string(&path).unwrap())
    };
    match export(vec![borrower.name.clone(), owner.name.clone()]) {
        Err(Ended::Failed(message)) => {
            assert!(
                message.contains(&format!("the default of {}.id", borrower.name))
                    && message.contains(&format!("identity column {}.id", owner.name)),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }

    let sql = export(vec![borrower.name.clone()]).expect("the export finishes");
    let before = borrower.rows();
    borrower.run("DROP TABLE {table}");
    owner.run("DROP TABLE {table}");
    let problems = borrower.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let problems = differences(&before, &borrower.rows(), None);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let next = borrower.run("INSERT INTO {table} DEFAULT VALUES RETURNING id");
    assert_eq!(next.rows[0].get(0), Some("3"), "{sql}");
}

/// No file writes an inheritance yet, so a table in one is refused rather
/// than written as a table on its own, or a parent with its children's rows.
#[test]
#[ignore = "needs the dev Postgres"]
fn live_a_table_in_an_inheritance_is_refused_on_postgres() {
    let schema: &'static str =
        Box::leak(format!("dbdelve_export_family_{}", std::process::id()).into_boxed_str());
    // Dropped child first, as declared last.
    let parent = Throwaway::new(postgres(), Engine::Postgres, "public", "inherited");
    let child = Throwaway::new(postgres(), Engine::Postgres, "public", "inheriting");
    parent.run("CREATE TABLE {table} (id int)");
    child.run(&format!(
        "CREATE TABLE {{table}} () INHERITS ({})",
        parent.named("{table}")
    ));
    // A partition whose parent is in another schema is not a partition of
    // this schema's, so it is offered as a table.
    let mut partition = Throwaway::new(postgres(), Engine::Postgres, "public", "partition");
    partition.run(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"));
    partition.run(&format!("CREATE SCHEMA \"{schema}\""));
    partition.drop_after(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"));
    partition.run(&format!(
        "CREATE TABLE \"{schema}\".events (id int) PARTITION BY RANGE (id)"
    ));
    partition.run(&format!(
        "CREATE TABLE {{table}} PARTITION OF \"{schema}\".events FOR VALUES FROM (0) TO (10)"
    ));

    let export = |table: &Throwaway| {
        let request = SchemaRequest {
            tables: vec![table.name.clone()],
            structure: true,
            rows: true,
            partitioned: Vec::new(),
        };
        export_schema(
            &table.connection,
            "public",
            &request,
            false,
            Engine::Postgres,
            &table.directory.join("schema.sql"),
            &ExportProgress::default(),
        )
    };
    let refused = |table: &Throwaway, expected: &str| match export(table) {
        Err(Ended::Failed(message)) => {
            assert!(message.contains(&table.name), "{message}");
            assert!(message.contains(expected), "{message}");
        }
        other => panic!("{other:?}"),
    };
    refused(&child, &format!("it inherits from public.{}", parent.name));
    refused(&parent, &format!("public.{} inherit from it", child.name));
    refused(&partition, &format!("it inherits from {schema}.events"));
}

/// A key that does not check its rows holds an orphan the file has to carry,
/// and comes back as unchecked as it was: disabled, or enabled and untrusted.
#[test]
#[ignore = "needs the dev SQL Server"]
fn live_an_unchecked_foreign_key_runs_back_as_it_was_on_sql_server() {
    let parent = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "nocheck_parent",
    );
    let disabled = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "nocheck_off",
    );
    let untrusted = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "nocheck_on",
    );
    for table in [&untrusted, &disabled, &parent] {
        table.run("DROP TABLE IF EXISTS {table}");
    }
    parent.run("CREATE TABLE {table} (id int PRIMARY KEY)");
    parent.run("INSERT INTO {table} VALUES (1)");
    for child in [&disabled, &untrusted] {
        child.run(&format!(
            "CREATE TABLE {{table}} (id int PRIMARY KEY, parent_id int \
             CONSTRAINT {{name}}_fk REFERENCES {} (id))",
            parent.named("{table}")
        ));
        child.run("ALTER TABLE {table} NOCHECK CONSTRAINT {name}_fk");
        child.run("INSERT INTO {table} VALUES (1, 1), (2, 99)");
    }
    untrusted.run("ALTER TABLE {table} WITH NOCHECK CHECK CONSTRAINT {name}_fk");
    let state = |table: &Throwaway| {
        let result = table.run(
            "SELECT CONCAT(is_disabled, is_not_trusted) FROM sys.foreign_keys \
             WHERE name = '{name}_fk'",
        );
        result.rows[0].get(0).map(str::to_string)
    };
    assert_eq!(state(&disabled).as_deref(), Some("11"));
    assert_eq!(state(&untrusted).as_deref(), Some("01"));
    let tables = [&untrusted, &disabled, &parent];
    let befores: Vec<QueryResult> = tables.iter().map(|table| table.rows()).collect();

    let path = parent.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: tables.iter().map(|table| table.name.clone()).collect(),
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &parent.connection,
        "dbo",
        &request,
        false,
        Engine::SqlServer,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();

    for table in tables {
        table.run("DROP TABLE {table}");
    }
    let problems = parent.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    for (table, before) in tables.iter().zip(&befores) {
        let problems = differences(before, &table.rows(), None);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }
    assert_eq!(state(&disabled).as_deref(), Some("11"), "{sql}");
    assert_eq!(state(&untrusted).as_deref(), Some("01"), "{sql}");
}

/// A CHECK that does not check its rows may hold rows it would refuse, and
/// comes back as unchecked as it was: disabled, or enabled and untrusted.
#[test]
#[ignore = "needs the dev SQL Server"]
fn live_an_unchecked_check_runs_back_as_it_was_on_sql_server() {
    let table = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "unchecked_check",
    );
    table.run("DROP TABLE IF EXISTS {table}");
    table.run(
        "CREATE TABLE {table} (id int PRIMARY KEY, \
         amount int CONSTRAINT {name}_off CHECK (amount > 0), \
         size int CONSTRAINT {name}_untrusted CHECK (size < 10), \
         kept int CONSTRAINT {name}_kept CHECK (kept >= 0))",
    );
    table.run("ALTER TABLE {table} NOCHECK CONSTRAINT {name}_off");
    table.run("ALTER TABLE {table} NOCHECK CONSTRAINT {name}_untrusted");
    table.run("INSERT INTO {table} VALUES (1, -1, 50, 0), (2, 5, 1, 1)");
    table.run("ALTER TABLE {table} WITH NOCHECK CHECK CONSTRAINT {name}_untrusted");
    let states = || {
        table
            .run(
                "SELECT name + ':' + CONCAT(is_disabled, is_not_trusted) FROM sys.check_constraints \
                 WHERE parent_object_id = OBJECT_ID('{table}') ORDER BY name",
            )
            .rows
            .iter()
            .filter_map(|row| row.get(0).map(str::to_string))
            .collect::<Vec<_>>()
    };
    let expected = vec![
        format!("{}_kept:00", table.name),
        format!("{}_off:11", table.name),
        format!("{}_untrusted:01", table.name),
    ];
    assert_eq!(states(), expected);
    let before = table.rows();

    let path = table.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: vec![table.name.clone()],
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &table.connection,
        "dbo",
        &request,
        false,
        Engine::SqlServer,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();

    table.run("DROP TABLE {table}");
    let problems = table.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let problems = differences(&before, &table.rows(), None);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    assert_eq!(states(), expected, "{sql}");
}

/// A key the replication agent's writes skip comes back skipping them.
#[test]
#[ignore = "needs the dev SQL Server"]
fn live_a_not_for_replication_key_runs_back_as_one_on_sql_server() {
    let parent = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "replicated_parent",
    );
    let child = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "replicated_child",
    );
    child.run("DROP TABLE IF EXISTS {table}");
    parent.run("DROP TABLE IF EXISTS {table}");
    parent.run("CREATE TABLE {table} (id int PRIMARY KEY)");
    parent.run("INSERT INTO {table} VALUES (1)");
    child.run(&format!(
        "CREATE TABLE {{table}} (id int PRIMARY KEY, parent_id int \
         CONSTRAINT {{name}}_fk REFERENCES {} (id) NOT FOR REPLICATION)",
        parent.named("{table}")
    ));
    child.run("INSERT INTO {table} VALUES (1, 1)");
    let replicated = || {
        let result = child.run(
            "SELECT CONCAT(is_not_for_replication, is_disabled) FROM sys.foreign_keys \
             WHERE name = '{name}_fk'",
        );
        result.rows[0].get(0).map(str::to_string)
    };
    assert_eq!(replicated().as_deref(), Some("10"));

    let path = parent.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: vec![child.name.clone(), parent.name.clone()],
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &parent.connection,
        "dbo",
        &request,
        false,
        Engine::SqlServer,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();

    child.run("DROP TABLE {table}");
    parent.run("DROP TABLE {table}");
    let problems = parent.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    assert_eq!(replicated().as_deref(), Some("10"), "{sql}");
}

/// An alias type is named by its owner, and the file is run back: a name
/// that reads as statements stays one quoted name.
#[test]
#[ignore = "needs a live SQL Server: set dbdelve_MSSQL_URL"]
fn live_an_alias_type_named_like_statements_runs_back_as_one_name_on_sql_server() {
    let table = Throwaway::new(
        open("dbdelve_MSSQL_URL"),
        Engine::SqlServer,
        "dbo",
        "alias_typed",
    );
    let alias = "[int); SELECT 1 AS \"x]]\"; --]";
    table.run("DROP TABLE IF EXISTS {table}");
    table.run(&format!("DROP TYPE IF EXISTS dbo.{alias}"));
    table.run(&format!("CREATE TYPE dbo.{alias} FROM int NOT NULL"));
    table.run(&format!(
        "CREATE TABLE {{table}} (id int PRIMARY KEY, n dbo.{alias})"
    ));
    table.run("INSERT INTO {table} VALUES (1, 7)");
    let before = table.rows();

    let path = table.directory.join("schema.sql");
    let request = SchemaRequest {
        tables: vec![table.name.clone()],
        structure: true,
        rows: true,
        partitioned: Vec::new(),
    };
    export_schema(
        &table.connection,
        "dbo",
        &request,
        false,
        Engine::SqlServer,
        &path,
        &ExportProgress::default(),
    )
    .expect("the export finishes");
    let sql = std::fs::read_to_string(&path).unwrap();
    assert!(
        sql.contains(r#""n" "dbo"."int); SELECT 1 AS ""x]""; --" NOT NULL"#),
        "{sql}"
    );

    table.run("DROP TABLE {table}");
    let problems = table.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    let differences = differences(&before, &table.rows(), None);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    table.run("DROP TABLE {table}");
    table.run(&format!("DROP TYPE dbo.{alias}"));
}

#[test]
fn a_rows_only_schema_names_its_missing_and_cyclic_tables_on_duckdb() {
    let file = DuckDbFile::new("schema-rows");
    let fixture = Fixture::new(file.open(), Engine::DuckDb, "main", "rows");
    let sql = fixture
        .export(&[&fixture.child, &fixture.employees], false, true)
        .expect("the export finishes");
    assert!(
        sql.contains(&format!(
            "-- Referenced but not exported: {}.\n",
            fixture.parent.name
        )),
        "{sql}"
    );
    assert!(
        sql.contains(&format!(
            "-- These tables reference each other, so their rows may not run back in this order: {}.\n",
            fixture.employees.name
        )),
        "{sql}"
    );
}

/// A table's key to itself is in its own `CREATE`, so without rows it is no
/// cycle to refuse.
#[test]
fn a_self_reference_exports_as_structure_alone_on_duckdb() {
    let file = DuckDbFile::new("schema-self");
    let fixture = Fixture::new(file.open(), Engine::DuckDb, "main", "self");
    let tables = [&fixture.employees, &fixture.child, &fixture.parent];
    let sql = fixture
        .export(&tables, true, false)
        .expect("the structure alone exports");
    assert!(!sql.contains("reference each other"), "{sql}");
    fixture.drop_tables(&tables);
    let problems = fixture.parent.replay(&sql);
    assert!(problems.is_empty(), "{sql}\n{}", problems.join("\n"));
    for table in tables {
        assert!(table.rows().rows.is_empty(), "{}", table.name);
    }
    // With the rows, a manager may come after the employee who names them.
    assert!(matches!(
        fixture.export(&[&fixture.employees], true, true),
        Err(Ended::Failed(message)) if message.contains(&fixture.employees.name)
    ));
}

#[test]
fn a_schema_export_that_ends_early_leaves_the_file_that_was_there() {
    let file = DuckDbFile::new("schema-ends");
    let table = Throwaway::new(file.open(), Engine::DuckDb, "main", "kept");
    table.run("CREATE TABLE {table} (id INTEGER PRIMARY KEY)");
    let path = table.directory.join("schema.sql");
    std::fs::write(&path, "kept").unwrap();
    let export = |tables: &[String], progress: &ExportProgress| {
        let request = SchemaRequest {
            tables: tables.to_vec(),
            structure: true,
            rows: true,
            partitioned: Vec::new(),
        };
        export_schema(
            &table.connection,
            "main",
            &request,
            false,
            Engine::DuckDb,
            &path,
            progress,
        )
    };

    let missing = [table.name.clone(), "dbdelve_no_such_table".to_string()];
    match export(&missing, &ExportProgress::default()) {
        Err(Ended::Failed(message)) => {
            assert!(message.contains("dbdelve_no_such_table"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    let cancelled = ExportProgress::default();
    cancelled.cancelled.store(true, Ordering::Relaxed);
    assert_eq!(
        export(std::slice::from_ref(&table.name), &cancelled),
        Err(Ended::Cancelled)
    );

    assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
    let partials = std::fs::read_dir(&table.directory)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".partial")
        })
        .count();
    assert_eq!(partials, 0);
}

#[test]
fn a_nul_in_text_exported_as_sql_runs_back_on_duckdb() {
    let file = DuckDbFile::new("nul");
    let table = Throwaway::new(file.open(), Engine::DuckDb, "main", "nul");
    table.run("CREATE TABLE {table} (id INTEGER PRIMARY KEY, body VARCHAR)");
    assert_nul_in_text_runs_back(&table);
}

#[test]
fn a_relation_exported_as_sql_runs_back_on_duckdb() {
    let file = DuckDbFile::new("types");
    // Nested values are held to what Arrow's text keeps and a cast reads back:
    // it does not quote, so `['a,b']` runs back as two items and `['NULL']` as a
    // NULL, a quote or comma in a struct's text fails the cast, a `BLOB` in a
    // list loses its bytes, and neither a `MAP` nor a `UNION` is read at all.
    let table = Throwaway::new(file.open(), Engine::DuckDb, "main", "types");
    table.run(
        "CREATE TABLE {table} (
            id INTEGER PRIMARY KEY,
            tiny TINYINT, big BIGINT, ubig UBIGINT, huge HUGEINT, uhuge UHUGEINT,
            exact DECIMAL(38, 10), single FLOAT, doubled DOUBLE, flag BOOLEAN,
            body VARCHAR, day DATE, clock TIME, moment TIMESTAMP, second TIMESTAMP_S,
            milli TIMESTAMP_MS, nano TIMESTAMP_NS, instant TIMESTAMPTZ, clock_tz TIMETZ,
            ident UUID, bytes BLOB, bits BIT, span INTERVAL, kind ENUM('a', 'it''s'),
            ints INTEGER[], words VARCHAR[], triple INTEGER[3],
            record STRUCT(a INTEGER, b VARCHAR)
        )",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run(
        "INSERT INTO {table} VALUES (
            1, 127, 9223372036854775807, 18446744073709551615,
            170141183460469231731687303715884105727,
            340282366920938463463374607431768211455,
            1234567890123456789012345678.0123456789,
            3.4028235e38, 1.7976931348623157e308, true,
            'plain', '2024-02-29', '23:59:59.999999', '2024-02-29 12:34:56.789012',
            '2024-02-29 12:34:56', '2024-02-29 12:34:56.789', '2024-02-29 12:34:56.789012345',
            '2024-03-10 12:34:56.789012+05:30', '12:34:56+05:30',
            'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '\\x00\\xFF''\\x5C\\x0A'::BLOB, '101',
            INTERVAL '1 year 2 months 3 days 04:05:06.789', 'it''s',
            [1, NULL, 3], ['plain', 'words'],
            [1, 2, 3], {'a': 1, 'b': 'plain'}
        ), (
            2, -128, -9223372036854775808, 0,
            -170141183460469231731687303715884105728, 0,
            -0.0000000001, 'NaN', 'Infinity', false,
            '', '-infinity', '00:00:00', 'infinity',
            '1970-01-01 00:00:00', '1970-01-01 00:00:00', '1970-01-01 00:00:00',
            'infinity', '00:00:00+00',
            '00000000-0000-0000-0000-000000000000', ''::BLOB, '0',
            INTERVAL '-1 day', 'a',
            [], [], [0, 0, 0], {'a': NULL, 'b': NULL}
        ), (
            3, NULL, NULL, NULL, NULL, NULL, NULL, '-Infinity', 5e-324, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        ), (
            4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        )",
    );
    table.seed_awkward_texts("body");
    assert_awkward_texts_read_as_written(&table, 10);
    assert_runs_back(&table, "SELECT id, hex(bytes) FROM {table} ORDER BY id");
}

#[test]
#[ignore = "needs the dev Postgres"]
fn live_server_filled_columns_exported_as_sql_runs_back_on_postgres() {
    let table = Throwaway::new(postgres(), Engine::Postgres, "public", "filled");
    table.run(
        "CREATE TABLE {table} (
            id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
            soft int GENERATED BY DEFAULT AS IDENTITY,
            tally serial,
            twice int GENERATED ALWAYS AS (soft * 2) STORED,
            note text
        )",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run(
        "INSERT INTO {table} (id, soft, tally, note) OVERRIDING SYSTEM VALUE \
         VALUES (5, 50, 500, 'a'), (7, 70, 700, NULL)",
    );
    assert_runs_back(
        &table,
        "SELECT id, soft, tally, twice FROM {table} ORDER BY id",
    );
    assert_a_query_runs_back(
        &table,
        "SELECT note, twice, tally, soft, id AS ident FROM {table} ORDER BY id",
    );
}

fn assert_server_filled_columns_run_back_on(table: &Throwaway) {
    table.run(
        "CREATE TABLE {table} (
            id INT AUTO_INCREMENT PRIMARY KEY,
            n INT,
            twice INT GENERATED ALWAYS AS (n * 2) VIRTUAL,
            thrice INT GENERATED ALWAYS AS (n * 3) STORED,
            note VARCHAR(10)
        )",
    );
    assert_an_empty_table_exports_an_empty_file(table);
    table.run("INSERT INTO {table} (id, n, note) VALUES (5, 1, 'a'), (7, 2, NULL)");
    assert_runs_back(
        table,
        "SELECT id, n, twice, thrice FROM {table} ORDER BY id",
    );
}

#[test]
#[ignore = "needs the dev MySQL"]
fn live_server_filled_columns_exported_as_sql_runs_back_on_mysql() {
    let connection = open("dbdelve_MYSQL_URL");
    let table = Throwaway::new(connection, Engine::MySql, "dbdelve_dev", "filled");
    assert_server_filled_columns_run_back_on(&table);
}

#[test]
#[ignore = "needs the dev MariaDB"]
fn live_server_filled_columns_exported_as_sql_runs_back_on_mariadb() {
    let connection = open("dbdelve_MARIADB_URL");
    let table = Throwaway::new(connection, Engine::MariaDb, "dbdelve_dev", "filled");
    assert_server_filled_columns_run_back_on(&table);
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_server_filled_columns_exported_as_sql_runs_back_on_sql_server() {
    let connection = open("dbdelve_MSSQL_URL");
    let mut table = Throwaway::new(connection, Engine::SqlServer, "dbo", "filled");
    table.restamped = Some("stamp");
    table.run(
        "CREATE TABLE {table} (
            id int IDENTITY(1, 1) PRIMARY KEY,
            twice AS (id * 2),
            thrice AS (id * 3) PERSISTED,
            stamp rowversion,
            note nvarchar(10)
        )",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    // A gap in the ids, which numbering the rows again would close.
    table.run("INSERT INTO {table} (note) VALUES ('a'), ('b'), (NULL)");
    table.run("DELETE FROM {table} WHERE id = 2");
    assert_runs_back(&table, "SELECT id, twice, thrice FROM {table} ORDER BY id");
    assert_a_query_runs_back(
        &table,
        "SELECT note, stamp, thrice, twice, id AS ident FROM {table} ORDER BY id",
    );

    // The switch holds across statements sent apart on the one session.
    let before = table.rows();
    let (_, file) = table.exported().expect("the export finishes");
    table.run("TRUNCATE TABLE {table}");
    for range in sql::Buffer::for_engine(table.engine, &file).statements() {
        table.run(&file[range.clone()]);
    }
    assert_eq!(
        differences(&before, &table.rows(), table.restamped),
        [""; 0]
    );

    table.run("INSERT INTO {table} (note) VALUES ('after')");
    let ids = table.run("SELECT id FROM {table} WHERE note = 'after'");
    assert_eq!(ids.rows[0].get(0), Some("4"), "the switch was left on");
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_an_identity_outside_the_key_exported_as_sql_runs_back_on_sql_server() {
    let connection = open("dbdelve_MSSQL_URL");
    let table = Throwaway::new(connection, Engine::SqlServer, "dbo", "unkeyed");
    table.run(
        "CREATE TABLE {table} (id int PRIMARY KEY, seq int IDENTITY(1, 1), note nvarchar(10))",
    );
    // A gap in `seq`, which numbering the rows again would close.
    table.run("INSERT INTO {table} (id, note) VALUES (1, 'a'), (2, 'b'), (3, NULL)");
    table.run("DELETE FROM {table} WHERE id = 2");
    assert_a_query_runs_back(&table, "SELECT id, seq, note FROM {table} ORDER BY id");
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_a_cancel_stops_an_export_waiting_on_a_schema_lock() {
    let connection = open("dbdelve_MSSQL_URL");
    let table = Throwaway::new(connection, Engine::SqlServer, "dbo", "locked");
    table.run("CREATE TABLE {table} (id int PRIMARY KEY)");
    let holder = table.connection.apart().unwrap();
    let hold = move |sql: &str| {
        holder
            .query(sql, &CancelToken::default(), Fetch::default())
            .unwrap();
    };
    hold("BEGIN TRANSACTION");
    hold(&table.named("ALTER TABLE {table} ADD held int NULL"));
    // Let go regardless, so that an export that waits fails here and doesn't hang.
    let lock_held = Duration::from_secs(3);
    let released = std::thread::spawn(move || {
        std::thread::sleep(lock_held);
        hold("ROLLBACK");
    });

    let progress = Arc::new(ExportProgress::default());
    let cancel = progress.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        cancel.cancelled.store(true, Ordering::Relaxed);
    });
    let refetch = relation_refetch(Engine::SqlServer, "dbo", &table.name, "", &[], &[]).unwrap();
    let started = Instant::now();
    let ended = export_every_row(
        &table.connection,
        &refetch,
        &table.target(),
        ExportFormat::Inserts,
        false,
        Engine::SqlServer,
        &table.directory.join("rows.sql"),
        &progress,
        &Delimited::default(),
    );
    let took = started.elapsed();
    released.join().unwrap();
    assert_eq!(ended, Err(Ended::Cancelled));
    assert!(took < lock_held, "{took:?}");
}

#[test]
#[ignore = "needs the dev SQL Server"]
fn live_no_identity_exported_as_sql_runs_back_without_a_switch_on_sql_server() {
    let connection = open("dbdelve_MSSQL_URL");
    let mut table = Throwaway::new(connection, Engine::SqlServer, "dbo", "stamped");
    table.restamped = Some("stamp");
    table.run(
        "CREATE TABLE {table} (
            id int PRIMARY KEY,
            twice AS (id * 2),
            stamp rowversion,
            note nvarchar(10)
        )",
    );
    table.run("INSERT INTO {table} (id, note) VALUES (5, 'a'), (7, NULL)");
    let (_, file) = table.exported().expect("the export finishes");
    assert!(!file.contains("IDENTITY_INSERT"), "{file}");
    assert_runs_back(&table, "SELECT id, twice FROM {table} ORDER BY id");
}

#[test]
#[ignore = "needs the dev ClickHouse"]
fn live_server_filled_columns_exported_as_sql_runs_back_on_clickhouse() {
    let table = Throwaway::new(
        open("dbdelve_CLICKHOUSE_URL"),
        Engine::ClickHouse,
        "dbdelve_dev",
        "filled",
    );
    table.run(
        "CREATE TABLE {table} (
            id Int32,
            note Nullable(String),
            fallback Int32 DEFAULT id,
            twice Int32 MATERIALIZED id * 2,
            thrice Int32 ALIAS id * 3,
            gone String EPHEMERAL
        ) ENGINE = MergeTree ORDER BY id",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run("INSERT INTO {table} (id, note) VALUES (5, 'a'), (7, NULL)");
    assert_runs_back(
        &table,
        "SELECT id, fallback, twice, thrice FROM {table} ORDER BY id",
    );
}

#[test]
fn server_filled_columns_exported_as_sql_runs_back_on_duckdb() {
    let file = DuckDbFile::new("filled");
    let table = Throwaway::new(file.open(), Engine::DuckDb, "main", "filled");
    table.run("CREATE SEQUENCE {name}_ids");
    table.run(
        "CREATE TABLE {table} (
            id INTEGER DEFAULT nextval('{name}_ids') PRIMARY KEY,
            twice INTEGER GENERATED ALWAYS AS (id * 2) VIRTUAL,
            note VARCHAR
        )",
    );
    assert_an_empty_table_exports_an_empty_file(&table);
    table.run("INSERT INTO {table} (id, note) VALUES (5, 'a'), (7, NULL)");
    assert_runs_back(&table, "SELECT id, twice FROM {table} ORDER BY id");
    assert_a_query_runs_back(
        &table,
        "SELECT note, twice, id AS ident FROM {table} ORDER BY id",
    );
}
