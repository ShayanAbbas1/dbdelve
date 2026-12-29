use std::collections::BTreeMap;
use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::Violation;

pub const PROTOCOL: u32 = 1;

/// What the host sends. The request id is in the frame header, never here, so
/// the host's reader routes a frame without parsing it; `credit`, `stop` and
/// `cancel` carry the id of the request they target and get no answer of their
/// own, that request's terminal frame being the answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        protocol: u32,
    },
    /// The driver's abilities known before any socket opens, which is why it
    /// carries no password.
    Prepare {
        fields: BTreeMap<String, String>,
    },
    Open {
        fields: BTreeMap<String, String>,
        password: Password,
        /// Seconds; 0 is none.
        statement_timeout: u32,
    },
    /// `eligible`: the host judged the statement one that may be ended early at
    /// the row limit. The plugin still decides whether ending it now keeps the
    /// session and any open transaction.
    Query {
        sql: String,
        eligible: bool,
    },
    /// Stream each result set with its own row cap. A boundary between
    /// two sets reports the preceding set's total. End counts the last.
    QuerySets {
        sql: String,
        limit: Option<u64>,
    },
    Credit {
        bytes: u64,
    },
    /// The row limit is reached: send no more rows, then end the statement
    /// early if that is provably safe, or fetch it to the end without sending.
    Stop,
    /// The user's Cancel, which may abort their transaction. The host
    /// cancels only a `query`, a `write` and a `graph`; a `catalog`,
    /// `structure` or `references` request is bounded by a deadline instead. A cancel is answered within
    /// [`crate::limits::CANCEL_DEADLINE`] by that request's own answer or an
    /// `error { kind: cancelled }`; a plugin that does neither is killed.
    Cancel,
    Catalog,
    /// The relation named exactly `schema`.`relation`, never one whose name
    /// only matches it some other way (in another case, or as a pattern):
    /// the host reads two names answered as two relations. Empty where there
    /// is none.
    Structure {
        schema: String,
        relation: String,
    },
    /// Optional: sent only when both `hello` and `opened` listed it.
    References {
        schema: String,
        relation: String,
    },
    /// Optional, as `references` is. Statements DBDelve wrote, each meant to
    /// change one row, run as one transaction through the driver's own
    /// transaction control, never as `BEGIN` text: committed only if every
    /// statement changed exactly one row, rolled back otherwise. Answered as
    /// `query` is, by `end` with `rows_affected` the total, or by `error`; a
    /// `cancel` rolls the lot back. The session is in autocommit again
    /// either way.
    Write {
        statements: Vec<String>,
    },
    /// Optional, as `references` is. The base tables of the schema named
    /// exactly `schema`, with their columns and declared keys, for the ER
    /// diagram. Unlike the other catalog requests a `cancel` reaches it: a
    /// driver that reads keys a table at a time makes a call per table.
    Graph {
        schema: String,
    },
    /// The host holds one session across the whole reviewed operation.
    Transaction {
        action: Transaction,
    },
    /// One checked grid mutation inside a verified transaction.
    Change {
        sql: String,
    },
    Close,
}

pub const RESULT_SETS: &str = "result_sets";

/// Bound the number of grids a single statement can allocate. Any
/// additional sets are counted in End.more_sets, as in the old protocol.
pub const MAX_RESULT_SETS: usize = 16;

/// A boundary uses the same data credit as schemas and batches. Its
/// prefix is disjoint from the Arrow IPC continuation marker.
pub fn set_boundary(rows: u64) -> [u8; 12] {
    let mut frame = *b"SET\0........";
    frame[4..].copy_from_slice(&rows.to_le_bytes());
    frame
}

pub fn preceding_rows(frame: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(
        frame.strip_prefix(b"SET\0")?.try_into().ok()?,
    ))
}

pub const TRANSACTIONS: &str = "transactions";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transaction {
    Begin,
    Verify,
    Commit,
    Rollback,
}

/// Its own type so no `{:?}` of a request can put the password in a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Password(pub String);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

