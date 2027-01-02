//! ClickHouse, over its HTTP interface: one POST per statement, the statement
//! as the body byte for byte, every result asked for as
//! `TabSeparatedWithNamesAndTypes`.
//!
//! The user's statements share one server session, so `USE`, `SET` and
//! temporary tables carry from one run to the next. DBDelve's own go without
//! one: a session runs one query at a time, and a preview or a catalog load
//! must neither queue behind a long run nor take its lock.

#[cfg(feature = "native-clickhouse")]
mod edit;
#[cfg(feature = "native-clickhouse")]
mod http;
#[cfg(all(test, feature = "native-clickhouse"))]
pub(crate) mod mock;
#[cfg(feature = "native-clickhouse")]
mod tsv;

use super::{Engine, ServerConfig, UpdateSpelling};
use crate::sql::queued_statements;
use crate::tls::SslMode;

#[cfg(feature = "native-clickhouse")]
mod native;
#[cfg(not(feature = "native-clickhouse"))]
pub(super) use super::remote::ClickHouse as Connection;
#[cfg(feature = "native-clickhouse")]
pub(super) use native::Connection;

/// The HTTP interface's plaintext port; its TLS one is 8443.
pub(super) const DEFAULT_PORT: u16 = 8123;

/// What a Cancel's error says, which is how `is_cancel` knows it.
pub(super) const CANCELLED: &str = "Cancelled.";

const TLS_PORT: u16 = 8443;

/// The HTTP interface's own split: 8123 in the clear, 8443 under TLS. Prefer
/// is the first, as the server answers the plain port to it first.
pub(super) fn port(server: &ServerConfig) -> u16 {
    server.port.unwrap_or(match server.sslmode {
        SslMode::Disable | SslMode::Prefer => DEFAULT_PORT,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => TLS_PORT,
    })
}

#[cfg(feature = "native-clickhouse")]
/// Carries exactly what every later request will, so a setting this user may
/// not change fails the connect rather than the first run.
const VALIDATION_SQL: &str = "SELECT 1";

/// Whether `sql`'s first word is one of `words`, read off that word alone.
fn opens_with(sql: &str, words: &[&str]) -> bool {
    let first = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or_default();
    words.iter().any(|word| first.eq_ignore_ascii_case(word))
}

/// What a statement the write gate admitted, and so one of its three
/// spellings, does.
fn write_of(statement: &str) -> Write {
    if opens_with(statement, &["DELETE"]) {
        Write::Delete
    } else if opens_with(statement, &["ALTER"]) {
        Write::Update(UpdateSpelling::AlterUpdate)
    } else {
        Write::Update(UpdateSpelling::Update)
    }
}

/// The type under `Nullable`, `LowCardinality` (in either order) and
/// `SimpleAggregateFunction`, and whether a `Nullable` was among them.
fn peel(data_type: &str) -> (&str, bool) {
    let mut current = data_type.trim();
    let mut nullable = false;
    loop {
        let inner = |prefix: &str| {
            current
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(')'))
        };
        if let Some(rest) = inner("Nullable(") {
            nullable = true;
            current = rest.trim();
        } else if let Some(rest) = inner("LowCardinality(") {
            current = rest.trim();
        } else if let Some(rest) = inner("SimpleAggregateFunction(") {
            match first_top_level_comma(rest) {
                Some(at) => current = rest[at + 1..].trim(),
                None => return (current, nullable),
            }
        } else {
            return (current, nullable);
        }
    }
}

pub(super) fn first_top_level_comma(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'\'' => quoted = !quoted,
            _ if quoted => {}
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return Some(at),
            _ => {}
        }
    }
    None
}

enum Spelling {
    /// `` `c` = '<text>' ``: the server converts the literal to the column's
    /// type exactly, no two values of the type are shown as the same text, and
    /// the primary key's index still applies.
    Equal,
    /// ``toString(`c`) = '<text>'``: the server's own text against the text it
    /// sent, for a type no literal converts to exactly or whose text can name
    /// two values. Every row shown as this text matches, so the guard counts
    /// them all.
    Text,
    Unmatchable,
}

