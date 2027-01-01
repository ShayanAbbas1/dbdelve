//! The Oracle boundary, on Oracle's own driver.
//!
//! `oracledb` speaks TNS in pure Rust, so there is no Instant Client to find,
//! ship or version, and it is blocking, like `mysql` and `rusqlite`: a query
//! runs on `workspace::spawn_blocking`, and nothing here is a future.
//!
//! The driver has no way to stop a call from another thread, so the crate is
//! vendored with an interrupt (`dbdelve patch` in `vendor/oracledb`). On a
//! plain TCP session it sends urgent data or a marker and waits for Oracle
//! to acknowledge the break. Over TLS a second writer would corrupt the record
//! layer. TLS and unacknowledged breaks close the session.
//!
//! Oracle has no autocommit, and DBDelve does not add one: a `DML` the user
//! runs stays in their transaction until they run `COMMIT`, and the result
//! says so. A session dropped with work uncommitted rolls it back.
//!
//! The catalog is the `ALL_*` views, which are ordinary SQL, so the queries
//! below alias their columns, quoted to keep their case, to the names the
//! shared assemblers in `mod.rs` read. Their `ORACLE_MAINTAINED` column is
//! what tells a user's schema from the dictionary's, which needs 12.1.

use super::{CANCELLED_UNSENT, DbError, ServerConfig, plain_error};
use crate::tls::SslMode;

pub const DEFAULT_PORT: u16 = 1521;

/// What Oracle answers a call with when it was stopped by an interrupt.
const CANCELLED: usize = 1013;
const SESSION_CANCELLED: &str = "Cancelled by closing the Oracle session.";

#[cfg(feature = "native-oracle")]
mod native;
#[cfg(not(feature = "native-oracle"))]
pub(super) use super::remote::Oracle as Connection;
#[cfg(feature = "native-oracle")]
pub(super) use native::Connection;

pub(super) fn validate(server: &ServerConfig) -> Result<(), DbError> {
    // Before the tunnel, which may have cost a hardware-key touch.
    if server.has_tunnel()
        && matches!(
            server.sslmode,
            SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull
        )
    {
        return Err(unreachable_through_a_tunnel(server));
    }
    Ok(())
}

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A STANDARD Oracle database accepts at most 4000 bytes per SQL text
/// literal. A binary value takes two hex digits per byte. Do not emit SQL
/// that would fail, or silently turn an empty LOB into NULL.
pub(super) fn check_insert_value(value: &str, data_type: &str) -> Result<(), &'static str> {
    // Unknown types can be displayed as <TYPE>. Reject by metadata,
    // since the same characters in a text column may be genuine data.
    let base = data_type.split('(').next().unwrap_or_default().trim();
    let binary = matches!(base, "RAW" | "LONG RAW" | "BLOB");
    if binary {
        let payload = value.strip_prefix("0x").unwrap_or_default();
        if payload.is_empty()
            || payload.len() > 4000
            || !payload.len().is_multiple_of(2)
            || !payload.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Cannot export this Oracle binary as an INSERT. Choose CSV or JSON.");
        }
    } else if base == "DATE" && date_literal(value).is_none() {
        return Err("Cannot replay this Oracle DATE as an INSERT. Choose CSV or JSON.");
    } else if value.len() > 4000 {
        return Err("Value exceeds the Oracle SQL literal limit. Choose CSV or JSON.");
    } else if data_type.contains("TIME ZONE") || data_type.starts_with("INTERVAL") {
        return Err(
            "Cannot replay this Oracle time zone or interval as an INSERT. Choose CSV or JSON.",
        );
    } else if !matches!(
        base,
        "CHAR"
            | "NCHAR"
            | "VARCHAR2"
            | "NVARCHAR2"
            | "CLOB"
            | "NCLOB"
            | "LONG"
            | "LONG NVARCHAR"
            | "NUMBER"
            | "FLOAT"
            | "BINARY_INTEGER"
            | "BINARY_FLOAT"
            | "BINARY_DOUBLE"
            | "BOOLEAN"
            | "DATE"
            | "TIMESTAMP"
            | "ROWID"
            | "UROWID"
    ) {
        return Err("Cannot replay an unsupported Oracle column type as an INSERT.");
    }
    Ok(())
}