/// The first optional message v1 defined. A later one is added beside it
/// and negotiated the same way, with no protocol bump, because a host never
/// sends what a plugin did not list.
pub const REFERENCES: &str = "references";

/// The optional `write` request.
pub const WRITE: &str = "write";

/// The optional `graph` request.
pub const GRAPH: &str = "graph";

/// Arrow field metadata a plugin sets to `"true"` on a column whose values it
/// sends as text the server reads back as the same value, so a row can be
/// found by them: a key column without it does not make rows editable.
pub const EXACT: &str = "dbdelve.exact";

/// Arrow field metadata naming the table column a result column is read
/// from, as the driver reports it in the catalog's own spelling: set together,
/// and only where the driver names both a table and a column, with
/// [`BASE_SCHEMA`] beside them where it names a schema too. A column without
/// them may still be read from a table. A host that finds them on any column
/// of a result holds every column it writes back to them, and edits no rows
/// whose key columns lack them.
pub const BASE_TABLE: &str = "dbdelve.base_table";
/// See [`BASE_TABLE`].
pub const BASE_COLUMN: &str = "dbdelve.base_column";
/// See [`BASE_TABLE`].
pub const BASE_SCHEMA: &str = "dbdelve.base_schema";

/// What a plugin answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol: u32,
        implementation: String,
        optional: Vec<String>,
    },
    Prepared {
        tls: Tls,
    },
    Opened {
        dbms_name: String,
        dbms_version: String,
        driver: String,
        /// Whether this connection can establish, when `stop` arrives, that
        /// ending a read early keeps the session and any open transaction.
        stops_early: bool,
        optional: Vec<String>,
    },
    /// The driver confirmed the requested commit or rollback. Restoring
    /// session settings can still fail, in which case the host retires it.
    TransactionEnded {
        committed: bool,
        lost: bool,
    },
    /// A query's successful terminal frame.
    End {
        /// Every row the statement produced, including those not sent after a
        /// `stop` was drained.
        rows: u64,
        rows_affected: Option<u64>,
        stopped: bool,
        messages: Vec<String>,
        /// Result sets after the first, which protocol 1 does not carry.
        more_sets: u32,
    },
    Error {
        kind: ErrorKind,
        message: String,
        sqlstate: Option<String>,
        /// Byte offset into the statement.
        position: Option<u32>,
        /// The session is gone, as a dropped socket would leave it.
        lost: bool,
    },
    Catalog {
        schemas: Vec<Schema>,
    },
    Structure(Structure),
    References {
        references: Vec<Reference>,
    },
    Graph(Graph),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tls {
    /// The driver can dial one address and verify the certificate against
    /// another name, which `verify-full` through an SSH tunnel needs.
    pub separate_name: bool,
    /// The driver checks the name even in `verify-ca`, so through a tunnel it
    /// would check the loopback name and `verify-ca` is refused there too.
    pub name_in_verify_ca: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Server,
    Cancelled,
    /// A request this plugin does not understand.
    Unsupported,
    /// The host broke the protocol.
    Protocol,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub name: String,
    pub relations: Vec<Relation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relation {
    pub name: String,
    pub kind: RelationKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Table,
    View,
    MaterializedView,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Structure {
    pub columns: Vec<Column>,
    /// The key's column names, in key order; empty when there is none.
    pub primary_key: Vec<String>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKey {
    pub column: String,
    pub referenced_schema: String,
    pub referenced_table: String,
    pub referenced_column: String,
}

/// A single-column foreign key of another relation that points at the one
/// asked about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub referenced_column: String,
}

/// One schema's base tables and declared keys. Views are left out: they
/// declare no keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Graph {
    /// In the catalog's order, each with its columns in table order.
    pub tables: Vec<GraphTable>,
    /// Every primary key, unique constraint and unique index of `tables`,
    /// leaving out partial and expression indexes, which make no column
    /// unique.
    pub unique_keys: Vec<UniqueKey>,
    /// Every foreign key declared on `tables`, wherever it points.
    pub foreign_keys: Vec<GraphKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphTable {
    pub name: String,
    /// `default` is not read for a graph and is always `None`.
    pub columns: Vec<Column>,
}

/// A primary key, unique constraint or unique index. Its `name` may repeat
/// another's: a driver may name a constraint and an index alike.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniqueKey {
    pub table: String,
    pub name: String,
    /// In key order.
    pub columns: Vec<String>,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphKey {
    pub table: String,
    /// Distinct among its table's foreign keys, so two never read as one;
    /// where the driver names none, the plugin makes one up.
    pub name: String,
    /// In key order, paired by position with `referenced_columns`.
    pub columns: Vec<String>,
    pub referenced_schema: String,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
}

impl Request {
    pub fn to_payload(&self) -> Vec<u8> {
        to_payload(self)
    }

    /// An unknown `type` is an error: the host never sends one a plugin cannot
    /// read, and a plugin answers it with `error { kind: unsupported }`.
    pub fn from_payload(payload: &[u8]) -> Result<Self, Violation> {
        from_payload(payload)
    }
}

impl Response {
    pub fn to_payload(&self) -> Vec<u8> {
        to_payload(self)
    }

    /// Unknown fields are ignored; an unknown `type` is a violation.
    pub fn from_payload(payload: &[u8]) -> Result<Self, Violation> {
        from_payload(payload)
    }
}

fn to_payload(message: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec(message).expect("a message serializes: every key is a string")
}

fn from_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, Violation> {
    serde_json::from_slice(payload).map_err(|error| Violation::Json(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("connection".to_string(), "DSN=db2;".to_string()),
            ("user".to_string(), "db2inst1@corp".to_string()),
        ])
    }

    #[test]
    fn every_request_round_trips() {
        let requests = [
            Request::Hello { protocol: PROTOCOL },
            Request::Prepare { fields: fields() },
            Request::Open {
                fields: fields(),
                password: Password(String::new()),
                statement_timeout: 30,
            },
            Request::Query {
                sql: "SELECT 1 -- x".to_string(),
                eligible: true,
            },
            Request::QuerySets {
                sql: "CALL reports()".into(),
                limit: Some(200),
            },
            Request::Credit { bytes: 1 << 20 },
            Request::Stop,
            Request::Cancel,
            Request::Catalog,
            Request::Structure {
                schema: "s".to_string(),
                relation: "r".to_string(),
            },
            Request::References {
                schema: "s".to_string(),
                relation: "r".to_string(),
            },
            Request::Write {
                statements: vec!["UPDATE t SET a = 1 WHERE id = 2".to_string()],
            },
            Request::Graph {
                schema: "s".to_string(),
            },
            Request::Transaction {
                action: Transaction::Verify,
            },
            Request::Change {
                sql: "UPDATE t SET a=1 WHERE id=1".into(),
            },
            Request::Close,
        ];
        for request in requests {
            assert_eq!(
                Request::from_payload(&request.to_payload()),
                Ok(request.clone())
            );
        }
    }

    #[test]
    fn every_response_round_trips() {
        let responses = [
            Response::Hello {
                protocol: PROTOCOL,
                implementation: "echo 1".to_string(),
                optional: vec![REFERENCES.to_string()],
            },
            Response::Prepared {
                tls: Tls {
                    separate_name: false,
                    name_in_verify_ca: true,
                },
            },
            Response::Opened {
                dbms_name: "DB2/LINUXX8664".to_string(),
                dbms_version: "11.05.0900".to_string(),
                driver: "libdb2.so".to_string(),
                stops_early: false,
                optional: Vec::new(),
            },
            Response::TransactionEnded {
                committed: true,
                lost: true,
            },
            Response::End {
                rows: 1_000_000,
                rows_affected: Some(3),
                stopped: false,
                messages: vec!["note".to_string()],
                more_sets: 2,
            },
            Response::Error {
                kind: ErrorKind::Server,
                message: "syntax error".to_string(),
                sqlstate: Some("42000".to_string()),
                position: Some(7),
                lost: false,
            },
            Response::Error {
                kind: ErrorKind::Cancelled,
                message: String::new(),
                sqlstate: None,
                position: None,
                lost: true,
            },
            Response::Catalog {
                schemas: vec![Schema {
                    name: "s".to_string(),
                    relations: vec![
                        Relation {
                            name: "t".to_string(),
                            kind: RelationKind::Table,
                        },
                        Relation {
                            name: "v".to_string(),
                            kind: RelationKind::MaterializedView,
                        },
                    ],
                }],
            },
            Response::Structure(Structure {
                columns: vec![Column {
                    comment: None,
                    name: "id".to_string(),
                    data_type: "INTEGER".to_string(),
                    nullable: false,
                    default: Some("0".to_string()),
                }],
                primary_key: vec!["id".to_string()],
                indexes: vec![Index {
                    name: "pk".to_string(),
                    columns: vec!["id".to_string()],
                    unique: true,
                    primary: true,
                }],
                foreign_keys: vec![ForeignKey {
                    column: "owner".to_string(),
                    referenced_schema: "s".to_string(),
                    referenced_table: "users".to_string(),
                    referenced_column: "id".to_string(),
                }],
            }),
            Response::References {
                references: vec![Reference {
                    schema: "s".to_string(),
                    table: "orders".to_string(),
                    column: "item".to_string(),
                    referenced_column: "id".to_string(),
                }],
            },
            Response::Graph(Graph {
                tables: vec![GraphTable {
                    name: "orders".to_string(),
                    columns: vec![Column {
                        comment: None,
                        name: "account_id".to_string(),
                        data_type: "BIGINT".to_string(),
                        nullable: false,
                        default: None,
                    }],
                }],
                unique_keys: vec![UniqueKey {
                    table: "orders".to_string(),
                    name: "pk".to_string(),
                    columns: vec!["account_id".to_string(), "number".to_string()],
                    primary: true,
                }],
                foreign_keys: vec![GraphKey {
                    table: "orders".to_string(),
                    name: "fk".to_string(),
                    columns: vec!["account_id".to_string()],
                    referenced_schema: "billing".to_string(),
                    referenced_table: "accounts".to_string(),
                    referenced_columns: vec!["id".to_string()],
                }],
            }),
            Response::Closed,
        ];
        for response in responses {
            assert_eq!(
                Response::from_payload(&response.to_payload()),
                Ok(response.clone())
            );
        }
    }

    #[test]
    fn the_wire_spelling_is_snake_case_and_tagged() {
        let payload = Request::Query {
            sql: "x".to_string(),
            eligible: false,
        }
        .to_payload();
        assert_eq!(
            String::from_utf8(payload).unwrap(),
            r#"{"type":"query","sql":"x","eligible":false}"#
        );
        let structure = String::from_utf8(Response::Structure(Structure::default()).to_payload());
        assert!(
            structure
                .unwrap()
                .starts_with(r#"{"type":"structure","columns":[]"#)
        );
    }

    #[test]
    fn an_unknown_field_is_ignored() {
        assert_eq!(
            Request::from_payload(br#"{"type":"stop","from_the_future":1}"#),
            Ok(Request::Stop)
        );
        assert_eq!(
            Response::from_payload(br#"{"type":"closed","why":"asked"}"#),
            Ok(Response::Closed)
        );
    }

    #[test]
    fn an_unknown_type_is_an_error() {
        assert!(matches!(
            Request::from_payload(br#"{"type":"databases"}"#),
            Err(Violation::Json(_))
        ));
        assert!(matches!(
            Response::from_payload(br#"{"type":"stopped"}"#),
            Err(Violation::Json(_))
        ));
        assert!(matches!(
            Response::from_payload(b"not json"),
            Err(Violation::Json(_))
        ));
    }

    #[test]
    fn the_password_stays_out_of_debug_output() {
        let open = Request::Open {
            fields: fields(),
            password: Password("hunter2".to_string()),
            statement_timeout: 0,
        };
        assert!(!format!("{open:?}").contains("hunter2"));
    }
}