/// Fails closed: a type this does not know is not matched.
fn spelling(data_type: &str) -> Spelling {
    let (base, _) = peel(data_type);
    match base.split('(').next().unwrap_or(base) {
        "String" | "FixedString" | "Enum8" | "Enum16" | "Bool" | "UUID" | "IPv4" | "IPv6"
        | "Date" | "Date32" | "UInt8" | "UInt16" | "UInt32" | "UInt64" | "UInt128" | "UInt256"
        | "Int8" | "Int16" | "Int32" | "Int64" | "Int128" | "Int256" => Spelling::Equal,
        // A `DateTime` is shown in its time zone, the server's when it names
        // none, where the hour a clock goes back is shown twice: the literal
        // names only one of the two instants.
        "DateTime" | "Float32" | "Float64" | "BFloat16" | "Decimal" | "Decimal32" | "Decimal64"
        | "Decimal128" | "Decimal256" | "DateTime64" | "Time" | "Time64" | "Array" | "Tuple"
        | "Map" | "Nested" | "Point" | "Ring" | "LineString" | "MultiLineString" | "Polygon"
        | "MultiPolygon" => Spelling::Text,
        _ => Spelling::Unmatchable,
    }
}

/// How the grid shows a string that is not UTF-8: `0x` and upper-case hex.
#[cfg_attr(not(test), allow(dead_code))]
fn is_hex(value: &str) -> bool {
    value.strip_prefix("0x").is_some_and(|digits| {
        !digits.is_empty()
            && digits.len() % 2 == 0
            && digits
                .bytes()
                .all(|digit| digit.is_ascii_digit() || (b'A'..=b'F').contains(&digit))
    })
}

/// The whole predicate term for `column`'s value as read (`None` for NULL), or
/// `None` where the value cannot be matched: a type with no exact spelling, a
/// `\0`, or bytes that were shown as hex.
#[cfg_attr(not(test), allow(dead_code))] // spelled by the hook the abilities switch on
pub(in crate::db) fn match_value(
    column: &str,
    value: Option<&str>,
    data_type: &str,
) -> Option<String> {
    let spec = Engine::ClickHouse.spec();
    let column = spec.quote_identifier(column);
    let Some(value) = value else {
        return Some(format!("{column} IS NULL"));
    };
    if value.contains('\0') {
        return None;
    }
    let literal = spec.quote_literal(value);
    match spelling(data_type) {
        Spelling::Equal if is_hex(value) && is_string(data_type) => None,
        Spelling::Equal => Some(format!("{column} = {literal}")),
        Spelling::Text => Some(format!("toString({column}) = {literal}")),
        Spelling::Unmatchable => None,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn is_string(data_type: &str) -> bool {
    let (base, _) = peel(data_type);
    base.starts_with("String") || base.starts_with("FixedString")
}

const NO_TRANSACTION: &str = "ClickHouse has no transaction. The statements run one at a time and \
                              stop at the first one refused or failed; the ones before it stay applied.";

const ONE_ROW: &str = "Each row is matched by all of its values. Just before each statement runs, \
                       DBDelve counts the rows that match and runs it only if exactly one does.";

const MUTATION: &str = "This table cannot take a lightweight UPDATE, so the change is an ALTER TABLE \
                        ... UPDATE mutation. It rewrites the parts holding the row, which can be \
                        slow on a large table, and it returns once every replica has applied it.";

const PROJECTION_DELETE: &str = "A table with projections deletes rows only when \
                                 lightweight_mutation_projection_mode is not throw; DBDelve refuses \
                                 the delete before it runs otherwise.";

const WRITTEN_AS_TEXT: &str = "Values go to the server as quoted text and it converts each to its \
                               column's type. A Variant or Dynamic value is stored as a String. A \
                               FixedString holding a NUL byte, a Nested column's dotted parts and \
                               an AggregateFunction state cannot be written, and a Map cannot be \
                               edited, only inserted.";

/// What the review of a batch of generated writes tells the user beyond the
/// statements themselves.
pub(in crate::db) fn review_notes(sql: &str) -> Vec<String> {
    let statements = queued_statements(Engine::ClickHouse, sql, None);
    let writes: Vec<&str> = statements
        .iter()
        .map(|range| &sql[range.clone()])
        .filter(|statement| !opens_with(statement, &["INSERT"]))
        .collect();
    let any = |write: fn(Write) -> bool| writes.iter().any(|statement| write(write_of(statement)));
    let mut notes = Vec::new();
    if statements.len() > writes.len() {
        notes.push(WRITTEN_AS_TEXT.to_string());
    }
    if !writes.is_empty() {
        notes.push(ONE_ROW.to_string());
    }
    if any(|write| matches!(write, Write::Update(UpdateSpelling::AlterUpdate))) {
        notes.push(MUTATION.to_string());
    }
    if any(|write| matches!(write, Write::Delete)) {
        notes.push(PROJECTION_DELETE.to_string());
    }
    if statements.len() > 1 {
        notes.push(NO_TRANSACTION.to_string());
    }
    notes
}

/// What a generated write does to the rows its predicate names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Write {
    Update(UpdateSpelling),
    Delete,
}