/// Native DATEs use a T separator. ODBC can return a space, omit the
/// time, or append zero fractional seconds. Never guess a local date format.
fn date_literal(value: &str) -> Option<String> {
    use time::macros::format_description;

    let (sign, date) = match value.strip_prefix('-') {
        Some(date) => ("-", date),
        None => ("", value),
    };
    let (year, rest) = date.split_once('-')?;
    if !(1..=4).contains(&year.len()) || !year.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let day = format!("{year:0>4}-{}", rest.get(..5)?);
    time::Date::parse(&day, format_description!("[year]-[month]-[day]")).ok()?;
    let (rest, mask) = match rest.as_bytes().get(5) {
        None => (rest, ""),
        Some(b'T' | b' ') => {
            let rest = match rest.split_once('.') {
                Some((time, fraction))
                    if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') =>
                {
                    time
                }
                Some(_) => return None,
                None => rest,
            };
            time::Time::parse(
                rest.get(6..)?,
                format_description!("[hour]:[minute]:[second]"),
            )
            .ok()?;
            (
                rest,
                if rest.as_bytes()[5] == b'T' {
                    r#""T"HH24:MI:SS"#
                } else {
                    " HH24:MI:SS"
                },
            )
        }
        _ => return None,
    };
    let signed = if sign.is_empty() { "" } else { "S" };
    let text = literal(&format!("{sign}{year:0>4}-{rest}"));
    Some(format!("TO_DATE({text}, '{signed}YYYY-MM-DD{mask}')"))
}

/// SQL exports start from the driver's display text. Oracle LONG is text,
/// and its dates must be independent of the importing session's NLS settings.
pub(super) fn fetched_literal(value: &str, data_type: &str) -> Option<String> {
    let ty = data_type.to_ascii_uppercase();
    let base = ty.split('(').next()?.trim();
    match base {
        "RAW" | "LONG RAW" | "BLOB" => {
            let payload = value.strip_prefix("0x")?;
            (payload.len().is_multiple_of(2) && payload.bytes().all(|c| c.is_ascii_hexdigit()))
                .then(|| format!("HEXTORAW('{}')", payload))
        }
        "LONG" if value.parse::<f64>().is_ok() => Some(literal(value)),
        // The driver pads the signed year including its minus sign.
        // Oracle's SYYYY takes the sign in addition to the four digits.
        "DATE" => date_literal(value),
        "TIMESTAMP" if !ty.contains("TIME ZONE") && value.starts_with('-') => {
            let (year, rest) = value[1..].split_once('-')?;
            let text = literal(&format!("-{year:0>4}-{rest}"));
            let fraction = if rest.contains('.') { ".FF9" } else { "" };
            Some(format!(
                "TO_TIMESTAMP({text}, 'SYYYY-MM-DD\"T\"HH24:MI:SS{fraction}')"
            ))
        }
        // A D suffix makes this a binary double before Oracle can round
        // or overflow a NUMBER. A numeric literal is independent of NLS.
        "BINARY_DOUBLE" => {
            let number = value.parse::<f64>().ok()?;
            Some(if number.is_nan() {
                "BINARY_DOUBLE_NAN".into()
            } else if number.is_infinite() {
                if number.is_sign_negative() {
                    "-BINARY_DOUBLE_INFINITY"
                } else {
                    "BINARY_DOUBLE_INFINITY"
                }
                .into()
            } else {
                format!("{number:e}D")
            })
        }
        "TIMESTAMP" if !ty.contains("TIME ZONE") => Some(format!(
            "TIMESTAMP {}",
            literal(&value.replacen('T', " ", 1))
        )),
        _ => None,
    }
}

/// Whether a failure is the interrupt a Cancel sent, which the caller shows as
/// a cancellation rather than as an error.
pub fn is_cancel(message: &str) -> bool {
    matches!(message, SESSION_CANCELLED | CANCELLED_UNSENT)
        || message.contains(&format!("ORA-{CANCELLED:05}"))
}

fn unreachable_through_a_tunnel(server: &ServerConfig) -> DbError {
    plain_error(format!(
        "sslmode={} cannot be honoured through an {} tunnel on Oracle: the driver checks \
         the certificate against the address it dials, which is the tunnel's loopback \
         address rather than {}.",
        server.sslmode.as_str(),
        if server.ssm.is_some() { "SSM" } else { "SSH" },
        server.host
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::{CancelToken, Column, Fetch, QueryResult, Row, Stopped};
    use std::time::{Duration, Instant};

    impl Connection {
        fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
            self.query_with(sql, &CancelToken::default(), fetch)
        }
    }

    #[test]
    fn a_tunnel_cannot_weaken_required_tls() {
        for sslmode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let server = ServerConfig {
                sslmode,
                ssh: Some(crate::db::SshTunnel::default()),
                ..ServerConfig::default()
            };
            let error = Connection::open(&server)
                .err()
                .expect("reject before opening the tunnel");
            assert!(error.message.contains("cannot be honoured"), "{error}");
        }
    }

    #[test]
    fn a_names_literal_doubles_its_quotes() {
        assert_eq!(literal("O'NEIL"), "'O''NEIL'");
    }

    #[test]
    fn oracle_menus_offer_ddl_and_diagrams_but_no_schema_dump() {
        use crate::db::{Engine, RelationKind, Target};
        let target = Target::built_in(Engine::Oracle);
        for kind in [
            RelationKind::Table,
            RelationKind::View,
            RelationKind::MaterializedView,
        ] {
            let [reads, _] = crate::explorer::relation_copies(target, "HR", "STAFF", kind);
            assert!(reads.iter().any(|(label, _)| *label == "Copy DDL"));
            assert_eq!(target.takes_imports(kind), kind == RelationKind::Table);
            assert!(!target.takes_inserts(kind));
            assert!(!target.edits_rows());
        }
        assert!(target.exports_schema().is_none());
        assert!(target.draws_diagrams());
    }

    #[test]
    fn oracle_export_preserves_binary_and_numeric_looking_text() {
        let engine = crate::db::Engine::Oracle;
        for ty in ["RAW(8)", "BLOB", "LONG RAW"] {
            assert_eq!(
                engine.fetched_literal("0xDEAD", ty).as_deref(),
                Some("HEXTORAW('DEAD')")
            );
        }
        assert_eq!(
            engine.fetched_literal("0007", "LONG").as_deref(),
            Some("'0007'")
        );
        assert_eq!(engine.fetched_literal("0xDEAD", "VARCHAR2(8)"), None);
    }

    #[test]
    fn oracle_date_exports_match_native_and_odbc_text() {
        for (value, expected) in [
            ("2024-05-06", "TO_DATE('2024-05-06', 'YYYY-MM-DD')"),
            (
                "2024-05-06 07:08:09",
                "TO_DATE('2024-05-06 07:08:09', 'YYYY-MM-DD HH24:MI:SS')",
            ),
            (
                "2024-05-06 07:08:09.000",
                "TO_DATE('2024-05-06 07:08:09', 'YYYY-MM-DD HH24:MI:SS')",
            ),
            (
                "2024-05-06T07:08:09",
                r#"TO_DATE('2024-05-06T07:08:09', 'YYYY-MM-DD"T"HH24:MI:SS')"#,
            ),
        ] {
            assert!(check_insert_value(value, "DATE").is_ok());
            assert_eq!(fetched_literal(value, "DATE").as_deref(), Some(expected));
        }
        for value in [
            "2024-13-06",
            "06/05/2024",
            "2024-05-06 07:08:09.1",
            "2024-05-06X07:08:09",
        ] {
            assert!(check_insert_value(value, "DATE").is_err());
        }
    }

    #[test]
    fn oracle_exports_keep_signed_years_and_binary_double_exponents() {
        assert!(check_insert_value("<JSON>", "VARCHAR2(12)").is_ok());
        assert_eq!(
            fetched_literal("-044-03-15T00:00:00", "DATE").as_deref(),
            Some("TO_DATE('-0044-03-15T00:00:00', 'SYYYY-MM-DD\"T\"HH24:MI:SS')")
        );
        assert_eq!(
            fetched_literal("-044-03-15T01:02:03.123000000", "TIMESTAMP(3)").as_deref(),
            Some(
                "TO_TIMESTAMP('-0044-03-15T01:02:03.123000000', 'SYYYY-MM-DD\"T\"HH24:MI:SS.FF9')"
            )
        );
        for n in [1e200_f64, 1e-200, -0.0, 1.25] {
            let literal = fetched_literal(&n.to_string(), "BINARY_DOUBLE").unwrap();
            assert_eq!(
                literal
                    .strip_suffix('D')
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
                    .to_bits(),
                n.to_bits()
            );
        }
    }

    #[test]
    fn oracle_insert_exports_refuse_lossy_or_oversized_values() {
        use crate::export::{ExportFormat, InsertTarget};
        for (ty, value) in [
            ("JSON", "<JSON>".into()),
            ("VECTOR(3,FLOAT32)", "<VECTOR(3,FLOAT32)>".into()),
            ("OBJECT", "<OBJECT>".into()),
            ("LONG RAW", "0x".into()),
            ("BLOB", format!("0x{}", "AB".repeat(2001))),
            ("LONG", "é".repeat(2001)),
            ("TIMESTAMP(3) WITH TIME ZONE", "2024-05-06T07:08:09".into()),
        ] {
            let result = QueryResult {
                columns: vec![Column {
                    name: "V".into(),
                    data_type: Some(ty.into()),
                }],
                rows: vec![Row::new([Some(value.as_str())]).unwrap()],
                ..QueryResult::default()
            };
            let render = |format: ExportFormat| {
                format.render(crate::db::Engine::Oracle, &InsertTarget::default(), &result)
            };
            assert!(render(ExportFormat::Inserts).is_err(), "{ty}");
            assert!(render(ExportFormat::Json).is_ok(), "{ty}");
        }
    }

    /// The server the `live_` tests talk to, from `dbdelve_ORACLE_URL`.
    fn live() -> Connection {
        Connection::open(&crate::db::conformance::oracle::live_config())
            .expect("connection should open")
    }

    fn cell(result: &QueryResult, row: usize, column: &str) -> Option<String> {
        let index = result.columns.iter().position(|c| c.name == column)?;
        result.rows[row].get(index).map(str::to_string)
    }

    #[test]
    #[ignore]
    fn live_a_query_returns_its_rows_and_types() {
        let result = live()
            .query(
                "SELECT id, name, email, balance FROM accounts ORDER BY id",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(result.rows.len(), 3);
        assert_eq!(cell(&result, 0, "NAME").as_deref(), Some("Ada Lovelace"));
        // A NULL stays distinguishable from an empty string.
        assert_eq!(cell(&result, 2, "EMAIL"), None);
        assert_eq!(
            result
                .columns
                .iter()
                .map(|c| c.data_type.as_deref())
                .collect::<Vec<_>>(),
            [
                Some("NUMBER(10)"),
                Some("VARCHAR2(60)"),
                Some("VARCHAR2(120)"),
                Some("NUMBER(12,2)")
            ]
        );
    }

    #[test]
    #[ignore]
    fn live_both_binary_float_widths_and_null_render() {
        let result = live()
            .query(
                "SELECT CAST(1.25 AS BINARY_FLOAT) AS f, CAST(-2.5 AS BINARY_DOUBLE) AS d, \
             CAST(NULL AS BINARY_FLOAT) AS n FROM DUAL",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(cell(&result, 0, "F").as_deref(), Some("1.25"));
        assert_eq!(cell(&result, 0, "D").as_deref(), Some("-2.5"));
        assert_eq!(cell(&result, 0, "N"), None);
    }

    #[test]
    #[ignore]
    fn live_every_listed_type_renders() {
        let result = live()
            .query("SELECT * FROM type_gallery ORDER BY id", Fetch::default())
            .unwrap();
        let first = |name: &str| cell(&result, 0, name);
        assert_eq!(first("C_CHAR").as_deref(), Some("ab  "));
        assert_eq!(first("C_NUMBER").as_deref(), Some("3.14159"));
        assert_eq!(first("C_DATE").as_deref(), Some("2024-05-06T00:00:00"));
        assert_eq!(
            first("C_TS").as_deref(),
            Some("2024-05-06T07:08:09.123000000")
        );
        assert_eq!(first("C_RAW").as_deref(), Some("0xDEADBEEF"));
        assert_eq!(first("C_CLOB").as_deref(), Some("a long text"));
        assert_eq!(first("C_BLOB").as_deref(), Some("0x626C6F62"));
        // The second row holds only its key.
        assert_eq!(cell(&result, 1, "C_VARCHAR"), None);
    }

    #[test]
    #[ignore]
    fn live_the_row_limit_keeps_what_it_says_and_names_the_rest() {
        let connection = live();
        let capped = connection
            .query(
                "SELECT id FROM accounts",
                Fetch {
                    limit: Some(2),
                    ..Fetch::default()
                },
            )
            .unwrap();
        assert_eq!((capped.rows.len(), capped.capped_from), (2, Some(3)));
        let stopped = connection
            .query(
                "SELECT id FROM accounts",
                Fetch {
                    limit: Some(2),
                    reads_only: true,
                    ..Fetch::default()
                },
            )
            .unwrap();
        assert_eq!(
            (stopped.rows.len(), stopped.stopped),
            (2, Some(Stopped::AtLimit))
        );
    }

    #[test]
    #[ignore]
    fn live_the_catalog_lists_the_seeded_relations_and_no_dictionary() {
        let catalog = live().catalog(&CancelToken::default()).unwrap();
        let names: Vec<(&str, &str)> = catalog
            .schemas
            .iter()
            .flat_map(|schema| {
                schema
                    .relations
                    .iter()
                    .map(|r| (schema.name.as_str(), r.name.as_str()))
            })
            .collect();
        assert!(names.contains(&("DBDELVE", "ACCOUNTS")), "{names:?}");
        assert!(names.contains(&("DBDELVE", "RICH_ACCOUNTS")), "{names:?}");
        assert!(
            names.iter().all(|(schema, _)| *schema != "SYS"),
            "{names:?}"
        );
    }

    #[test]
    #[ignore]
    fn live_structure_names_the_key_the_index_and_the_constraints() {
        let structure = live()
            .structure("DBDELVE", "ACCOUNTS", &CancelToken::default())
            .unwrap();
        assert_eq!(structure.columns.len(), 5);
        assert_eq!(
            structure.columns[0].default.as_deref(),
            Some("GENERATED AS IDENTITY")
        );
        assert!(
            structure
                .indexes
                .iter()
                .any(|i| i.kind == crate::db::IndexKind::Primary)
        );
        assert!(
            structure
                .indexes
                .iter()
                .any(|i| i.name == "ACCOUNTS_EMAIL_UX")
        );
        let orders = live()
            .structure("DBDELVE", "ORDERS", &CancelToken::default())
            .unwrap();
        assert!(
            orders
                .constraints
                .iter()
                .any(|c| c.definition.contains("REFERENCES"))
        );
    }

    #[test]
    #[ignore]
    fn live_a_schema_graph_reads_the_seeds_keys_back() {
        use crate::db::graph::{KeyTarget, seed};

        let profile = crate::db::Connection::Oracle(live());
        let side = profile.apart().unwrap();
        let schemas = ["DBDELVE".into(), "O'NEIL".into(), "DBDELVE".into()];
        let cancel = CancelToken::default();
        side.cancel(&cancel).unwrap();
        assert_eq!(
            side.schema_graph_with(&schemas, &cancel)
                .unwrap_err()
                .message,
            CANCELLED_UNSENT
        );

        let graph = side.schema_graph(&schemas).unwrap();
        assert_eq!(graph.schemas.len(), 2);
        assert!(
            graph
                .tables
                .iter()
                .all(|t| t.name.as_ref() != "RICH_ACCOUNTS")
        );
        let id = seed::column(&graph, "ACCOUNTS", "ID");
        assert!(id.primary && id.unique && !id.nullable);
        let email = seed::column(&graph, "ACCOUNTS", "EMAIL");
        assert!(email.unique && email.nullable);
        let balance = seed::column(&graph, "ACCOUNTS", "BALANCE");
        assert_eq!(
            graph.types[balance.type_label as usize].as_ref(),
            "NUMBER(12,2)"
        );
        let child = seed::column(&graph, "ORDERS", "ACCOUNT_ID");
        assert!(child.foreign && !child.unique && !child.nullable);
        let orders = seed::table_index(&graph, "ORDERS");
        let key = graph.keys.iter().find(|key| key.table == orders).unwrap();
        assert_eq!(seed::names(&graph, orders, &key.columns), ["ACCOUNT_ID"]);
        assert_eq!(
            key.referenced,
            KeyTarget::Table {
                table: seed::table_index(&graph, "ACCOUNTS"),
                columns: vec![0],
            }
        );
    }

    #[test]
    #[ignore]
    fn live_ddl_reads_back_in_full() {
        let ddl = live()
            .ddl(
                "DBDELVE",
                "ACCOUNTS",
                crate::db::RelationKind::Table,
                &CancelToken::default(),
            )
            .unwrap();
        assert!(ddl.starts_with("CREATE TABLE"), "{ddl}");
        assert!(ddl.contains("\"BALANCE\""), "{ddl}");
    }

    #[test]
    #[ignore]
    fn live_oracle_view_ddl_and_result_exports() {
        use crate::db::{Engine, RelationKind};
        use crate::export::{ExportFormat, InsertTarget};
        let connection = live();
        let ddl = connection
            .ddl(
                "DBDELVE",
                "RICH_ACCOUNTS",
                RelationKind::View,
                &CancelToken::default(),
            )
            .unwrap();
        assert!(
            ddl.contains("VIEW") && ddl.contains("RICH_ACCOUNTS"),
            "{ddl}"
        );
        let result = connection
            .query(
                "SELECT id, name, email FROM accounts ORDER BY id",
                Fetch::default(),
            )
            .unwrap();
        let export = |format: ExportFormat| {
            format
                .render(Engine::Oracle, &InsertTarget::default(), &result)
                .unwrap()
        };
        let csv = export(ExportFormat::Csv);
        assert_eq!(csv.lines().count(), 4);
        assert_eq!(csv.lines().last(), Some("3,Alan Turing,"));
        let rows: serde_json::Value = serde_json::from_str(&export(ExportFormat::Json)).unwrap();
        assert_eq!(rows[0]["NAME"], "Ada Lovelace");
        assert_eq!(rows[2].get("EMAIL"), Some(&serde_json::Value::Null));
        let result = connection.query("SELECT c_date, c_ts, c_raw, c_blob, TO_CLOB('0007') AS digits FROM type_gallery WHERE id=1", Fetch::default()).unwrap();
        for (index, column) in result.columns.iter().enumerate() {
            let value = result.rows[0].get(index).unwrap();
            let ty = column.data_type.as_deref().unwrap();
            let sql = fetched_literal(value, ty).unwrap_or_else(|| literal(value));
            let read = connection
                .query(&format!("SELECT {sql} FROM dual"), Fetch::default())
                .unwrap();
            assert_eq!(read.rows[0].get(0), Some(value), "{ty}");
        }
    }

    /// Reads, never writes, so it can be pointed at a database that is not the
    /// seeded one: whatever the catalog lists has to describe and render.
    #[test]
    #[ignore]
    fn live_every_listed_relation_can_be_described_and_read() {
        let connection = live();
        let mut catalog = connection.catalog(&CancelToken::default()).unwrap();
        let mut checked = 0;
        for schema in &mut catalog.schemas {
            // The concurrent import test can drop its table between this
            // catalog read and either the structure or DDL query.
            schema.relations.retain(|r| !r.name.starts_with("DBD_IMP_"));
            for relation in schema.relations.iter().take(5) {
                let structure = connection
                    .structure(&schema.name, &relation.name, &CancelToken::default())
                    .unwrap_or_else(|e| panic!("{}.{}: {e}", schema.name, relation.name));
                let sql = format!(
                    "SELECT * FROM \"{}\".\"{}\"",
                    schema.name.replace('"', "\"\""),
                    relation.name.replace('"', "\"\"")
                );
                let result = connection
                    .query(
                        &sql,
                        Fetch {
                            limit: Some(5),
                            reads_only: true,
                            ..Fetch::default()
                        },
                    )
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
                // What the structure says of a table is what a read of it returns.
                assert_eq!(structure.columns.len(), result.columns.len(), "{sql}");
                checked += 1;
            }
        }
        assert!(checked > 0, "the catalog listed nothing to check");
        println!("checked {checked} relations");
        let routines = connection.routines(&CancelToken::default()).unwrap();
        println!("routines in {} schemas", routines.schemas.len());
        let databases = connection.databases(&CancelToken::default()).unwrap();
        assert_eq!(databases.names.len(), 1, "{databases:?}");
        let table = catalog
            .schemas
            .iter()
            .flat_map(|schema| schema.relations.iter().map(move |r| (schema, r)))
            .find(|(_, relation)| relation.kind == crate::db::RelationKind::Table)
            .expect("a table to read the DDL of");
        let ddl = connection
            .ddl(
                &table.0.name,
                &table.1.name,
                table.1.kind,
                &CancelToken::default(),
            )
            .unwrap();
        assert!(ddl.starts_with("CREATE TABLE"), "{ddl}");
    }

    #[test]
    #[ignore]
    fn live_dml_says_it_is_not_committed() {
        let connection = live();
        let result = connection
            .query(
                "UPDATE accounts SET balance = balance WHERE id = 1",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(result.rows_affected, Some(1));
        assert!(result.notice.is_some());
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    #[cfg(feature = "native-oracle")]
    #[test]
    #[ignore]
    fn live_oracle_lane_loss_only_invalidates_the_profile_on_fallback() {
        let profile = live();
        let own = profile.alongside().unwrap();
        let wrapped = crate::db::Connection::Oracle(profile.clone());
        own.retire_for_test();
        assert!(!wrapped.lost_after_query(true, true));
        profile.retire_for_test();
        assert!(wrapped.lost_after_query(false, true));
        assert!(wrapped.lost_after_query(true, true));
    }

    #[test]
    #[ignore]
    fn live_oracle_exports_replay_binary_doubles_outside_number_range() {
        let connection = live();
        for n in [1e200_f64, 1e-200] {
            let literal = fetched_literal(&n.to_string(), "BINARY_DOUBLE").unwrap();
            let result = connection
                .query(
                    &format!("SELECT {literal} AS N FROM DUAL"),
                    Fetch::default(),
                )
                .unwrap();
            assert_eq!(
                result.columns[0].data_type.as_deref(),
                Some("BINARY_DOUBLE")
            );
            assert_eq!(result.rows[0].get(0).unwrap().parse::<f64>().unwrap(), n);
        }
    }

    #[test]
    #[ignore]
    fn live_a_plsql_block_runs_without_its_terminator() {
        // The statement splitter drops the final `;`; the block needs it back.
        live()
            .query("BEGIN NULL; END", Fetch::default())
            .expect("a block cut from its terminator runs");
    }

    #[test]
    #[ignore]
    fn live_a_cancel_stops_the_call_and_keeps_the_session_in_the_clear() {
        let connection = live();
        let stopper = connection.clone();
        let cancel = CancelToken::default();
        let token = cancel.clone();
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            stopper.cancel(&token).unwrap();
        });
        let error = connection
            .query_with(
                "BEGIN DBMS_SESSION.SLEEP(30); END",
                &cancel,
                Fetch::default(),
            )
            .unwrap_err();
        thread.join().unwrap();
        assert!(is_cancel(&error.message), "{}", error.message);
        assert!(started.elapsed() < Duration::from_secs(10));
        // A session that acknowledged the break can still run a query.
        if !connection.is_lost() {
            let again = connection
                .query("SELECT 1 AS one FROM DUAL", Fetch::default())
                .unwrap();
            assert_eq!(cell(&again, 0, "ONE").as_deref(), Some("1"));
        }
    }

    #[test]
    #[ignore]
    fn live_an_alongside_cancel_reaches_only_its_own_oracle_session() {
        crate::db::at_once::a_cancel_stops_only_its_own(
            &crate::db::Connection::Oracle(live()),
            crate::db::Engine::Oracle,
            "BEGIN DBMS_SESSION.SLEEP(30); END",
            "BEGIN DBMS_SESSION.SLEEP(4); END",
        );
    }
}
