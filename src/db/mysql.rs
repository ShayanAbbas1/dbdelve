//! The MySQL boundary.
//!
//! Closer to `postgres.rs` than to `sqlite.rs`, and in the one place that
//! matters most it is closer still: `query_iter` speaks the **text protocol**,
//! so the server formats every value before it leaves, exactly as Postgres's
//! simple query protocol does. Decimals keep their precision, dates arrive in
//! the server's own rendering, and a type nobody thought of formats itself.
//! Binary columns are the exception, and get the same hex treatment blobs get
//! everywhere else.
//!
//! It is also the engine that gives column provenance away free. Every row
//! description carries `org_table` and `org_name` — the table and the
//! pre-aliasing column each value was read from — so in-grid editing costs no
//! extra round trip, unlike the describe Postgres has to pay for.
//!
//! The catalog is `information_schema`, which is ordinary SQL, so the queries
//! below alias their columns to the names the shared assemblers in `mod.rs`
//! read and nothing else here has to know how a `Catalog` is built.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use ::mysql::consts::{ColumnFlags, ColumnType};
use ::mysql::prelude::Queryable;
use ::mysql::{Conn, OptsBuilder, SslOpts, Value};

use super::tunnel::{Tunnel, tunnelled};
use super::{
    ApplyOutcome, ApplyStage, CancelToken, Catalog, Column, ColumnDefinition, DbError, EditTarget,
    Engine, Fetch, GraphCancel, IncomingKey, Index, IndexKind, NamedDefinition, QueryResult,
    RESULT_GRID_LIMIT, Relation, RelationKind, RoutineKind, RowBuilder, RowMatch, Schema,
    SchemaGraph, Sending, ServerConfig, Shown, Sizes, SslMode, Statistics, StepKind, Stopped,
    Structure, VerifiedStep, assemble_catalog, assemble_databases, assemble_foreign_keys,
    assemble_references, assemble_schema_graph, assemble_sequences, assemble_sizes,
    assemble_structure, non_utf8_error, optional_cell, plain_error, required_cell,
};

/// Without this the driver waits out the OS SYN retry budget, so a host that
/// resolves but drops packets pins the UI in "Connecting…" for minutes with no
/// cancel. The Postgres side sets the same bound for the same reason.
const CONNECT_TIMEOUT_SECONDS: u64 = 10;

/// The port the server listens on when the profile does not say.
pub(super) const DEFAULT_PORT: u16 = 3306;

/// Bounds the cancel connection's own handshake and its `KILL QUERY` round
/// trip, neither of which `CONNECT_TIMEOUT_SECONDS` reaches -- that one only
/// covers the TCP connect. A cancel that cannot be delivered in a few seconds
/// is not going to be, and without this bound a wedged or maxed-out server
/// hangs the background thread sending it forever, with nothing to show for
/// it.
const CANCEL_TIMEOUT_SECONDS: u64 = 5;

/// The collation id MySQL uses for "no character set at all". A value in such a
/// column is bytes, not text — but so is every number in the text protocol, so
/// this is never the whole test on its own.
const BINARY_COLLATION: u16 = 63;

/// The four schemas the server owns. Nobody wrote them and nobody wants them in
/// a sidebar listing what they wrote, unless they picked one: every query that
/// leaves these out keeps the database the connection selected.
const SYSTEM_SCHEMAS: &str = "('information_schema', 'mysql', 'performance_schema', 'sys')";

/// What `TABLE_TYPE` calls a table that holds rows: MariaDB names one it keeps
/// the history of apart.
const STORED_TABLES: &str = "('BASE TABLE', 'SYSTEM VERSIONED')";

/// Every table. MariaDB's sequence is a `TABLE_TYPE` of its own and is listed
/// apart, as a sequence (`SEQUENCES_SQL`): it is not a relation rows go into.
const TABLES: &str = "('BASE TABLE', 'SYSTEM VERSIONED')";

/// `SYSTEM VIEW` is `information_schema`'s own, and listed only where it is
/// the database selected.
const VIEWS: &str = "('VIEW', 'SYSTEM VIEW')";

const DATABASES_SQL: &str = "
SELECT SCHEMA_NAME AS name, SCHEMA_NAME = DATABASE() AS is_current
FROM information_schema.SCHEMATA
ORDER BY SCHEMA_NAME";

// Apart from `RELATIONS_SQL` because a database with nothing in it has no
// relation to be listed by, and one just created is exactly that.
const SCHEMAS_SQL: &str = "
SELECT SCHEMA_NAME AS schema_name
FROM information_schema.SCHEMATA
WHERE SCHEMA_NAME NOT IN {system} OR SCHEMA_NAME = DATABASE()
";

// The databases the unfiltered tree draws: every one `SCHEMAS_SQL` lists, by
// its own predicate, since `catalog` adds each of those whether or not it
// holds a relation. Routines and sequences are read under the same predicate,
// so they name no database outside it.
const CATALOG_DATABASES_SQL: &str = "
SELECT SCHEMA_NAME AS name, SCHEMA_NAME = DATABASE() AS is_current
FROM information_schema.SCHEMATA
WHERE SCHEMA_NAME NOT IN {system} OR SCHEMA_NAME = DATABASE()
ORDER BY SCHEMA_NAME
";

// A view keeps no comment: its `TABLE_COMMENT` is the word `VIEW`, or why the
// view is broken.
const RELATIONS_SQL: &str = "
SELECT TABLE_SCHEMA AS schema_name,
       TABLE_NAME AS relation_name,
       CASE
           WHEN TABLE_TYPE IN {tables} THEN 'table'
           WHEN TABLE_TYPE IN {views} THEN 'view'
       END AS relation_kind,
       CASE WHEN TABLE_TYPE IN {tables} THEN TABLE_COMMENT END AS relation_comment
FROM information_schema.TABLES
WHERE {schemas}
  AND (TABLE_TYPE IN {tables} OR TABLE_TYPE IN {views})
ORDER BY TABLE_SCHEMA, TABLE_NAME
";

/// The schemas [`RELATIONS_SQL`] reads on a server with a data dictionary:
/// every one but the server's own, unless it is the one selected.
const EVERY_SCHEMA: &str = "(TABLE_SCHEMA NOT IN {system} OR TABLE_SCHEMA = DATABASE()){only}";

// Apart from `RELATIONS_SQL` because naming `DATA_LENGTH` makes the server open
// every table for its engine's statistics, where on MySQL 8 the name and type
// alone come from the data dictionary. Before 8.0 there is none and the type
// opens each table's definition file too, which is why such a server's
// relations are read one database at a time (`Connection::lists_lazily`), and
// its sizes only for the databases read. `TABLE_ROWS` is InnoDB's sampled
// estimate, from the same statistics.
const SIZES_SQL: &str = "
SELECT TABLE_SCHEMA AS schema_name,
       TABLE_NAME AS relation_name,
       DATA_LENGTH + INDEX_LENGTH AS size_bytes,
       TABLE_ROWS AS row_estimate
FROM information_schema.TABLES
WHERE (TABLE_SCHEMA NOT IN {system} OR TABLE_SCHEMA = DATABASE()){only}
  AND TABLE_TYPE IN {stored}
";

// Every column is coalesced because the assembler refuses a null, and several of
// these are null for reasons that are not errors: `ROUTINE_DEFINITION` is null
// for a user without the privilege to read bodies, and `DTD_IDENTIFIER` is null
// for a procedure, which returns nothing by definition.
//
// The parameters are aggregated once and joined, never read by a subquery per
// routine: before 8.0 the server has no data dictionary and rescans
// `PARAMETERS` for each, 7 s for 900 routines against 0.03 s joined.
const ROUTINES_SQL: &str = "
SELECT routine.ROUTINE_SCHEMA AS schema_name,
       routine.ROUTINE_NAME AS routine_name,
       CASE routine.ROUTINE_TYPE
           WHEN 'FUNCTION' THEN 'function'
           WHEN 'PROCEDURE' THEN 'procedure'
       END AS routine_kind,
       COALESCE(argument.list, '') AS identity_arguments,
       COALESCE(routine.DTD_IDENTIFIER, '') AS result_type,
       LOWER(COALESCE(routine.ROUTINE_BODY, '')) AS language,
       COALESCE(routine.ROUTINE_DEFINITION, '') AS definition
FROM information_schema.ROUTINES AS routine
LEFT JOIN (
    SELECT parameter.SPECIFIC_SCHEMA AS routine_schema,
           parameter.SPECIFIC_NAME AS specific_name,
           GROUP_CONCAT(
               CONCAT_WS(' ', parameter.PARAMETER_NAME, parameter.DTD_IDENTIFIER)
               ORDER BY parameter.ORDINAL_POSITION
               SEPARATOR ', '
           ) AS list
    FROM information_schema.PARAMETERS AS parameter
    WHERE (parameter.SPECIFIC_SCHEMA NOT IN {system} OR parameter.SPECIFIC_SCHEMA = DATABASE()){parameter_only}
      -- Position zero is a function's return value, not an argument.
      AND parameter.ORDINAL_POSITION > 0
    GROUP BY parameter.SPECIFIC_SCHEMA, parameter.SPECIFIC_NAME
) AS argument
    ON argument.routine_schema = routine.ROUTINE_SCHEMA
   AND argument.specific_name = routine.SPECIFIC_NAME
WHERE (routine.ROUTINE_SCHEMA NOT IN {system} OR routine.ROUTINE_SCHEMA = DATABASE()){only}
  AND routine.ROUTINE_TYPE IN ('FUNCTION', 'PROCEDURE')
ORDER BY routine.ROUTINE_SCHEMA, routine.ROUTINE_NAME
";

// The names alone: reading a sequence's own table for its current value is not
// needed to list it.
const SEQUENCES_SQL: &str = "
SELECT TABLE_SCHEMA AS schema_name,
       TABLE_NAME AS sequence_name
FROM information_schema.TABLES
WHERE TABLE_TYPE = 'SEQUENCE'
  AND TABLE_SCHEMA NOT IN {system}{only}
ORDER BY 1, 2
";

/// ` AND column IN (...)` over the server-listed names a filter matched, on a
/// line of its own, or nothing when no filter narrows the read. Every name is
/// quoted by the engine, so none can end the literal; the pattern a person
/// typed never gets here. Never called with an empty slice, for `IN ()` is a
/// syntax error on both servers.
fn only_clause(engine: Engine, column: &str, names: Option<&[String]>) -> String {
    let Some(names) = names else {
        return String::new();
    };
    let quoted = names
        .iter()
        .map(|name| engine.quote_literal(name))
        .collect::<Vec<_>>();
    format!("\n  AND {column} IN ({})", quoted.join(", "))
}

fn catalog_databases_sql() -> String {
    CATALOG_DATABASES_SQL.replace("{system}", SYSTEM_SCHEMAS)
}

fn relations_sql(engine: Engine, names: Option<&[String]>) -> String {
    RELATIONS_SQL
        .replace("{schemas}", EVERY_SCHEMA)
        .replace("{system}", SYSTEM_SCHEMAS)
        .replace("{tables}", TABLES)
        .replace("{views}", VIEWS)
        .replace("{only}", &only_clause(engine, "TABLE_SCHEMA", names))
}

/// [`RELATIONS_SQL`] for one server-listed schema, by equality: the one
/// predicate a server before 8.0 answers without opening every database's
/// tables. The name is quoted by the engine.
fn schema_relations_sql(engine: Engine, schema: &str) -> String {
    RELATIONS_SQL
        .replace(
            "{schemas}",
            &format!("TABLE_SCHEMA = {}", engine.quote_literal(schema)),
        )
        .replace("{tables}", TABLES)
        .replace("{views}", VIEWS)
}

/// Whether a server reads its catalog lazily: MySQL before 8.0, which has no
/// data dictionary. MariaDB never, whatever its version.
fn lists_lazily(engine: Engine, version: (u16, u16, u16)) -> bool {
    engine == Engine::MySql && version < (8, 0, 0)
}

/// Whether `engine` at `version` resolves relation metadata through `SHOW`
/// statements instead of `information_schema` joins: MySQL before 8.0 has no
/// data dictionary, so `information_schema.TABLES` / `STATISTICS` joins open
/// every table's `.frm` and stall in `checking permissions` on large schemas.
/// MariaDB and MySQL 8.0+ keep `information_schema`.
fn uses_show_metadata(engine: Engine, version: (u16, u16, u16)) -> bool {
    engine == Engine::MySql && version < (8, 0, 0)
}

/// A statement timeout's timer. A `KILL QUERY` names the session, not the
/// statement, so one sent after its statement ended would stop the next one
/// on that session. Dropped first, the timer sends nothing; dropped while
/// its kill is on the way, it waits for the kill to settle, and the session
/// is not let go before then.
struct Deadline {
    _disarm: std::sync::mpsc::Sender<()>,
    phase: std::sync::Arc<(std::sync::Mutex<Phase>, std::sync::Condvar)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Armed,
    Firing,
    Over,
}

impl Deadline {
    fn arm(limit: std::time::Duration, fire: impl FnOnce() + Send + 'static) -> Self {
        let (disarm, armed) = std::sync::mpsc::channel::<()>();
        let phase = std::sync::Arc::new((
            std::sync::Mutex::new(Phase::Armed),
            std::sync::Condvar::new(),
        ));
        let timer = phase.clone();
        std::thread::spawn(move || {
            if armed.recv_timeout(limit) != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                return;
            }
            let (lock, settled) = &*timer;
            {
                let Ok(mut phase) = lock.lock() else { return };
                if *phase != Phase::Armed {
                    return;
                }
                *phase = Phase::Firing;
            }
            fire();
            if let Ok(mut phase) = lock.lock() {
                *phase = Phase::Over;
            }
            settled.notify_all();
        });
        Self {
            _disarm: disarm,
            phase,
        }
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        let (lock, settled) = &*self.phase;
        let Ok(mut phase) = lock.lock() else { return };
        if *phase == Phase::Armed {
            *phase = Phase::Over;
        }
        while *phase == Phase::Firing {
            match settled.wait(phase) {
                Ok(next) => phase = next,
                Err(_) => return,
            }
        }
    }
}

fn show_tables_sql(schema: &str) -> String {
    format!(
        "SHOW FULL TABLES FROM {}",
        Engine::MySql.quote_identifier(schema)
    )
}

fn show_columns_sql(schema: &str, relation: &str) -> String {
    format!(
        "SHOW FULL COLUMNS FROM {}",
        Engine::MySql.qualified(schema, relation)
    )
}

fn show_index_sql(schema: &str, relation: &str) -> String {
    format!(
        "SHOW INDEX FROM {}",
        Engine::MySql.qualified(schema, relation)
    )
}

fn show_table_status_sql(schema: &str, relation: Option<&str>) -> String {
    let db = Engine::MySql.quote_identifier(schema);
    match relation {
        // `=` on a hex literal: a `LIKE` needs `\` escapes for `_` and `%`, and
        // the server's NO_BACKSLASH_ESCAPES decides how a literal's `\` reads.
        Some(table) => format!(
            "SHOW TABLE STATUS FROM {db} WHERE Name = _utf8 X'{}'",
            hex::encode_upper(table)
        ),
        None => format!("SHOW TABLE STATUS FROM {db}"),
    }
}

fn schema_relations_query(engine: Engine, version: (u16, u16, u16), schema: &str) -> String {
    if uses_show_metadata(engine, version) {
        show_tables_sql(schema)
    } else {
        schema_relations_sql(engine, schema)
    }
}

fn structure_columns_query(
    engine: Engine,
    version: (u16, u16, u16),
    has_generation: bool,
    schema: &str,
    relation: &str,
) -> String {
    if uses_show_metadata(engine, version) {
        show_columns_sql(schema, relation)
    } else {
        structure_sql(&structure_columns_sql(has_generation), schema, relation)
    }
}

fn structure_indexes_query(
    engine: Engine,
    version: (u16, u16, u16),
    has_expression: bool,
    schema: &str,
    relation: &str,
) -> String {
    if uses_show_metadata(engine, version) {
        show_index_sql(schema, relation)
    } else {
        structure_sql(&structure_indexes_sql(has_expression), schema, relation)
    }
}

fn table_engine_query(
    engine: Engine,
    version: (u16, u16, u16),
    schema: &str,
    relation: &str,
) -> String {
    if uses_show_metadata(engine, version) {
        show_table_status_sql(schema, Some(relation))
    } else {
        structure_sql(UNTRANSACTIONAL_SQL, schema, relation)
    }
}

const STRUCTURE_FOREIGN_KEYS_WITH_NAME_SQL: &str = "
SELECT CONSTRAINT_NAME AS constraint_name,
       COLUMN_NAME AS column_name,
       REFERENCED_TABLE_SCHEMA AS referenced_schema,
       REFERENCED_TABLE_NAME AS referenced_table,
       REFERENCED_COLUMN_NAME AS referenced_column
FROM information_schema.KEY_COLUMN_USAGE
WHERE TABLE_SCHEMA = {schema}
  AND TABLE_NAME = {relation}
  AND REFERENCED_TABLE_NAME IS NOT NULL
ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION
";

fn sizes_sql(engine: Engine, names: Option<&[String]>) -> String {
    SIZES_SQL
        .replace("{system}", SYSTEM_SCHEMAS)
        .replace("{stored}", STORED_TABLES)
        .replace("{only}", &only_clause(engine, "TABLE_SCHEMA", names))
}

fn routines_sql(engine: Engine, names: Option<&[String]>) -> String {
    ROUTINES_SQL
        .replace("{system}", SYSTEM_SCHEMAS)
        .replace(
            "{parameter_only}",
            &only_clause(engine, "parameter.SPECIFIC_SCHEMA", names),
        )
        .replace(
            "{only}",
            &only_clause(engine, "routine.ROUTINE_SCHEMA", names),
        )
}

fn sequences_sql(engine: Engine, names: Option<&[String]>) -> String {
    SEQUENCES_SQL
        .replace("{system}", SYSTEM_SCHEMAS)
        .replace("{only}", &only_clause(engine, "TABLE_SCHEMA", names))
}

// The four structure queries name one relation, so they carry `{schema}` and
// `{relation}` placeholders substituted by `structure_sql`. `{generated}` is
// filled by `structure_columns_sql`: `GENERATION_EXPRESSION` arrived in MySQL
// 5.7.6 and MariaDB 10.2.5, and naming it on an older server fails the whole
// tab.
const STRUCTURE_COLUMNS_SQL: &str = "
SELECT COLUMN_NAME AS `Field`,
       COLUMN_TYPE AS `Type`,
       IS_NULLABLE AS `Null`,
       COLUMN_DEFAULT AS `Default`,
       EXTRA AS `Extra`,
       COLUMN_COMMENT AS `Comment`,
       {generated} AS generation_expression
FROM information_schema.COLUMNS
WHERE TABLE_SCHEMA = {schema}
  AND TABLE_NAME = {relation}
ORDER BY ORDINAL_POSITION
";

// One row per key part, grouped by `indexes` rather than `GROUP_CONCAT`, which
// `group_concat_max_len` cuts short without a word. A functional key part has
// no `COLUMN_NAME`, only an `EXPRESSION`, a column MySQL grew in 8.0.13 and
// MariaDB lacks. `{key_name}` names the expression where the server has the
// column and a placeholder where it does not, so such a key part is shown
// rather than failing the whole tab. A `/*!80013 … */` comment would pick the
// column on MySQL and MariaDB alike, but PolarDB-X parses it as a hint and
// fails.
const STRUCTURE_INDEXES_SQL: &str = "
SELECT INDEX_NAME AS object_name,
       NON_UNIQUE AS non_unique,
       COLUMN_NAME AS column_name,
       CONCAT(
           {key_name},
           COALESCE(CONCAT('(', SUB_PART, ')'), ''),
           CASE WHEN COLLATION = 'D' THEN ' DESC' ELSE '' END
       ) AS key_part
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA = {schema}
  AND TABLE_NAME = {relation}
ORDER BY INDEX_NAME, SEQ_IN_INDEX
";

// Each asks the table a structure query reads, not the catalog's description
// of it: servers that emulate `information_schema` disagree on how they report
// either. An empty result still describes its columns.
const STATISTICS_COLUMNS_SQL: &str = "SELECT * FROM information_schema.STATISTICS LIMIT 0";
const COLUMNS_COLUMNS_SQL: &str = "SELECT * FROM information_schema.COLUMNS LIMIT 0";

/// `None` when the probe failed, which says nothing about the column.
fn column_probe(described: Result<QueryResult, DbError>, name: &str) -> Option<bool> {
    let described = described.ok()?;
    Some(
        described
            .columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(name)),
    )
}

/// The cached answer, or the probe's when it has one. A failed probe reads as
/// no column for this call only and is asked again next time: a wrong `false`
/// kept for the session would label every functional key part a placeholder.
fn cached_probe(cell: &OnceLock<bool>, probe: impl FnOnce() -> Option<bool>) -> bool {
    if let Some(known) = cell.get() {
        return *known;
    }
    let probed = probe();
    if let Some(known) = probed {
        let _ = cell.set(known);
    }
    probed.unwrap_or(false)
}

/// A server without the column has no generated columns to describe.
fn structure_columns_sql(has_generation: bool) -> String {
    STRUCTURE_COLUMNS_SQL.replace(
        "{generated}",
        if has_generation {
            "GENERATION_EXPRESSION"
        } else {
            "NULL"
        },
    )
}

fn structure_indexes_sql(has_expression: bool) -> String {
    STRUCTURE_INDEXES_SQL.replace(
        "{key_name}",
        if has_expression {
            "COALESCE(COLUMN_NAME, EXPRESSION)"
        } else {
            "COALESCE(COLUMN_NAME, '(expression)')"
        },
    )
}

// `CHECK` is deliberately absent. Its clause lives in
// `information_schema.CHECK_CONSTRAINTS`, a table MySQL only grew in 8.0.16, and
// a Structure tab that fails wholesale against an older server is worse than one
// that shows the constraints every server has.
const STRUCTURE_CONSTRAINTS_SQL: &str = "
SELECT table_constraint.CONSTRAINT_NAME AS object_name,
       CASE table_constraint.CONSTRAINT_TYPE
           WHEN 'FOREIGN KEY' THEN CONCAT(
               'FOREIGN KEY (', {columns}, ') REFERENCES ',
               COALESCE((
                   SELECT CONCAT(
                              key_column.REFERENCED_TABLE_NAME, ' (',
                              GROUP_CONCAT(
                                  key_column.REFERENCED_COLUMN_NAME
                                  ORDER BY key_column.ORDINAL_POSITION
                                  SEPARATOR ', '
                              ), ')'
                          )
                   FROM information_schema.KEY_COLUMN_USAGE AS key_column
                   WHERE key_column.CONSTRAINT_SCHEMA = table_constraint.CONSTRAINT_SCHEMA
                     AND key_column.CONSTRAINT_NAME = table_constraint.CONSTRAINT_NAME
                     AND key_column.TABLE_NAME = table_constraint.TABLE_NAME
                   -- Named beside an aggregate, so `only_full_group_by` -- on by
                   -- default since 5.7 -- requires it grouped. A foreign key
                   -- references one table, so this is one row either way.
                   GROUP BY key_column.REFERENCED_TABLE_NAME
               ), '')
           )
           ELSE CONCAT(table_constraint.CONSTRAINT_TYPE, ' (', {columns}, ')')
       END AS definition
FROM information_schema.TABLE_CONSTRAINTS AS table_constraint
WHERE table_constraint.TABLE_SCHEMA = {schema}
  AND table_constraint.TABLE_NAME = {relation}
  AND table_constraint.CONSTRAINT_TYPE IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
ORDER BY table_constraint.CONSTRAINT_NAME
";

// A sibling of the constraint query rather than a second reading of its text:
// that one renders DDL for the Structure tab, this one wants the fields, and one
// query doing both would have to pick. `REFERENCED_TABLE_NAME IS NOT NULL` is
// what separates the foreign keys from every other key sharing the view, and
// `REFERENCED_TABLE_SCHEMA` is read rather than assumed because InnoDB takes a
// foreign key across databases.
const STRUCTURE_FOREIGN_KEYS_SQL: &str = "
SELECT COLUMN_NAME AS column_name,
       REFERENCED_TABLE_SCHEMA AS referenced_schema,
       REFERENCED_TABLE_NAME AS referenced_table,
       REFERENCED_COLUMN_NAME AS referenced_column
FROM information_schema.KEY_COLUMN_USAGE
WHERE TABLE_SCHEMA = {schema}
  AND TABLE_NAME = {relation}
  AND REFERENCED_TABLE_NAME IS NOT NULL
ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION
";

// The same view read from the referenced side: who points at this relation.
const REFERENCES_SQL: &str = "
SELECT TABLE_SCHEMA AS source_schema,
       TABLE_NAME AS source_table,
       COLUMN_NAME AS column_name,
       REFERENCED_COLUMN_NAME AS referenced_column,
       CONSTRAINT_NAME AS constraint_name
FROM information_schema.KEY_COLUMN_USAGE
WHERE REFERENCED_TABLE_SCHEMA = {schema}
  AND REFERENCED_TABLE_NAME = {relation}
ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION
";

/// The columns a constraint covers, in key order. Spliced into the query above
/// twice, which is why it is a fragment rather than a second round trip.
const CONSTRAINT_COLUMNS_SQL: &str = "COALESCE((
    SELECT GROUP_CONCAT(
               key_column.COLUMN_NAME
               ORDER BY key_column.ORDINAL_POSITION
               SEPARATOR ', '
           )
    FROM information_schema.KEY_COLUMN_USAGE AS key_column
    WHERE key_column.CONSTRAINT_SCHEMA = table_constraint.CONSTRAINT_SCHEMA
      AND key_column.CONSTRAINT_NAME = table_constraint.CONSTRAINT_NAME
      AND key_column.TABLE_NAME = table_constraint.TABLE_NAME
), '')";

// The ER diagram's three reads, each over a whole database. A table with no
// columns still comes back, as one row of NULLs, so it is drawn.
const GRAPH_COLUMNS_SQL: &str = "
SELECT base_table.TABLE_SCHEMA AS table_schema,
       base_table.TABLE_NAME AS table_name,
       column_entry.COLUMN_NAME AS column_name,
       column_entry.COLUMN_TYPE AS data_type,
       CASE column_entry.IS_NULLABLE WHEN 'YES' THEN 'yes' ELSE 'no' END AS nullable
FROM information_schema.TABLES AS base_table
LEFT JOIN information_schema.COLUMNS AS column_entry
    ON column_entry.TABLE_SCHEMA = base_table.TABLE_SCHEMA
    AND column_entry.TABLE_NAME = base_table.TABLE_NAME
WHERE base_table.TABLE_SCHEMA = {schema}
  AND base_table.TABLE_TYPE IN {stored}
ORDER BY base_table.TABLE_SCHEMA, base_table.TABLE_NAME, column_entry.ORDINAL_POSITION
";

// A functional part (no `COLUMN_NAME`) leaves the columns not unique in
// themselves. A prefix part (`SUB_PART`) does not: equal values have equal
// prefixes, so the full columns are unique too.
const GRAPH_UNIQUE_KEYS_SQL: &str = "
SELECT statistic.TABLE_SCHEMA AS table_schema,
       statistic.TABLE_NAME AS table_name,
       statistic.INDEX_NAME AS constraint_name,
       statistic.COLUMN_NAME AS column_name,
       CASE WHEN statistic.INDEX_NAME = 'PRIMARY' THEN 'primary' ELSE 'unique' END AS key_kind
FROM information_schema.STATISTICS AS statistic
WHERE statistic.TABLE_SCHEMA = {schema}
  AND statistic.NON_UNIQUE = 0
  AND NOT EXISTS (
      SELECT 1
      FROM information_schema.STATISTICS AS part
      WHERE part.TABLE_SCHEMA = statistic.TABLE_SCHEMA
        AND part.TABLE_NAME = statistic.TABLE_NAME
        AND part.INDEX_NAME = statistic.INDEX_NAME
        AND part.COLUMN_NAME IS NULL
  )
ORDER BY statistic.TABLE_SCHEMA, statistic.TABLE_NAME, statistic.INDEX_NAME, statistic.SEQ_IN_INDEX
";

const GRAPH_FOREIGN_KEYS_SQL: &str = "
SELECT TABLE_SCHEMA AS table_schema,
       TABLE_NAME AS table_name,
       CONSTRAINT_NAME AS constraint_name,
       COLUMN_NAME AS column_name,
       REFERENCED_TABLE_SCHEMA AS referenced_schema,
       REFERENCED_TABLE_NAME AS referenced_table,
       REFERENCED_COLUMN_NAME AS referenced_column
FROM information_schema.KEY_COLUMN_USAGE
WHERE TABLE_SCHEMA = {schema}
  AND REFERENCED_TABLE_NAME IS NOT NULL
ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION
";

/// The storage engine of a table whose engine cannot roll back: no row when
/// it can, or when it has none (a view). Read from the server's own list of
/// engines rather than a list of names: MyISAM, Aria and MEMORY answer `NO`.
const UNTRANSACTIONAL_SQL: &str = "
SELECT t.ENGINE AS engine
FROM information_schema.TABLES AS t
JOIN information_schema.ENGINES AS e ON e.ENGINE = t.ENGINE
WHERE t.TABLE_SCHEMA = {schema}
  AND t.TABLE_NAME = {relation}
  AND e.TRANSACTIONS <> 'YES'
";

/// The primary key's columns, one row each in key order, and on every row the
/// storage engine of the table when it cannot roll back (NULL when it can, or
/// for a view). One round trip answers both: a table with no key still comes
/// back as one row, with a NULL `column_name`. The engine is read from the
/// server's own list of engines rather than a list of names: MyISAM, Aria and
/// MEMORY answer `NO`.
const PRIMARY_KEY_SQL: &str = "
SELECT s.COLUMN_NAME AS column_name,
       IF(e.TRANSACTIONS <> 'YES', t.ENGINE, NULL) AS untransactional_engine
FROM information_schema.TABLES AS t
LEFT JOIN information_schema.ENGINES AS e ON e.ENGINE = t.ENGINE
LEFT JOIN information_schema.STATISTICS AS s
  ON s.TABLE_SCHEMA = t.TABLE_SCHEMA
  AND s.TABLE_NAME = t.TABLE_NAME
  AND s.INDEX_NAME = 'PRIMARY'
WHERE t.TABLE_SCHEMA = {schema}
  AND t.TABLE_NAME = {relation}
ORDER BY s.SEQ_IN_INDEX
";

/// What a table with no primary key is edited by: each of its columns, the type
/// the catalog names and whether the server computes it. Answers for a base
/// table alone; a view has no row of its own to name by its values.
///
/// `{data_type}` is [`edit_columns_sql`]'s to fill: the catalog's own type name,
/// except where the engine hides a type behind another.
const EDIT_COLUMNS_SQL: &str = "
SELECT c.COLUMN_NAME AS column_name,
       {data_type} AS data_type,
       IF(c.EXTRA LIKE '%VIRTUAL GENERATED%' OR c.EXTRA LIKE '%STORED GENERATED%',
          'yes', 'no') AS is_generated,
       @@session.time_zone AS session_time_zone,
       @@system_time_zone AS system_time_zone
FROM information_schema.COLUMNS AS c
JOIN information_schema.TABLES AS t
  ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME
WHERE c.TABLE_SCHEMA = {schema}
  AND c.TABLE_NAME = {relation}
  AND t.TABLE_TYPE = 'BASE TABLE'
ORDER BY c.ORDINAL_POSITION
";

/// [`EDIT_COLUMNS_SQL`] for `engine`.
///
/// MariaDB has no JSON type: `JSON` is a `LONGTEXT` with a `json_valid` check
/// of the column's own name, and the catalog's `DATA_TYPE` says `longtext`. The
/// check is what tells such a column from text, so it is reported as `json`.
fn edit_columns_sql(engine: Engine) -> String {
    let data_type = match engine {
        Engine::MariaDb => {
            "IF(c.DATA_TYPE = 'longtext' AND EXISTS (
                SELECT 1 FROM information_schema.CHECK_CONSTRAINTS AS k
                WHERE k.CONSTRAINT_SCHEMA = c.TABLE_SCHEMA
                  AND k.TABLE_NAME = c.TABLE_NAME
                  AND k.CONSTRAINT_NAME = c.COLUMN_NAME
                  AND k.CHECK_CLAUSE LIKE 'json\\_valid(%'
            ), 'json', c.DATA_TYPE)"
        }
        _ => "c.DATA_TYPE",
    };
    EDIT_COLUMNS_SQL.replace("{data_type}", data_type)
}

/// The key-part rows of [`STRUCTURE_INDEXES_SQL`] as one index per name. The
/// definition names the plain columns alone, as it always has.
fn assemble_indexes(result: &QueryResult) -> Result<Vec<Index>, DbError> {
    let mut indexes = Vec::new();
    // Grouped by `object_name`, the first column.
    for parts in result.rows.chunk_by(|a, b| a.get(0) == b.get(0)) {
        let name = required_cell(result, &parts[0], "object_name")?;
        let unique = required_cell(result, &parts[0], "non_unique")? == "0";
        let covered: Vec<&str> = parts
            .iter()
            .filter_map(|row| optional_cell(result, row, "column_name"))
            .collect();
        indexes.push(Index {
            name: name.to_string(),
            kind: match () {
                _ if name == "PRIMARY" => IndexKind::Primary,
                _ if unique => IndexKind::Unique,
                _ => IndexKind::Plain,
            },
            columns: parts
                .iter()
                .map(|row| required_cell(result, row, "key_part").map(str::to_string))
                .collect::<Result<_, _>>()?,
            predicate: None,
            definition: format!(
                "{} ({})",
                if unique { "UNIQUE INDEX" } else { "INDEX" },
                covered.join(", ")
            ),
        });
    }
    Ok(indexes)
}

/// Case-insensitive column lookup for `SHOW` result sets, whose column labels
/// vary in casing across server versions (`Field`/`FIELD`, `Key_name`/`KEY_NAME`).
fn cell_ci<'a>(result: &'a QueryResult, row: &'a super::Row, column: &str) -> Option<&'a str> {
    let at = result
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(column))?;
    row.get(at)
}

/// Whether any `SHOW GRANTS` line grants `ALL PRIVILEGES` or `SUPER`.
/// Inspects only the privilege list before ` ON ` so a database or table name
/// containing `SUPER` cannot false-positive.
fn grants_have_elevated_privileges(grants: &[&str]) -> bool {
    grants.iter().any(|line| {
        let upper = line.to_ascii_uppercase();
        let Some(rest) = upper.trim_start().strip_prefix("GRANT ") else {
            return false;
        };
        let Some((privs, _)) = rest.split_once(" ON ") else {
            return false;
        };
        privs.split(',').any(|p| {
            let p = p.trim();
            p == "ALL PRIVILEGES" || p == "ALL" || p == "SUPER"
        })
    })
}

/// Whether `error` is MySQL's ER_WRONG_OBJECT (1347, `is not BASE TABLE`),
/// returned when `SHOW INDEX` is asked of a view.
fn is_not_base_table_error(error: &DbError) -> bool {
    error.message.contains("is not BASE TABLE") || error.message.contains("1347")
}

fn assemble_show_tables(schema: &str, result: &QueryResult) -> Catalog {
    let mut relations = Vec::new();
    for row in &result.rows {
        let Some(name) = row.get(0) else {
            continue;
        };
        let kind = match row.get(1).unwrap_or("BASE TABLE") {
            "VIEW" | "SYSTEM VIEW" => RelationKind::View,
            "BASE TABLE" | "SYSTEM VERSIONED" => RelationKind::Table,
            _ => continue,
        };
        relations.push(Relation {
            name: name.to_string(),
            kind,
            partition_of: None,
            size: None,
            rows: None,
            comment: None,
        });
    }
    relations.sort_by(|a, b| a.name.cmp(&b.name));
    Catalog {
        schemas: vec![Schema {
            name: schema.to_string(),
            relations,
            routines: Vec::new(),
            sequences: Vec::new(),
        }],
        ..Catalog::default()
    }
}

/// An `ENUM` column's values, read out of its `COLUMN_TYPE`, which spells a
/// quote in a value as two and a backslash as two. A `SET` holds several of
/// its values at once, so it is not offered one to pick.
///
/// The server builds that text in `utf8mb3` and writes `?` for a character
/// past it, in `SHOW CREATE TABLE` too, so a value holding a `?` may be
/// another one, and the column is offered none.
fn enum_choices(column_type: &str) -> Vec<String> {
    super::enum_labels(
        column_type,
        super::EnumSpelling {
            heads: &["enum"],
            backslash: true,
            numbered: false,
        },
    )
    .filter(|labels| !labels.iter().any(|label| label.contains('?')))
    .unwrap_or_default()
}

/// Both SHOW FULL COLUMNS and information_schema expose generation in Extra.
/// Only information_schema can also supply the expression.
fn assemble_mysql_columns(
    engine: Engine,
    result: &QueryResult,
) -> Result<Vec<ColumnDefinition>, DbError> {
    let mut columns = Vec::with_capacity(result.rows.len());
    for row in &result.rows {
        let field = |key| {
            cell_ci(result, row, key)
                .ok_or_else(|| plain_error(format!("Missing {key} in column metadata.")))
        };
        let data_type = field("Type")?;
        let mut column = ColumnDefinition {
            choices: enum_choices(data_type),
            name: field("Field")?.to_string(),
            data_type: data_type.to_string(),
            nullable: field("Null")?.eq_ignore_ascii_case("YES"),
            default: cell_ci(result, row, "Default")
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            comment: cell_ci(result, row, "Comment")
                .filter(|comment| !comment.is_empty())
                .map(str::to_string),
        };
        let extra = field("Extra")?.to_ascii_uppercase();
        if extra.contains("AUTO_INCREMENT") {
            column.default = Some("AUTO_INCREMENT".into());
        } else if let Some(marker) = ["VIRTUAL GENERATED", "STORED GENERATED"]
            .into_iter()
            .find(|marker| extra.contains(*marker))
        {
            column.default = Some(match cell_ci(result, row, "generation_expression") {
                Some(expression) if !expression.is_empty() => {
                    format!("GENERATED ALWAYS AS ({expression})")
                }
                _ => marker.into(),
            });
        } else if let Some(literal) = column.default.as_deref()
            && engine.generates(&column)
        {
            // The catalog can return unquoted text identical to a generation
            // marker. Preserve it as a literal so copies include stored values.
            column.default = Some(engine.quote_literal(literal));
        }
        columns.push(column);
    }
    Ok(columns)
}

fn assemble_show_indexes(
    result: &QueryResult,
) -> Result<(Vec<Index>, Vec<NamedDefinition>), DbError> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<&super::Row>> = HashMap::new();
    for row in &result.rows {
        let Some(name) = cell_ci(result, row, "Key_name") else {
            continue;
        };
        if !grouped.contains_key(name) {
            order.push(name.to_string());
        }
        grouped.entry(name.to_string()).or_default().push(row);
    }
    order.sort();
    let mut indexes = Vec::with_capacity(order.len());
    let mut constraints = Vec::new();
    for name in order {
        let mut parts = grouped.remove(&name).unwrap_or_default();
        parts.sort_by_key(|row| {
            cell_ci(result, row, "Seq_in_index")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0)
        });
        let unique = cell_ci(result, parts[0], "Non_unique") == Some("0");
        let mut covered = Vec::new();
        let mut key_parts = Vec::new();
        for row in &parts {
            let col = cell_ci(result, row, "Column_name");
            if let Some(c) = col {
                covered.push(c);
            }
            let expr = col
                .or_else(|| cell_ci(result, row, "Expression"))
                .unwrap_or("(expression)");
            let mut part = expr.to_string();
            if let Some(sub) = cell_ci(result, row, "Sub_part").filter(|s| !s.is_empty()) {
                part.push('(');
                part.push_str(sub);
                part.push(')');
            }
            if cell_ci(result, row, "Collation") == Some("D") {
                part.push_str(" DESC");
            }
            key_parts.push(part);
        }
        if unique {
            let kind_label = if name == "PRIMARY" {
                "PRIMARY KEY"
            } else {
                "UNIQUE"
            };
            constraints.push(NamedDefinition {
                name: name.clone(),
                definition: format!("{kind_label} ({})", covered.join(", ")),
            });
        }
        indexes.push(Index {
            kind: match () {
                _ if name == "PRIMARY" => IndexKind::Primary,
                _ if unique => IndexKind::Unique,
                _ => IndexKind::Plain,
            },
            name,
            columns: key_parts,
            predicate: None,
            definition: format!(
                "{} ({})",
                if unique { "UNIQUE INDEX" } else { "INDEX" },
                covered.join(", ")
            ),
        });
    }
    Ok((indexes, constraints))
}

fn assemble_show_primary_key(result: &QueryResult) -> Vec<String> {
    let mut parts: Vec<(u32, String)> = result
        .rows
        .iter()
        .filter(|row| cell_ci(result, row, "Key_name") == Some("PRIMARY"))
        .filter_map(|row| {
            let col = cell_ci(result, row, "Column_name")?.to_string();
            let seq = cell_ci(result, row, "Seq_in_index")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            Some((seq, col))
        })
        .collect();
    parts.sort_by_key(|(seq, _)| *seq);
    parts.into_iter().map(|(_, col)| col).collect()
}

fn assemble_show_engines(result: &QueryResult) -> HashMap<String, bool> {
    result
        .rows
        .iter()
        .filter_map(|row| {
            let engine = cell_ci(result, row, "Engine")?.to_ascii_lowercase();
            let transactional =
                cell_ci(result, row, "Transactions").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
            Some((engine, transactional))
        })
        .collect()
}

fn assemble_show_table_status_engine(result: &QueryResult) -> Option<String> {
    let row = result.rows.first()?;
    cell_ci(result, row, "Engine")
        .filter(|e| !e.is_empty())
        .map(str::to_string)
}

fn assemble_show_table_status_sizes(schema: &str, result: &QueryResult) -> Sizes {
    let mut tables = HashMap::new();
    for row in &result.rows {
        if cell_ci(result, row, "Engine").is_none_or(str::is_empty) {
            continue;
        }
        let Some(name) = cell_ci(result, row, "Name") else {
            continue;
        };
        let data_len = cell_ci(result, row, "Data_length").and_then(|v| v.parse::<u64>().ok());
        let idx_len = cell_ci(result, row, "Index_length").and_then(|v| v.parse::<u64>().ok());
        let size_bytes = match (data_len, idx_len) {
            (Some(d), Some(i)) => Some(d.saturating_add(i)),
            _ => None,
        };
        let row_estimate = cell_ci(result, row, "Rows").and_then(|v| v.parse::<u64>().ok());
        tables.insert(
            name.to_string(),
            Statistics {
                size: size_bytes,
                rows: row_estimate,
            },
        );
    }
    let mut sizes = Sizes::new();
    if !tables.is_empty() {
        sizes.insert(schema.to_string(), tables);
    }
    sizes
}

fn assemble_foreign_key_constraints(result: &QueryResult) -> Vec<NamedDefinition> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, (&str, Vec<&str>, Vec<&str>)> = HashMap::new();
    for row in &result.rows {
        let (Some(name), Some(col), Some(ref_table), Some(ref_col)) = (
            optional_cell(result, row, "constraint_name"),
            optional_cell(result, row, "column_name"),
            optional_cell(result, row, "referenced_table"),
            optional_cell(result, row, "referenced_column"),
        ) else {
            continue;
        };
        if !grouped.contains_key(name) {
            order.push(name.to_string());
        }
        let entry = grouped
            .entry(name.to_string())
            .or_insert_with(|| (ref_table, Vec::new(), Vec::new()));
        entry.1.push(col);
        entry.2.push(ref_col);
    }
    order
        .into_iter()
        .filter_map(|name| {
            let (ref_table, cols, ref_cols) = grouped.remove(&name)?;
            Some(NamedDefinition {
                name,
                definition: format!(
                    "FOREIGN KEY ({}) REFERENCES {ref_table} ({})",
                    cols.join(", "),
                    ref_cols.join(", ")
                ),
            })
        })
        .collect()
}

fn show_table_columns(
    result: &QueryResult,
    session_tz: &str,
    system_tz: &str,
) -> Option<Vec<TableColumn>> {
    let fixed = fixed_time_zone(session_tz, system_tz);
    let columns = result
        .rows
        .iter()
        .map(|row| {
            let name = cell_ci(result, row, "Field")?.to_string();
            let raw_type = cell_ci(result, row, "Type")?;
            // Strip length/attributes (e.g. `int(11) unsigned` -> `int`) to
            // match `information_schema.COLUMNS.DATA_TYPE`.
            let data_type = raw_type
                .split(|c: char| c == '(' || c.is_ascii_whitespace())
                .next()
                .unwrap_or(raw_type)
                .to_ascii_lowercase();
            let extra = cell_ci(result, row, "Extra").unwrap_or_default();
            let generated =
                extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED");
            Some(TableColumn {
                name,
                zoned: data_type == "timestamp" && !fixed,
                data_type,
                generated,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (!columns.is_empty()).then_some(columns)
}

/// A `mysql://` URL, read by dbdelve rather than by the driver.
///
/// The driver has its own URL parser with a fixed key list, and it would refuse
/// the whole string over an `sslmode` it does not know — naming neither the
/// option nor the reason, which is the same trap the Postgres side documents.
/// dbdelve owns both TLS keys and builds the driver's options from fields.
pub fn config_from_url(url: &str) -> Result<ServerConfig, String> {
    super::server_from_url(url, "MySQL")
}

/// The fields every connection needs, query or cancel alike. `dial` is an
/// address in place of the server's host: a tunnel's, or the one of the
/// host's own addresses a session reached when the first was not there.
fn base_options(server: &ServerConfig, dial: Option<SocketAddr>) -> OptsBuilder {
    let (host, port) = match dial {
        Some(dial) => (dial.ip().to_string(), dial.port()),
        None => (server.host.clone(), server.port.unwrap_or(DEFAULT_PORT)),
    };
    let options = OptsBuilder::new()
        .ip_or_hostname(Some(host))
        .tcp_port(port)
        // A loopback address would otherwise have the driver ask the server
        // for its socket path and reconnect to that path here, on this
        // machine: past the tunnel, or past the TLS the profile asked for,
        // since a socket is never encrypted, to whatever server is listening
        // locally.
        .prefer_socket(dial.is_none())
        .db_name((!server.database.is_empty()).then(|| server.database.clone()))
        .user(Some(server.user.clone()))
        .tcp_connect_timeout(Some(Duration::from_secs(
            server
                .properties
                .connect_timeout
                .map_or(CONNECT_TIMEOUT_SECONDS, u64::from),
        )));
    // Set only when the profile names one: unset, the driver sends its own
    // `program_name`, as it did before the property existed. Never through
    // `init`, which carries the statement timeout.
    match &server.properties.application_name {
        Some(name) => options.connect_attrs(Some(HashMap::from([("program_name", name.as_str())]))),
        None => options,
    }
}

#[cfg(test)]
thread_local! {
    /// Connection attempts `open` has made on this thread. The compose
    /// healthchecks connect every two seconds, so the server's own counters
    /// cannot count one open's attempts.
    static OPEN_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Open a connection to `dial`, or to the host by name where there is none,
/// falling back to plaintext exactly where `sslmode=prefer` allows it. With
/// `fail_over`, a name whose first address is not there is tried at the
/// others, and the address reached comes back with the connection, for
/// everything opened beside it to reach the same server. Shared by the query
/// connection and the cancel connection so the fallbacks cannot drift between
/// them.
fn open(
    server: &ServerConfig,
    engine: Engine,
    dial: Option<SocketAddr>,
    fail_over: bool,
    options: impl Fn(Option<SocketAddr>) -> OptsBuilder,
) -> Result<(Conn, Option<SocketAddr>), DbError> {
    // The driver builds its TLS on rustls's default provider.
    crate::tls::install_provider();
    let password = server.login_password(engine)?;
    // Offered only when there is one. An empty password is not the same as no
    // password, and IAM auth relies on the latter.
    let options = |dial| options(dial).pass((!password.is_empty()).then(|| password.to_string()));
    let opened = match handshake(options(dial), server) {
        // verify-full checks the certificate against the host dialled, so an
        // address in the name's place would check the certificate against
        // something the user never typed.
        Err(error)
            if fail_over
                && dial.is_none()
                && unusable_address(&error)
                && server.sslmode != SslMode::VerifyFull =>
        {
            on_any_address(resolved(server), error, |address| {
                handshake(options(Some(address)), server)
            })
        }
        opened => opened.map(|connection| (connection, dial)),
    };
    server.forgetting_on_failure(
        engine,
        opened.map_err(|error| connect_error(&error, server)),
    )
}

fn handshake(options: OptsBuilder, server: &ServerConfig) -> Result<Conn, ::mysql::Error> {
    #[cfg(test)]
    OPEN_ATTEMPTS.set(OPEN_ATTEMPTS.get() + 1);
    match Conn::new(over(options.clone(), ssl_options(server))) {
        // `prefer` is the one rung where a weaker connection is reachable, and
        // reaching it is what the word means. The driver cannot say "encrypt if
        // you can" in one attempt, so this is two — which is what libpq's own
        // `prefer` amounts to. No other mode falls back, and not where nothing
        // answered at all: plaintext would find nobody there either.
        Err(encrypted) if server.sslmode == SslMode::Prefer && !unusable_address(&encrypted) => {
            #[cfg(test)]
            OPEN_ATTEMPTS.set(OPEN_ATTEMPTS.get() + 1);
            Conn::new(over(options, None)).map_err(|plaintext| after_prefer(encrypted, plaintext))
        }
        connected => connected,
    }
}

/// Which of `prefer`'s two failures to show. A server did answer the encrypted
/// attempt, so a plaintext one that finds nobody must not read as nothing
/// there. Nor may one refused for wanting the password in clear text, unless
/// the server could not take TLS: the encrypted attempt got past that point,
/// and its error (a rejected token, say) is the one to act on.
fn after_prefer(encrypted: ::mysql::Error, plaintext: ::mysql::Error) -> ::mysql::Error {
    let tls_refused = matches!(
        encrypted,
        ::mysql::Error::DriverError(::mysql::DriverError::TlsNotSupported)
    );
    if unusable_address(&plaintext) || (wants_cleartext(&plaintext) && !tls_refused) {
        encrypted
    } else {
        plaintext
    }
}

/// Every address the server's host resolves to, in the resolver's order.
///
/// ponytail: the first is dialled again, though the name already failed
/// there: the driver does not say which address it tried, and under DNS
/// round-robin it need not be the first of a fresh lookup. One more refusal
/// is cheap; matching it up would need the driver's own lookup.
fn resolved(server: &ServerConfig) -> Vec<SocketAddr> {
    (server.host.as_str(), server.port.unwrap_or(DEFAULT_PORT))
        .to_socket_addrs()
        .map_or_else(|_| Vec::new(), Iterator::collect)
}

/// `attempt` at each of `addresses` in turn, after `first` came back from the
/// name, until one is there: the connection and the address it reached.
///
/// The driver dials only the first address a name resolves to: its connect
/// gives up at the first one that refuses rather than moving to the next. So
/// `localhost` resolving to `::1` first never reaches a server listening on
/// `127.0.0.1` alone, which every other client does. A name with one address
/// has nothing left to try, and the first error is the one the user can act
/// on, since it names what they typed.
fn on_any_address(
    addresses: Vec<SocketAddr>,
    first: ::mysql::Error,
    attempt: impl Fn(SocketAddr) -> Result<Conn, ::mysql::Error>,
) -> Result<(Conn, Option<SocketAddr>), ::mysql::Error> {
    if addresses.len() < 2 {
        return Err(first);
    }
    for address in addresses {
        match attempt(address) {
            Err(error) if unusable_address(&error) => {}
            reached => return reached.map(|connection| (connection, Some(address))),
        }
    }
    Err(first)
}

/// Nothing answered at the address dialled, where another may. A timeout is
/// left out: it costs `CONNECT_TIMEOUT_SECONDS` an address to find out.
fn unusable_address(error: &::mysql::Error) -> bool {
    use std::io::ErrorKind::{
        AddrNotAvailable, ConnectionRefused, HostUnreachable, NetworkUnreachable,
    };
    matches!(
        error,
        ::mysql::Error::DriverError(::mysql::DriverError::CouldNotConnect(Some((_, _, kind))))
            if matches!(kind, ConnectionRefused | HostUnreachable | NetworkUnreachable | AddrNotAvailable)
    )
}

/// `options` over `tls`, answering a server that asks for the password in
/// clear text (`mysql_clear_password`, which RDS IAM and Azure Entra ID use)
/// only when this attempt goes encrypted. The driver refuses the plugin by
/// default, as libmysqlclient does, and a plaintext socket must never carry a
/// password in the clear. With TLS asked for, the driver fails rather than
/// carry on unencrypted, and `prefer`'s plaintext retry is built without TLS,
/// so without the plugin. Over TLS it gives away nothing new: a
/// `caching_sha2_password` server already gets the password in clear text
/// over TLS whenever its cache misses.
fn over(options: OptsBuilder, tls: Option<SslOpts>) -> OptsBuilder {
    let encrypted = tls.is_some();
    let options = options.ssl_opts(tls).enable_cleartext_plugin(encrypted);
    // The driver would otherwise leave a TLS login on loopback for the server's
    // Unix socket, which carries no TLS, and the cleartext password with it.
    if encrypted {
        options.prefer_socket(false)
    } else {
        options
    }
}

/// Whether a server at `version` recognises the session statement-timeout
/// variable: MySQL added `max_execution_time` in 5.7.8 and MariaDB added
/// `max_statement_time` in 10.1.0.
fn supports_statement_timeout(engine: Engine, version: (u16, u16, u16)) -> bool {
    match engine {
        Engine::MariaDb => version >= (10, 1, 0),
        _ => version >= (5, 7, 8),
    }
}

/// The session timeout statement for `engine` at `version`, or `None` when no
/// timeout is asked for or the server is too old to know the variable (in
/// which case [`Connection::deadline`] enforces it on the client side with
/// `KILL QUERY`).
fn timeout_statement(
    statement_timeout: u32,
    engine: Engine,
    version: (u16, u16, u16),
) -> Option<String> {
    if statement_timeout == 0 || !supports_statement_timeout(engine, version) {
        return None;
    }
    Some(match engine {
        Engine::MariaDb => format!("SET SESSION max_statement_time = {statement_timeout}"),
        _ => format!(
            "SET SESSION max_execution_time = {}",
            u64::from(statement_timeout) * 1_000
        ),
    })
}

/// What a profile's connection runs once at connect, as session defaults.
///
/// The read-only hold comes first, for an agent's config
/// ([`ServerConfig::read_only`]); a session that holds it starts read-only,
/// before any statement of its own. The timeout is never spliced into the
/// user's own submission -- see `ServerConfig::statement_timeout` for what
/// it does and does not bound. MySQL's `max_execution_time` counts
/// milliseconds (from 5.7.8) and MariaDB's `max_statement_time` seconds (from
/// 10.1.0); older servers skip the variable and use [`Connection::deadline`].
#[cfg(test)]
fn init_statements(server: &ServerConfig, engine: Engine, version: (u16, u16, u16)) -> Vec<String> {
    let mut init = Vec::new();
    if server.read_only {
        init.extend(read_only_hold(engine));
    }
    if let Some(timeout) = timeout_statement(server.statement_timeout, engine, version) {
        init.push(timeout);
    }
    init
}

/// The statement that holds a session to reads, in the spelling
/// [`Connection::set_read_only`](super::Connection::set_read_only) sends.
fn read_only_hold(engine: Engine) -> Option<String> {
    super::read_only_statement(engine, true).map(str::to_string)
}

/// Another session at the server `dial` names, as the one a profile keeps.
fn connect(
    server: &ServerConfig,
    engine: Engine,
    dial: Option<SocketAddr>,
) -> Result<Conn, DbError> {
    let (mut connection, _) = open(server, engine, dial, false, |dial| {
        session_options(server, engine, dial)
    })?;
    set_statement_timeout(&mut connection, server, engine)?;
    set_time_zone(&mut connection, server, engine)?;
    Ok(connection)
}

/// The profile's statement timeout on a session `open` just made, when the
/// server's handshake version supports the session variable. Applied after
/// `open` rather than in the driver's `init` because the version is not known
/// until the handshake completes.
fn set_statement_timeout(
    connection: &mut Conn,
    server: &ServerConfig,
    engine: Engine,
) -> Result<(), DbError> {
    match timeout_statement(
        server.statement_timeout,
        engine,
        connection.server_version(),
    ) {
        Some(statement) => replay(connection, &[statement]),
        None => Ok(()),
    }
}

/// The profile's session time zone on a session `open` just made. Never in
/// `init`: the zone is user-typed text the server may refuse when its tz
/// tables are not loaded, and a failing init is retried without TLS under
/// `sslmode=prefer`, the hazard [`replay`]'s comment names. Before the
/// callers' script replay, so a zone the script sets wins.
fn set_time_zone(
    connection: &mut Conn,
    server: &ServerConfig,
    engine: Engine,
) -> Result<(), DbError> {
    match server
        .time_zone
        .as_deref()
        .and_then(|zone| super::time_zone_statement(engine, zone))
    {
        Some(statement) => replay(connection, &[statement]),
        None => Ok(()),
    }
}

fn session_options(server: &ServerConfig, engine: Engine, dial: Option<SocketAddr>) -> OptsBuilder {
    match server.read_only.then(|| read_only_hold(engine)).flatten() {
        Some(hold) => base_options(server, dial).init(vec![hold]),
        None => base_options(server, dial),
    }
}

/// Where a session's every socket goes: through its tunnel, which may have
/// closed, or else to the address it reached, or else to its host by name.
fn dialled(
    tunnel: Option<&Tunnel>,
    address: Option<SocketAddr>,
) -> Result<Option<SocketAddr>, DbError> {
    tunnel.map_or(Ok(address), |tunnel| tunnel.dial().map(Some))
}

/// The throwaway connection a cancel opens: the same fields, but bounded end
/// to end. It runs no timeout statement it has no use for, only the read-only
/// hold when the config carries one -- `KILL QUERY` and the `PROCESSLIST` read
/// both run in a read-only session.
fn cancel_options(server: &ServerConfig, engine: Engine, dial: Option<SocketAddr>) -> OptsBuilder {
    let timeout = Some(Duration::from_secs(CANCEL_TIMEOUT_SECONDS));
    let options = base_options(server, dial)
        .read_timeout(timeout)
        .write_timeout(timeout);
    match server.read_only.then(|| read_only_hold(engine)).flatten() {
        Some(hold) => options.init(vec![hold]),
        None => options,
    }
}

/// A live connection. Cloneable so a background task can take one without
/// borrowing the view.
///
/// ponytail: one mutex per connection, so queries on a profile serialise. A
/// profile runs one query at a time by design; revisit only if concurrent
/// statements per connection become a feature.
#[derive(Clone)]
pub struct Connection {
    connection: Arc<Mutex<Conn>>,
    /// Read in `open`, off the connection, before it goes behind the mutex —
    /// see [`super::Connection::cancel`]. The crate offers no cancel API at
    /// all, so stopping a statement means telling the server to over a second
    /// socket, and the server knows this session by its number.
    connection_id: u32,
    /// The credentials that second socket is opened with, resolved, which the
    /// config a profile holds above is not. Keeping the password here changes
    /// nothing materially — the driver is holding the same one in the live
    /// connection's own options, in this process — and it is kept here rather
    /// than asked for from above because nothing above `src/db/` may learn that
    /// MySQL is the engine needing a second socket (AGENTS.md, hard rule 4).
    server: ServerConfig,
    /// MySQL or MariaDB, which differ in how a statement timeout is spelled.
    engine: Engine,
    /// What the cancel socket dials too, and held so ssh runs as long as any
    /// clone does.
    tunnel: Option<Arc<Tunnel>>,
    /// The address this session reached in its host's place, where the
    /// name's first address was not there. Every socket opened beside it
    /// dials the same one: a `KILL QUERY` names a session by a number only
    /// its own server knows, and another server would stop someone else's.
    address: Option<SocketAddr>,
    /// A second session, for stopping a statement at the row limit while
    /// this one is busy reading its rows. Opened the first time it is needed
    /// and kept, so a run does not pay for a connect.
    side: Arc<Mutex<Option<Conn>>>,
    /// A Cancel for this session's schema graph read ([`Self::schema_graph`]).
    graph: GraphCancel,
    /// Whether `information_schema.STATISTICS` has an `EXPRESSION` column,
    /// asked once per session: Structure would otherwise pay a round trip for
    /// it on every open.
    statistics_expression: Arc<OnceLock<bool>>,
    /// Whether `information_schema.COLUMNS` has a `GENERATION_EXPRESSION`
    /// column, asked once per session as the one above is.
    columns_generation: Arc<OnceLock<bool>>,
    /// The statements the profile's gated startup script came to, replayed by
    /// [`Self::alongside`] and [`Self::on_database`] on every session opened
    /// for the user. Empty until [`Self::with_startup`] sets it.
    startup: Arc<[String]>,
    /// Whether the profile holds this connection to reads
    /// ([`super::Connection::set_read_only`]): every session opened for the
    /// user, and one reset, takes the hold before the startup script runs,
    /// so the script never runs unheld.
    held: Arc<AtomicBool>,
    /// MySQL before 8.0, which keeps no data dictionary: `information_schema`
    /// opens a table's definition file for its type, so the catalog reads the
    /// relations of the connection's own database alone and lists the rest
    /// unread ([`super::Catalog::unread`]). MariaDB is never: its catalog read
    /// is left as it was.
    lists_lazily: bool,
    /// Server version from the handshake, kept so metadata strategy decisions
    /// (`uses_show_metadata`) need no lock.
    server_version: (u16, u16, u16),
    /// Cached `SHOW ENGINES` map (lowercased engine name -> transactional),
    /// populated on first lookup on MySQL 5.x.
    engines: Arc<OnceLock<HashMap<String, bool>>>,
    /// Connection id of an in-flight `sizes_session` so [`Self::cancel`] can
    /// `KILL QUERY` it too.
    sizes_cancel: Arc<Mutex<Option<u32>>>,
    /// Whether the session's account holds `SUPER` or `ALL PRIVILEGES`.
    elevated: Arc<AtomicBool>,
    /// Client-side wall-clock timeout when a statement timeout is configured
    /// on a server too old to support `max_execution_time` / `max_statement_time`.
    /// Fires [`Self::cancel`] (`KILL QUERY`) on expiry.
    client_timeout: Option<Duration>,
}

/// The profile's startup statements on `connection`, in the order written.
/// Ordinary statements after the connect and never the driver's `init`: a
/// failing `init` is retried without TLS under `sslmode=prefer`, and the
/// script is the user's text, which has no business causing that.
fn replay(connection: &mut Conn, startup: &[String]) -> Result<(), DbError> {
    startup
        .iter()
        .try_for_each(|statement| connection.query_drop(statement))
        .map_err(|error| query_error(&error))
}

impl Connection {
    pub fn open(server: &ServerConfig, engine: Engine) -> Result<Self, DbError> {
        // Before the tunnel, which may have cost a hardware-key touch.
        if server.has_tunnel() && server.sslmode == SslMode::VerifyFull {
            return Err(unverifiable_through_a_tunnel(server, engine));
        }
        tunnelled(server, DEFAULT_PORT, |tunnel| {
            let dial = tunnel.as_deref().map(Tunnel::dial).transpose()?;
            let (mut connection, address) = open(server, engine, dial, true, |dial| {
                session_options(server, engine, dial)
            })?;
            set_statement_timeout(&mut connection, server, engine)?;
            set_time_zone(&mut connection, server, engine)?;
            let version = connection.server_version();
            let lists_lazily = lists_lazily(engine, version);
            let client_timeout = (server.statement_timeout > 0
                && !supports_statement_timeout(engine, version))
            .then(|| Duration::from_secs(u64::from(server.statement_timeout)));
            Ok(Self {
                lists_lazily,
                server_version: version,
                engines: Arc::default(),
                sizes_cancel: Arc::default(),
                elevated: Arc::default(),
                client_timeout,
                connection_id: connection.connection_id(),
                server: server.clone(),
                engine,
                connection: Arc::new(Mutex::new(connection)),
                tunnel,
                address,
                side: Arc::default(),
                graph: GraphCancel::default(),
                statistics_expression: Arc::default(),
                columns_generation: Arc::default(),
                startup: Arc::default(),
                held: Arc::default(),
            })
        })
    }

    /// Runs `statements` now on this session and keeps them for every session
    /// opened beside it. The first error stops the rest. Cancel and `KILL`
    /// sessions never run them.
    pub fn with_startup(mut self, statements: Vec<String>) -> Result<Self, DbError> {
        replay(
            &mut *self.connection.lock().map_err(|_| DbError {
                message: "The connection is unavailable after an earlier internal failure.".into(),
                position: None,
            })?,
            &statements,
        )?;
        self.startup = statements.into();
        Ok(self)
    }

    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// What [`super::Connection::set_read_only`] just set on this session,
    /// for the sessions opened or reset from here on to take too.
    pub(super) fn remember_hold(&self, read_only: bool) {
        self.held.store(read_only, Ordering::SeqCst);
    }

    /// The Read-only hold, where the profile has one, then the startup
    /// script, on a session just opened for the user: the hold first, so
    /// nothing in the script runs unheld.
    fn hold_and_replay(&self, connection: &mut Conn) -> Result<(), DbError> {
        if self.held.load(Ordering::SeqCst)
            && let Some(hold) = super::read_only_statement(self.engine, true)
        {
            replay(connection, &[hold.to_string()])?;
        }
        replay(connection, &self.startup)
    }

    /// `COM_RESET_CONNECTION`, which runs the driver's `init` again and drops
    /// every other setting, and then the rest of what a session opened for
    /// the user starts with: the time zone, the hold and the script.
    ///
    /// A session that fails any of it is killed, not kept: it has lost the
    /// profile's settings, the Read-only hold among them, and the next
    /// statement would run without them. Killed, it finds the session lost
    /// and the profile reconnects with all of them.
    fn reset_session(&self, connection: &mut Conn) -> Result<(), DbError> {
        let reset = connection
            .reset()
            .map_err(|error| query_error(&error))
            .and_then(|()| set_statement_timeout(connection, &self.server, self.engine))
            .and_then(|()| set_time_zone(connection, &self.server, self.engine))
            .and_then(|()| self.hold_and_replay(connection));
        if reset.is_err() {
            let id = connection.connection_id();
            let _ = connection.query_drop(format!("KILL CONNECTION {id}"));
        }
        reset
    }

    /// A second session, for a statement to run on beside this one's; see
    /// [`super::Connection::query_alongside`]. It shares the side session.
    pub fn alongside(&self) -> Result<Self, DbError> {
        let mut connection = connect(&self.server, self.engine, self.dial()?)?;
        self.hold_and_replay(&mut connection)?;
        Ok(Self {
            connection_id: connection.connection_id(),
            connection: Arc::new(Mutex::new(connection)),
            graph: GraphCancel::default(),
            statistics_expression: Arc::default(),
            sizes_cancel: Arc::default(),
            columns_generation: Arc::default(),
            ..self.clone()
        })
    }

    /// A session on `database`, for the (connection, database) pair: a new
    /// connection from this one's live server config -- its resolved password
    /// and its tunnel -- with the database replaced, selected by the driver's
    /// own handshake and not a `USE` statement. It shares no mutable state
    /// with this connection: `alongside` shares the `side` session a cancel
    /// reads through, and this has one of its own. It carries no read-only
    /// hold of its own; the caller applies it.
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        let server = ServerConfig {
            database: database.to_string(),
            ..self.server.clone()
        };
        let mut connection = connect(&server, self.engine, self.dial()?)?;
        self.hold_and_replay(&mut connection)?;
        Ok(Self {
            connection_id: connection.connection_id(),
            server,
            connection: Arc::new(Mutex::new(connection)),
            side: Arc::default(),
            // Its own, as the caller holds it on its own.
            held: Arc::new(AtomicBool::new(self.held.load(Ordering::SeqCst))),
            // Its own: a Cancel on this session would otherwise drop the next
            // statement of a diagram read on the first.
            graph: GraphCancel::default(),
            statistics_expression: Arc::default(),
            sizes_cancel: Arc::default(),
            columns_generation: Arc::default(),
            ..self.clone()
        })
    }

    /// A round trip, unlike Postgres's check: the driver keeps no closed flag.
    /// `COM_PING` is answered inside a failed transaction too, so a statement
    /// that merely errored is not mistaken for a dropped session.
    pub fn is_lost(&self) -> bool {
        self.connection
            .lock()
            .map_or(true, |mut connection| connection.ping().is_err())
    }

    pub fn probe_elevated_privileges(&self) {
        let grants: Vec<String> = self
            .internal_query("SHOW GRANTS FOR CURRENT_USER()")
            .ok()
            .map(|result| {
                result
                    .rows
                    .iter()
                    .filter_map(|row| row.get(0).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let refs: Vec<&str> = grants.iter().map(String::as_str).collect();
        self.elevated
            .store(grants_have_elevated_privileges(&refs), Ordering::SeqCst);
    }

    pub fn elevated_privileges(&self) -> bool {
        self.elevated.load(Ordering::SeqCst)
    }

    /// One `COM_PING` on the session. A statement holding the connection is
    /// the session in use, so the ping is skipped, never queued behind it; a
    /// poisoned lock is a session every later statement would fail on, as
    /// [`Connection::is_lost`] counts it. One with no answer within
    /// [`super::PING_WITHIN`] takes the session with it (`bounded`); on
    /// Windows the driver exposes no socket to bound, so it waits.
    pub fn ping(&self) -> Result<(), DbError> {
        let mut connection = match self.connection.try_lock() {
            Ok(connection) => connection,
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Poisoned(_)) => {
                return Err(DbError {
                    message: "The connection is closed.".into(),
                    position: None,
                });
            }
        };
        #[cfg(unix)]
        let pinged = bounded(&mut *connection, super::PING_WITHIN, Conn::ping);
        #[cfg(not(unix))]
        let pinged = connection.ping();
        pinged.map_err(|error| query_error(&error))
    }

    fn dial(&self) -> Result<Option<SocketAddr>, DbError> {
        dialled(self.tunnel.as_deref(), self.address)
    }

    /// `KILL QUERY` over a connection of its own, because the connection being
    /// stopped is busy holding the mutex. It ends the statement and not the
    /// session, so the user's transaction and temporary tables survive it.
    ///
    /// Opening a whole connection to send one statement is what a driver with
    /// no cancel API costs; there is no cheaper channel to the server. This one
    /// carries its own read/write timeout, unlike the query connection: bounding
    /// it abandons nothing, since the statement it failed to kill runs on
    /// regardless of whether this socket is still open. Leaving it unbounded
    /// only trades that for a background thread hung forever with no report.
    pub fn cancel(&self) -> Result<(), DbError> {
        self.graph.ask();
        let server = &self.server;
        let dial = self.dial()?;
        let (mut connection, _) = open(server, self.engine, dial, false, |dial| {
            cancel_options(server, self.engine, dial)
        })?;
        let side_id = self.sizes_cancel.lock().ok().and_then(|slot| *slot);
        let main = connection
            .query_drop(format!("KILL QUERY {}", self.connection_id))
            .map_err(|error| DbError {
                message: format!("Could not ask the server to cancel: {error}"),
                position: None,
            });
        if let Some(side_id) = side_id {
            let _ = connection.query_drop(format!("KILL QUERY {side_id}"));
        }
        main
    }

    /// Arms the client-side statement timeout, when the server lacks the
    /// timeout variable, until the returned [`Deadline`] is dropped. Fires
    /// [`Self::cancel`] (`KILL QUERY`) on expiry, matching SQLite's timer.
    /// Dropped while the statement still holds the session.
    fn deadline(&self) -> Option<Deadline> {
        let limit = self.client_timeout?;
        let connection = self.clone();
        Some(Deadline::arm(limit, move || {
            let _ = connection.cancel();
        }))
    }

    /// Run one statement verbatim, keeping what `fetch` asks for of its rows;
    /// see [`super::Connection::query`].
    ///
    /// The SQL is never rewritten — no limit injected, no reformatting. The
    /// rows are read off the socket as they come, so one past the limit is
    /// dropped as soon as it is counted.
    pub fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.run(sql, true, fetch, false)
    }

    /// [`Self::query`] for a tab bound to this session's database, which is
    /// the one it was opened on ([`Self::on_database`]): the session is put
    /// back on it, by the driver's own call and not a `USE`, before the
    /// statement and under the lock that runs it. A `USE` of the user's, in
    /// this tab or another bound to the same database, may have moved it
    /// since, and applying and running as two acquisitions would let a run
    /// land in the other's database.
    pub fn query_bound(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.run(sql, true, fetch, true)
    }

    /// Applies `steps` as one verified sequence on this session, under one
    /// acquisition of its lock, so no other tab's statement runs between the
    /// re-reads and the writes: see [`super::run_verified`]. Every statement
    /// goes through [`Self::ran`], so none takes the lock again.
    ///
    /// An `UPDATE`'s count is the rows it matched ([`matched_count`]): the
    /// server's own count is the rows it changed, and a row already holding the
    /// value would count none. An `INSERT`'s and a `DELETE`'s is the count as
    /// reported.
    ///
    /// `bound` puts the session back on its own database first, under the same
    /// lock, as [`Self::query_bound`] does.
    pub fn apply_verified(
        &self,
        steps: &[VerifiedStep],
        proceed: &dyn Fn() -> bool,
        bound: bool,
    ) -> ApplyOutcome {
        let failed = |error| ApplyOutcome::Failed {
            stage: ApplyStage::Begin,
            error,
        };
        let mut connection = match self.connection.lock() {
            Ok(connection) => connection,
            Err(_) => {
                return failed(plain_error(
                    "The connection is unavailable after an earlier internal failure.".into(),
                ));
            }
        };
        // Registers the run, so a Cancel finds the session, and checks for one
        // that came first, as `run` does before it touches the session.
        if !proceed() {
            return failed(plain_error("Cancelled before it was sent.".into()));
        }
        let _deadline = self.deadline();
        if bound && let Err(error) = connection.select_db(&self.server.database) {
            return failed(super::unplaced(query_error(&error)));
        }
        // Asked of the held connection when a statement fails, and read by the
        // lost test, which cannot take the lock `send` holds: only an error at
        // `COMMIT` with the session gone, or the `COMMIT` interrupted, is an
        // outcome nobody can know.
        let gone = std::cell::Cell::new(false);
        let mut send = |sql: &str, sending: Sending| {
            if sending == Sending::Open {
                return open_verified(self, &mut connection, sql, steps);
            }
            // A Cancel's `KILL QUERY` that lands on the `COMMIT` answers 1317
            // on a live session, while InnoDB may have committed already: as
            // unknown as a `COMMIT` whose session went.
            // A session whose `ROLLBACK` failed is gone, which ended the
            // transaction, or is reset, which ends it and the session's state.
            if sending == Sending::Abandon {
                if connection.ping().is_err() || connection.query_drop(sql).is_ok() {
                    return Ok(QueryResult::default());
                }
                return self
                    .reset_session(&mut connection)
                    .map(|()| QueryResult::default());
            }
            if sending == Sending::Bracket && sql == "COMMIT" {
                return match connection.query_drop(sql) {
                    Ok(()) => Ok(QueryResult::default()),
                    Err(error) => {
                        let interrupted = interrupted(&error);
                        // A kill that came before the `COMMIT` ran leaves the
                        // apply's transaction open on the live session, its
                        // writes for the user's next `COMMIT` to land. Whether
                        // it landed stays unknown; what it left open does not
                        // stay.
                        if interrupted && connection.query_drop("ROLLBACK").is_err() {
                            let _ = self.reset_session(&mut connection);
                        }
                        gone.set(interrupted || connection.ping().is_err());
                        Err(query_error(&error))
                    }
                };
            }
            let update = sending == Sending::Write(StepKind::Update);
            let result = self
                .ran(&mut connection, sql, false, Fetch::default(), update)
                .map(|(result, _)| result);
            if result.is_err() {
                gone.set(connection.ping().is_err());
            }
            result
        };
        super::run_verified(self.engine, steps, &mut send, proceed, &|_| false, &|_| {
            gone.get()
        })
    }

    /// dbdelve's own SQL. Its rows are never editable, so it does not pay for the
    /// round trip that reads a primary key.
    pub(super) fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        self.run(sql, false, Fetch::default(), false)
    }

    fn internal_query_cancellable(
        &self,
        sql: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<QueryResult, DbError> {
        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        self.run(sql, false, Fetch::default(), false)
    }

    /// Cached `SHOW ENGINES` map (lowercased engine name -> transactional).
    fn storage_engines(
        &self,
        cancel: Option<&CancelToken>,
    ) -> Result<&HashMap<String, bool>, DbError> {
        if let Some(known) = self.engines.get() {
            return Ok(known);
        }
        let result = self.internal_query_cancellable("SHOW ENGINES", cancel)?;
        let map = assemble_show_engines(&result);
        let _ = self.engines.set(map);
        Ok(self.engines.get().expect("just set"))
    }

    /// Returns the table's storage engine on MySQL 5.x (None for a view or missing
    /// table) and whether it is untransactional, using `SHOW TABLE STATUS` +
    /// cached `SHOW ENGINES` without touching `information_schema.TABLES`.
    fn show_table_engine(
        &self,
        schema: &str,
        relation: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<(Option<String>, Option<String>), DbError> {
        let status = self
            .internal_query_cancellable(&show_table_status_sql(schema, Some(relation)), cancel)?;
        let Some(engine_name) = assemble_show_table_status_engine(&status) else {
            return Ok((None, None));
        };
        let engines = self.storage_engines(cancel)?;
        let transactional = engines
            .get(&engine_name.to_ascii_lowercase())
            .copied()
            .unwrap_or(false);
        let reason = (!transactional).then(|| untransactional(&engine_name));
        Ok((Some(engine_name), reason))
    }

    /// Whether the server refuses `probe` for want of a privilege
    /// ([`super::mysql_roles::DENIED_CODES`]), which is an answer, where any
    /// other failure is an error. The code is on the driver's error alone,
    /// so this does not go through [`Self::internal_query`].
    pub(super) fn refuses(&self, probe: &str) -> Result<bool, DbError> {
        let mut connection = self.connection.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        match connection.query_drop(probe) {
            Ok(()) => Ok(false),
            Err(::mysql::Error::MySqlError(error))
                if super::mysql_roles::DENIED_CODES.contains(&error.code) =>
            {
                Ok(true)
            }
            Err(error) => Err(query_error(&error)),
        }
    }

    /// The server's version as its handshake gave it.
    pub(super) fn server_version(&self) -> Result<(u16, u16, u16), DbError> {
        let connection = self.connection.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        Ok(connection.server_version())
    }

    /// `ask` on the side session, opened if there is none. A failure is taken
    /// for a session that has gone stale while it sat idle, and asked once
    /// more on a fresh one.
    fn aside<T>(&self, mut ask: impl FnMut(&mut Conn) -> Result<T, ::mysql::Error>) -> Option<T> {
        let mut side = self.side.lock().ok()?;
        for _ in 0..2 {
            if side.is_none() {
                let dial = self.dial().ok()?;
                *side = open(&self.server, self.engine, dial, false, |dial| {
                    cancel_options(&self.server, self.engine, dial)
                })
                .map(|(connection, _)| connection)
                .ok();
            }
            match ask(side.as_mut()?) {
                Ok(answer) => return Some(answer),
                Err(_) => *side = None,
            }
        }
        None
    }

    /// Stop the statement in flight now that it has passed the row limit:
    /// `true` when a `KILL QUERY` went out.
    ///
    /// Safe wherever the statement only reads, unlike on Postgres: a killed
    /// statement is rolled back alone and the transaction around it stays
    /// open, so a `SELECT` inside the user's own `BEGIN` can be stopped too.
    /// Only while the session is still executing it: one that has already
    /// finished, its rows waiting in the socket, has nothing to stop, and a
    /// kill sent to an idle session is one this check exists not to send.
    fn stop_at_limit(&self) -> bool {
        let id = self.connection_id;
        self.aside(|side| {
            let running: Option<u32> = side.query_first(format!(
                "SELECT ID FROM information_schema.PROCESSLIST
                 WHERE ID = {id} AND COMMAND = 'Query'"
            ))?;
            if running.is_none() {
                return Ok(false);
            }
            side.query_drop(format!("KILL QUERY {id}"))?;
            Ok(true)
        }) == Some(true)
    }

    /// `bound` puts the session back on its own database first.
    fn run(
        &self,
        sql: &str,
        editable: bool,
        fetch: Fetch,
        bound: bool,
    ) -> Result<QueryResult, DbError> {
        let mut connection = self.connection.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        let held = fetch.hold()?;
        if bound {
            connection
                .select_db(&self.server.database)
                .map_err(|error| super::unplaced(query_error(&error)))?;
        }

        let skip_edit = fetch.skip_edit_target;
        let _deadline = self.deadline();
        let (mut result, probed) = match self.ran(&mut connection, sql, editable, fetch, false) {
            Ok(ran) => ran,
            Err(error) => return Err(rolled_back(&mut connection, sql, error)),
        };

        // The connection mutex is not reentrant and `edit_target` runs a catalog
        // query through it, so the lock has to go before the question is asked.
        drop(_deadline);
        drop(held);
        drop(connection);
        if editable && !skip_edit {
            (result.edit, result.read_only_reason) = self.edit_target(sql, &probed);
        }

        Ok(result)
    }

    /// The part of [`Self::run`] that works under the held connection, for the
    /// verified apply, which holds it across several statements and so cannot
    /// take its lock again. The lock, the binding and the question of which
    /// table the columns belong to stay with the callers.
    ///
    /// `update` reads the count as the rows the statement *matched*
    /// ([`matched_count`]) and not the ones it changed, for an `UPDATE` step.
    fn ran(
        &self,
        connection: &mut Conn,
        sql: &str,
        editable: bool,
        fetch: Fetch,
        update: bool,
    ) -> Result<(QueryResult, Vec<ProbedColumn>), DbError> {
        let mut result = QueryResult::default();
        let mut rest = Vec::new();
        let mut omitted_sets = 0;
        let mut probed = Vec::new();
        let procedure = editable
            && crate::sql::bare_words(self.engine, sql)
                .and_then(|words| words.into_iter().next())
                .is_some_and(|word| word.eq_ignore_ascii_case("CALL"));
        // How long the kept rows took, once there were as many as the limit.
        let mut filled = None;
        let mut past_limit = false;
        // What the sets before the last one raised, which `SHOW WARNINGS` no
        // longer lists. A set that returned rows is not counted: the driver
        // has moved past its count by the time its rows are read.
        let mut warned = 0u16;
        let mut earlier = 0u32;

        let mut submit = || -> Result<(), DbError> {
            // Timed from here, not from the call: one connection serialises a
            // profile's queries, and time spent waiting behind the catalog load
            // is not time the server spent on this statement.
            let started = Instant::now();
            let mut builder = RowBuilder::default();
            let mut sets = connection
                .query_iter(sql)
                .map_err(|error| first_failed(self.engine, sql, &error))?;

            while let Some(mut set) = sets.iter() {
                earlier += u32::from(warned);
                warned = 0;
                // No columns is a command rather than a query, and only a
                // command has rows to have affected.
                if set.columns().as_ref().is_empty() {
                    // Read first: draining the set moves the driver past its
                    // OK packet, after which the count reads as zero and the
                    // info as empty.
                    // CALL's final OK packet completes the submission. Its
                    // count does not belong to any of the result sets.
                    if !procedure || result.columns.is_empty() {
                        let affected = set.affected_rows();
                        result.rows_affected = match update {
                            true => matched_count(affected, &set.info_str()),
                            false => Some(affected),
                        };
                    }
                    warned = set.warnings();
                    for row in &mut set {
                        row.map_err(|error| query_error(&error))?;
                    }
                    continue;
                }

                // Drain the remaining sets without keeping their rows. A
                // procedure can still write or fail after returning a set.
                if procedure && rest.len() == RESULT_GRID_LIMIT - 1 {
                    omitted_sets += 1;
                    for row in &mut set {
                        row.map_err(|error| query_error(&error))?;
                    }
                    continue;
                }

                // The description borrows the set and iterating it needs the
                // set mutably, so everything it says is taken first.
                let described: Vec<ProbedColumn> = set
                    .columns()
                    .as_ref()
                    .iter()
                    .map(ProbedColumn::describe)
                    .collect();
                let columns: Vec<Column> = described
                    .iter()
                    .map(|column| Column {
                        name: column.name.clone(),
                        data_type: Some(column.type_name.clone()),
                    })
                    .collect();

                // A CALL feeds its first set to the grid and holds the others
                // for the result picker. Beginning the feed again would clear
                // any first-set rows the grid had not taken yet.
                let first = result.columns.is_empty();
                let feed = fetch.feed.filter(|_| !procedure || first);
                if let Some(feed) = feed {
                    feed.begin(columns.clone());
                }
                let mut rows = Vec::new();
                let mut bytes = 0;
                // This set's rows, kept or not, and kept: a fed row is not in
                // `rows` to be counted.
                let (mut returned, mut kept) = (0, 0);
                let mut stopping = false;
                let mut stopped = None;
                filled = None;
                for row in &mut set {
                    let row = match row {
                        Ok(row) => row,
                        Err(error) if stopping && interrupted(&error) => {
                            stopped = Some(Stopped::AtLimit);
                            break;
                        }
                        Err(error) => return Err(query_error(&error)),
                    };
                    returned += 1;
                    if fetch.full(kept, bytes, columns.len()) {
                        if fetch.reads_only && !procedure && !stopping && returned == kept + 1 {
                            stopping = self.stop_at_limit();
                        }
                        continue;
                    }
                    kept += 1;
                    if fetch.limit == Some(kept) {
                        filled = Some(started.elapsed());
                        if let Some(feed) = feed {
                            feed.fill();
                        }
                    }
                    for (index, column) in described.iter().enumerate() {
                        let value = row.as_ref(index).unwrap_or(&Value::NULL);
                        let cell = render(value, column.binary, &columns, index, returned)?;
                        builder.push(cell.as_deref());
                    }
                    let cells = builder.finish()?;
                    bytes += cells.text_len();
                    match feed {
                        Some(feed) => feed.push(cells),
                        None => rows.push(cells),
                    }
                }

                // A query's count is the rows it returned, which is what
                // Postgres reports for a select too. `affected_rows` is zero for
                // one, and zero would read as a result set that came back empty.
                let set = QueryResult {
                    columns,
                    rows,
                    bytes,
                    rows_affected: Some(returned as u64),
                    capped_from: (stopped.is_none() && returned > kept).then_some(returned),
                    stopped,
                    ..QueryResult::default()
                };
                past_limit = returned > kept || stopped.is_some();
                if procedure && !first {
                    rest.push(set);
                } else {
                    result = set;
                    if !procedure {
                        probed = described;
                    }
                }
                if stopped.is_some() {
                    break;
                }
            }
            // Timed to the last kept row when rows past the limit came after
            // it: stopping or draining the statement is not the wait for these.
            result.elapsed = match filled {
                Some(filled) if past_limit => filled,
                _ => started.elapsed(),
            };
            drop(sets);
            if editable {
                if earlier > 0 {
                    result.messages.push(format!(
                        "An earlier statement raised {earlier} warning{}, which the server no longer lists.",
                        if earlier == 1 { "" } else { "s" }
                    ));
                }
                if connection.warnings() > 0 {
                    result.messages.extend(warnings(connection));
                }
            }
            Ok(())
        };

        submit()?;
        for set in &mut rest {
            set.elapsed = result.elapsed;
        }
        result.rest = rest;
        if omitted_sets > 0 {
            result.note_result_set_limit(omitted_sets);
        }
        Ok((result, probed))
    }

    /// Which table these columns can be written back to, if any, and when the
    /// answer is no for a reason the user can act on, that reason.
    ///
    /// Every step is allowed to answer "no": a join, a computed column, a key
    /// the select omitted. A failure answers "no" too — this runs after the
    /// user's statement already succeeded, and a catalog query that was refused
    /// must not turn that success into an error.
    fn edit_target(
        &self,
        sql: &str,
        probed: &[ProbedColumn],
    ) -> (Option<EditTarget>, Option<String>) {
        let Some((schema, table)) = sole_table(probed) else {
            return (None, None);
        };
        if uses_show_metadata(self.engine, self.server_version) {
            let Ok((engine_name, reason)) = self.show_table_engine(&schema, &table, None) else {
                return (None, None);
            };
            if let Some(reason) = reason {
                return (None, Some(reason));
            }
            let indexes = match self.internal_query(&show_index_sql(&schema, &table)) {
                Ok(indexes) => indexes,
                Err(error) if is_not_base_table_error(&error) => QueryResult::default(),
                Err(_) => return (None, None),
            };
            let key = assemble_show_primary_key(&indexes);
            if !key.is_empty() {
                return (resolve_edit_target(probed, &schema, &table, &key), None);
            }
            // A view has no storage engine and no base-table row to match.
            if engine_name.is_none() {
                return (None, None);
            }
            if let Err(why) = crate::sql::table_read_or_why(self.engine, sql) {
                return (None, Some(why.reason().into()));
            }
            let Ok(columns_result) = self.internal_query(&show_columns_sql(&schema, &table)) else {
                return (None, None);
            };
            let Ok(tz) =
                self.internal_query("SELECT @@session.time_zone AS s, @@system_time_zone AS sys")
            else {
                return (None, None);
            };
            let session_tz = tz
                .rows
                .first()
                .and_then(|row| row.get(0))
                .unwrap_or_default();
            let system_tz = tz
                .rows
                .first()
                .and_then(|row| row.get(1))
                .unwrap_or_default();
            return match show_table_columns(&columns_result, session_tz, system_tz) {
                Some(columns) => resolve_keyless_target(probed, &schema, &table, &columns),
                None => (None, None),
            };
        }
        // An apply is verified inside a transaction, and its `ROLLBACK` is what
        // undoes a write that drifted, counted wrong or failed part way. On an
        // engine with none, that write stays and a kept draft sends it again.
        //
        // ponytail: one catalog round trip per result set, no cache. A map from
        // table to key held on the connection is the upgrade path if the trip
        // shows up in query timings.
        let Ok(found) = self.internal_query(&structure_sql(PRIMARY_KEY_SQL, &schema, &table))
        else {
            return (None, None);
        };
        if let Some(reason) = untransactional_reason(&found) {
            return (None, Some(reason));
        }
        let key = primary_key_columns(&found);
        if !key.is_empty() {
            return (resolve_edit_target(probed, &schema, &table, &key), None);
        }
        // No primary key: the table's rows are named by every column, which
        // takes the columns' types.
        // Provenance names a column's table, never which instance of it: the
        // two sides of a self-join each read `t`, and every-column matching
        // would then name a row that is neither. Only a plain read of one
        // table is edited by its values.
        if let Err(why) = crate::sql::table_read_or_why(self.engine, sql) {
            return (None, Some(why.reason().into()));
        }
        let Ok(catalog) = self.internal_query(&structure_sql(
            &edit_columns_sql(self.engine),
            &schema,
            &table,
        )) else {
            return (None, None);
        };
        match table_columns(&catalog) {
            Some(columns) => resolve_keyless_target(probed, &schema, &table, &columns),
            None => (None, None),
        }
    }

    pub fn databases(&self) -> Result<super::Databases, DbError> {
        assemble_databases(&self.internal_query(DATABASES_SQL)?)
    }

    pub fn databases_cancellable(&self, cancel: &CancelToken) -> Result<super::Databases, DbError> {
        assemble_databases(&self.internal_query_cancellable(DATABASES_SQL, Some(cancel))?)
    }

    /// The databases the catalog draws, the server's own left out: what the
    /// unfiltered tree shows, so a filtered catalog counts its hidden ones on
    /// the same basis and the filter picker lists exactly these.
    pub fn catalog_databases(&self) -> Result<super::Databases, DbError> {
        assemble_databases(&self.internal_query(&catalog_databases_sql())?)
    }

    /// The server's databases the filter matches, or `None` for a read that is
    /// not narrowed. Listed here, in the read's own closure, so the statement
    /// it feeds carries only names the server just gave. It lists on whichever
    /// connection it is called on: `routines` and `sequences` call it on the
    /// user's connection, where they read, and `sizes` on its side session.
    /// Those callers use only the names, never the hidden count, so the full
    /// listing serves.
    fn matched(&self, shown: &Shown) -> Result<Option<(Vec<String>, usize)>, DbError> {
        if !shown.narrows_catalog() {
            return Ok(None);
        }
        Ok(shown.matched_databases(&self.databases()?, self.engine))
    }

    /// The listing is [`Self::catalog_databases`], so the `left_out` returned
    /// is on the unfiltered tree's basis.
    pub fn catalog(&self, shown: &Shown) -> Result<Catalog, DbError> {
        self.catalog_with(shown, None)
    }

    pub fn catalog_cancellable(
        &self,
        shown: &Shown,
        cancel: &CancelToken,
    ) -> Result<Catalog, DbError> {
        self.catalog_with(shown, Some(cancel))
    }

    fn catalog_with(
        &self,
        shown: &Shown,
        cancel: Option<&CancelToken>,
    ) -> Result<Catalog, DbError> {
        if self.lists_lazily {
            return self.catalog_lazily(shown, cancel);
        }
        let matched = if shown.narrows_catalog() {
            shown.matched_databases(
                &assemble_databases(
                    &self.internal_query_cancellable(&catalog_databases_sql(), cancel)?,
                )?,
                self.engine,
            )
        } else {
            None
        };
        let names = matched.as_ref().map(|(names, _)| names.as_slice());
        let left_out = matched.as_ref().map_or(0, |(_, left_out)| *left_out);
        if names.is_some_and(<[String]>::is_empty) {
            return Ok(Catalog {
                left_out,
                ..Catalog::default()
            });
        }
        let relations =
            self.internal_query_cancellable(&relations_sql(self.engine, names), cancel)?;
        let mut catalog = assemble_catalog(relations, QueryResult::default())?;
        let schemas = self
            .internal_query_cancellable(&SCHEMAS_SQL.replace("{system}", SYSTEM_SCHEMAS), cancel)?;
        add_schemas(
            &mut catalog.schemas,
            &column_of(&schemas, "schema_name")?,
            names,
        );
        catalog.left_out = left_out;
        Ok(catalog)
    }

    /// [`Self::catalog`] on a server before 8.0: every database the tree
    /// draws is listed, and the relations of the session's own alone are
    /// read. The rest are [`Catalog::unread`] until their rows are opened
    /// ([`Self::schema_relations`]).
    ///
    /// ponytail: an unread database offers nothing to completion, Go to Object
    /// or the table filter's list until its row is opened. The upgrade is
    /// reading the names alone of every database, which a server before 8.0
    /// can answer without opening a table, and the kinds as each is opened.
    fn catalog_lazily(
        &self,
        shown: &Shown,
        cancel: Option<&CancelToken>,
    ) -> Result<Catalog, DbError> {
        let listed = assemble_databases(
            &self.internal_query_cancellable(&catalog_databases_sql(), cancel)?,
        )?;
        let matched = shown.matched_databases(&listed, self.engine);
        let left_out = matched.as_ref().map_or(0, |(_, left_out)| *left_out);
        let names = matched.as_ref().map(|(names, _)| names.as_slice());
        let own = listed
            .current
            .as_ref()
            .filter(|name| names.is_none_or(|names| names.contains(name)));
        let mut catalog = match own {
            Some(own) => self.schema_relations_with(own, cancel)?,
            None => Catalog::default(),
        };
        let read = catalog.schemas.len();
        add_schemas(&mut catalog.schemas, &listed.names, names);
        for schema in &catalog.schemas[read..] {
            if Some(&schema.name) != own {
                catalog.unread.insert(schema.name.clone(), None);
            }
        }
        catalog.left_out = left_out;
        Ok(catalog)
    }

    /// The relations of `schema`, a server-listed name, alone.
    pub fn schema_relations(&self, schema: &str) -> Result<Catalog, DbError> {
        self.schema_relations_with(schema, None)
    }

    pub fn schema_relations_cancellable(
        &self,
        schema: &str,
        cancel: &CancelToken,
    ) -> Result<Catalog, DbError> {
        self.schema_relations_with(schema, Some(cancel))
    }

    fn schema_relations_with(
        &self,
        schema: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Catalog, DbError> {
        let query = schema_relations_query(self.engine, self.server_version, schema);
        let relations = self.internal_query_cancellable(&query, cancel)?;
        let mut catalog = if uses_show_metadata(self.engine, self.server_version) {
            assemble_show_tables(schema, &relations)
        } else {
            assemble_catalog(relations, QueryResult::default())?
        };
        if catalog.schemas.is_empty() {
            catalog.schemas.push(Schema {
                name: schema.to_string(),
                relations: Vec::new(),
                routines: Vec::new(),
                sequences: Vec::new(),
            });
        }
        Ok(catalog)
    }

    pub fn routines(&self, shown: &Shown) -> Result<Catalog, DbError> {
        self.routines_with(shown, None)
    }

    pub fn routines_cancellable(
        &self,
        shown: &Shown,
        cancel: &CancelToken,
    ) -> Result<Catalog, DbError> {
        self.routines_with(shown, Some(cancel))
    }

    fn routines_with(
        &self,
        shown: &Shown,
        cancel: Option<&CancelToken>,
    ) -> Result<Catalog, DbError> {
        let matched = self.matched(shown)?;
        let names = matched.as_ref().map(|(names, _)| names.as_slice());
        if names.is_some_and(<[String]>::is_empty) {
            return Ok(Catalog::default());
        }
        let routines =
            self.internal_query_cancellable(&routines_sql(self.engine, names), cancel)?;
        assemble_catalog(QueryResult::default(), routines)
    }

    /// MariaDB's only: MySQL has no sequences, and a MariaDB before 10.3 answers
    /// the filter with no rows, so there is no version probe.
    pub fn sequences(&self, shown: &Shown) -> Result<Catalog, DbError> {
        self.sequences_with(shown, None)
    }

    pub fn sequences_cancellable(
        &self,
        shown: &Shown,
        cancel: &CancelToken,
    ) -> Result<Catalog, DbError> {
        self.sequences_with(shown, Some(cancel))
    }

    fn sequences_with(
        &self,
        shown: &Shown,
        cancel: Option<&CancelToken>,
    ) -> Result<Catalog, DbError> {
        if self.engine != Engine::MariaDb {
            return Ok(Catalog::default());
        }
        let matched = self.matched(shown)?;
        let names = matched.as_ref().map(|(names, _)| names.as_slice());
        if names.is_some_and(<[String]>::is_empty) {
            return Ok(Catalog::default());
        }
        let sequences =
            self.internal_query_cancellable(&sequences_sql(self.engine, names), cancel)?;
        assemble_sequences(sequences)
    }

    /// MariaDB's `SHOW CREATE SEQUENCE`, whose second column is the statement,
    /// as [`Self::ddl`] reads `SHOW CREATE TABLE`'s. MySQL has no sequences.
    pub fn sequence_ddl(&self, schema: &str, name: &str) -> Result<String, DbError> {
        if self.engine != Engine::MariaDb {
            return Err(plain_error("MySQL has no sequences.".into()));
        }
        self.show_create("SEQUENCE", schema, name, 1, None)?
            .ok_or_else(|| no_definition(schema, name))
    }

    /// The whole read, the database listing a filter needs included, runs on a
    /// connection of its own, as [`Self::cancel`] does, so neither listing what
    /// to read nor opening every table for its statistics holds the mutex a
    /// user's query waits on. The side connection is dropped on return; a
    /// filter that matches nothing still opens it, to list there.
    pub fn sizes(&self, shown: &Shown) -> Result<Sizes, DbError> {
        let side = self.sizes_session()?;
        let _guard = self.track_sizes_cancel(side.connection_id);
        let matched = side.matched(shown)?;
        let names = matched.as_ref().map(|(names, _)| names.as_slice());
        if names.is_some_and(<[String]>::is_empty) {
            return Ok(Sizes::new());
        }
        assemble_sizes(side.internal_query(&sizes_sql(self.engine, names))?)
    }

    /// [`Self::sizes`] of the server-listed `schemas` alone, on the same
    /// connection of its own.
    pub fn sizes_of(&self, schemas: &[String]) -> Result<Sizes, DbError> {
        self.sizes_of_with(schemas, None)
    }

    pub fn sizes_of_cancellable(
        &self,
        schemas: &[String],
        cancel: &CancelToken,
    ) -> Result<Sizes, DbError> {
        self.sizes_of_with(schemas, Some(cancel))
    }

    fn sizes_of_with(
        &self,
        schemas: &[String],
        cancel: Option<&CancelToken>,
    ) -> Result<Sizes, DbError> {
        if schemas.is_empty() {
            return Ok(Sizes::new());
        }
        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        let side = self.sizes_session()?;
        let _guard = self.track_sizes_cancel(side.connection_id);
        if uses_show_metadata(self.engine, self.server_version) {
            let mut sizes = Sizes::new();
            for schema in schemas {
                let result =
                    side.internal_query_cancellable(&show_table_status_sql(schema, None), cancel)?;
                sizes.extend(assemble_show_table_status_sizes(schema, &result));
            }
            return Ok(sizes);
        }
        assemble_sizes(
            side.internal_query_cancellable(&sizes_sql(self.engine, Some(schemas)), cancel)?,
        )
    }

    fn track_sizes_cancel(&self, connection_id: u32) -> impl Drop + '_ {
        struct Guard<'a>(&'a Mutex<Option<u32>>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if let Ok(mut slot) = self.0.lock() {
                    *slot = None;
                }
            }
        }
        if let Ok(mut slot) = self.sizes_cancel.lock() {
            *slot = Some(connection_id);
        }
        Guard(&self.sizes_cancel)
    }

    /// The connection a sizes read runs on, dropped when it returns.
    fn sizes_session(&self) -> Result<Self, DbError> {
        let connection = connect(&self.server, self.engine, self.dial()?)?;
        Ok(Self {
            connection_id: connection.connection_id(),
            server: self.server.clone(),
            engine: self.engine,
            connection: Arc::new(Mutex::new(connection)),
            tunnel: self.tunnel.clone(),
            address: self.address,
            side: Arc::default(),
            graph: GraphCancel::default(),
            statistics_expression: Arc::default(),
            columns_generation: Arc::default(),
            // Reads of DBDelve's own, never a statement of the user's.
            startup: Arc::default(),
            held: self.held.clone(),
            lists_lazily: self.lists_lazily,
            server_version: self.server_version,
            engines: self.engines.clone(),
            sizes_cancel: Arc::default(),
            elevated: self.elevated.clone(),
            client_timeout: self.client_timeout,
        })
    }

    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        assemble_references(&self.internal_query(&structure_sql(
            REFERENCES_SQL,
            schema,
            relation,
        ))?)
    }

    pub fn references_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Vec<IncomingKey>, DbError> {
        assemble_references(&self.internal_query_cancellable(
            &structure_sql(REFERENCES_SQL, schema, relation),
            Some(cancel),
        )?)
    }

    fn statistics_has_expression(&self) -> bool {
        cached_probe(&self.statistics_expression, || {
            column_probe(self.internal_query(STATISTICS_COLUMNS_SQL), "EXPRESSION")
        })
    }

    fn columns_have_generation(&self) -> bool {
        cached_probe(&self.columns_generation, || {
            column_probe(
                self.internal_query(COLUMNS_COLUMNS_SQL),
                "GENERATION_EXPRESSION",
            )
        })
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.structure_with(schema, relation, None)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.structure_with(schema, relation, Some(cancel))
    }

    fn structure_with(
        &self,
        schema: &str,
        relation: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Structure, DbError> {
        let columns_sql = structure_columns_query(
            self.engine,
            self.server_version,
            self.columns_have_generation(),
            schema,
            relation,
        );
        let columns = assemble_mysql_columns(
            self.engine,
            &self.internal_query_cancellable(&columns_sql, cancel)?,
        )?;
        if uses_show_metadata(self.engine, self.server_version) {
            let indexes_sql =
                structure_indexes_query(self.engine, self.server_version, false, schema, relation);
            let indexes_result = match self.internal_query_cancellable(&indexes_sql, cancel) {
                Ok(result) => result,
                Err(error) if is_not_base_table_error(&error) => QueryResult::default(),
                Err(error) => return Err(error),
            };
            let keys_result = self.internal_query_cancellable(
                &structure_sql(STRUCTURE_FOREIGN_KEYS_WITH_NAME_SQL, schema, relation),
                cancel,
            )?;

            let (indexes, mut constraints) = assemble_show_indexes(&indexes_result)?;
            let foreign_keys = assemble_foreign_keys(&keys_result)?;
            constraints.extend(assemble_foreign_key_constraints(&keys_result));
            constraints.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(Structure {
                columns,
                indexes,
                constraints,
                foreign_keys,
                referenced_by: Vec::new(),
            });
        }
        let indexes_sql = structure_indexes_query(
            self.engine,
            self.server_version,
            self.statistics_has_expression(),
            schema,
            relation,
        );
        let indexes = self.internal_query_cancellable(&indexes_sql, cancel)?;
        let constraints = self.internal_query_cancellable(
            &structure_sql(
                &STRUCTURE_CONSTRAINTS_SQL.replace("{columns}", CONSTRAINT_COLUMNS_SQL),
                schema,
                relation,
            ),
            cancel,
        )?;
        let keys = self.internal_query_cancellable(
            &structure_sql(STRUCTURE_FOREIGN_KEYS_SQL, schema, relation),
            cancel,
        )?;

        let mut structure =
            assemble_structure(QueryResult::default(), QueryResult::default(), constraints)?;
        structure.columns = columns;
        structure.indexes = assemble_indexes(&indexes)?;
        structure.foreign_keys = assemble_foreign_keys(&keys)?;
        Ok(structure)
    }

    /// A Cancel stops it before any of its statements as well as during one:
    /// a `KILL QUERY` that reaches the session while it is idle between them
    /// stops nothing, and would let the rest run.
    ///
    /// The three are read once per schema and their rows put together:
    /// MariaDB's `information_schema` opens one database's tables only for
    /// `TABLE_SCHEMA = 'name'`, and every database on the server for an `IN`
    /// of two.
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        self.graph.read(|held| {
            let mut read: [QueryResult; 3] = Default::default();
            for schema in schemas {
                let templates = [
                    GRAPH_COLUMNS_SQL,
                    GRAPH_UNIQUE_KEYS_SQL,
                    GRAPH_FOREIGN_KEYS_SQL,
                ];
                for (all, template) in read.iter_mut().zip(templates) {
                    let held = Fetch {
                        held: Some(held),
                        ..Fetch::default()
                    };
                    let more = self.run(&graph_sql(template, schema), false, held, false)?;
                    all.columns = more.columns;
                    all.rows.extend(more.rows);
                }
            }
            let [columns, unique_keys, foreign_keys] = &read;
            assemble_schema_graph(schemas, columns, unique_keys, foreign_keys)
        })
    }

    /// `SHOW CREATE TABLE` answers for a view too, with its `CREATE VIEW` in
    /// the same second column.
    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        self.show_create("TABLE", schema, relation, 1, None)?
            .ok_or_else(|| no_definition(schema, relation))
    }

    pub fn ddl_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<String, DbError> {
        self.show_create("TABLE", schema, relation, 1, Some(cancel))?
            .ok_or_else(|| no_definition(schema, relation))
    }

    /// A routine's whole `CREATE` statement, where the catalog holds only its
    /// body. The server answers for a routine whose definition it withholds,
    /// with a NULL statement.
    pub fn routine_ddl(
        &self,
        schema: &str,
        name: &str,
        kind: RoutineKind,
    ) -> Result<String, DbError> {
        let what = match kind {
            RoutineKind::Function => "FUNCTION",
            RoutineKind::Procedure => "PROCEDURE",
        };
        self.show_create(what, schema, name, 2, None)?
            .ok_or_else(|| {
                plain_error(format!(
                    "The server does not show this user the definition of {schema}.{name}."
                ))
            })
    }

    /// `SHOW CREATE {what}` for `schema.name`. Which `column` holds the
    /// statement depends on `what`: a routine's comes after its `sql_mode`.
    fn show_create(
        &self,
        what: &str,
        schema: &str,
        name: &str,
        column: usize,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<String>, DbError> {
        let shown = self.internal_query_cancellable(
            &format!("SHOW CREATE {what} {}", self.engine.qualified(schema, name)),
            cancel,
        )?;
        Ok(shown
            .rows
            .first()
            .and_then(|row| row.get(column))
            .map(|definition| format!("{definition};")))
    }
}

fn no_definition(schema: &str, name: &str) -> DbError {
    plain_error(format!("{schema}.{name} has no definition to show."))
}

/// One column as the server describes it: what it is called, what it is, and
/// where it came from.
///
/// The provenance is plumbing between the row description and
/// [`resolve_edit_target`], and stops in this module.
struct ProbedColumn {
    name: String,
    type_name: String,
    /// Absent for a computed column, which belongs to no table.
    schema: Option<String>,
    table: Option<String>,
    column: Option<String>,
    /// Whether the value is bytes rather than text.
    binary: bool,
}

impl ProbedColumn {
    fn describe(column: &::mysql::Column) -> Self {
        let named = |value: std::borrow::Cow<'_, str>| {
            Some(value.into_owned()).filter(|value| !value.is_empty())
        };

        Self {
            name: column.name_str().into_owned(),
            type_name: type_name(column),
            schema: named(column.schema_str()),
            table: named(column.org_table_str()),
            column: named(column.org_name_str()),
            binary: is_binary(column),
        }
    }
}

/// The server's own name for a column's type, as `SHOW CREATE TABLE` would
/// spell it.
///
/// The wire protocol carries a type code and a flag word rather than a name, and
/// the code alone cannot tell `text` from `blob` or `varchar` from `varbinary` —
/// those differ only by character set. So the name is rebuilt from all three.
fn type_name(column: &::mysql::Column) -> String {
    let binary = is_binary(column);
    let text_or_blob = |text: &str, blob: &str| match binary {
        true => blob.to_string(),
        false => text.to_string(),
    };

    let name = match column.column_type() {
        ColumnType::MYSQL_TYPE_TINY => "tinyint".into(),
        ColumnType::MYSQL_TYPE_SHORT => "smallint".into(),
        ColumnType::MYSQL_TYPE_INT24 => "mediumint".into(),
        ColumnType::MYSQL_TYPE_LONG => "int".into(),
        ColumnType::MYSQL_TYPE_LONGLONG => "bigint".into(),
        ColumnType::MYSQL_TYPE_FLOAT => "float".into(),
        ColumnType::MYSQL_TYPE_DOUBLE => "double".into(),
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => "decimal".into(),
        ColumnType::MYSQL_TYPE_BIT => "bit".into(),
        ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => "date".into(),
        ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => "time".into(),
        ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_DATETIME2 => "datetime".into(),
        ColumnType::MYSQL_TYPE_TIMESTAMP | ColumnType::MYSQL_TYPE_TIMESTAMP2 => "timestamp".into(),
        ColumnType::MYSQL_TYPE_YEAR => "year".into(),
        ColumnType::MYSQL_TYPE_JSON => "json".into(),
        ColumnType::MYSQL_TYPE_ENUM => "enum".into(),
        ColumnType::MYSQL_TYPE_SET => "set".into(),
        ColumnType::MYSQL_TYPE_GEOMETRY => "geometry".into(),
        ColumnType::MYSQL_TYPE_VECTOR => "vector".into(),
        ColumnType::MYSQL_TYPE_NULL => "null".into(),
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING => {
            text_or_blob("varchar", "varbinary")
        }
        ColumnType::MYSQL_TYPE_STRING => text_or_blob("char", "binary"),
        ColumnType::MYSQL_TYPE_TINY_BLOB => text_or_blob("tinytext", "tinyblob"),
        ColumnType::MYSQL_TYPE_BLOB => text_or_blob("text", "blob"),
        ColumnType::MYSQL_TYPE_MEDIUM_BLOB => text_or_blob("mediumtext", "mediumblob"),
        ColumnType::MYSQL_TYPE_LONG_BLOB => text_or_blob("longtext", "longblob"),
        // Absent rather than invented. A code this build does not know is not a
        // type it can name, and a wrong name is worse than none.
        other => return format!("{other:?}").to_lowercase(),
    };

    match column.flags().contains(ColumnFlags::UNSIGNED_FLAG) && !binary {
        true => format!("{name} unsigned"),
        false => name,
    }
}

/// Whether a column's values are bytes rather than text.
///
/// The binary collation is not the whole test: in the text protocol every
/// number reports it too, and a number is not a blob. Only the string and blob
/// families can be either, so only they are asked.
fn is_binary(column: &::mysql::Column) -> bool {
    column.character_set() == BINARY_COLLATION
        && matches!(
            column.column_type(),
            ColumnType::MYSQL_TYPE_VARCHAR
                | ColumnType::MYSQL_TYPE_VAR_STRING
                | ColumnType::MYSQL_TYPE_STRING
                | ColumnType::MYSQL_TYPE_TINY_BLOB
                | ColumnType::MYSQL_TYPE_BLOB
                | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
                | ColumnType::MYSQL_TYPE_LONG_BLOB
                | ColumnType::MYSQL_TYPE_BIT
                | ColumnType::MYSQL_TYPE_GEOMETRY
                | ColumnType::MYSQL_TYPE_VECTOR
        )
}

/// A value as text.
///
/// The text protocol has already done almost all of this: every non-null value
/// arrives as the bytes the server formatted, so the only decision left is
/// whether those bytes are text.
fn render<'a>(
    value: &'a Value,
    binary: bool,
    columns: &[Column],
    index: usize,
    row: usize,
) -> Result<Option<Cow<'a, str>>, DbError> {
    Ok(match value {
        Value::NULL => None,
        // MySQL's own literal syntax for a blob, rather than bare hex, so a
        // value copied out of the grid is a value that can be pasted into a
        // statement.
        Value::Bytes(bytes) if binary => Some(format!("0x{}", hex::encode_upper(bytes)).into()),
        Value::Bytes(bytes) => Some(
            // A column whose declared character set does not match what was
            // stored can return bytes that are not text at all. Postgres raises
            // the same error for the same reason, naming the column.
            std::str::from_utf8(bytes)
                .map_err(|_| non_utf8_error(columns, index, row))?
                .into(),
        ),
        // Unreachable through the text protocol, which sends everything as
        // bytes. `Value` is shared with the binary protocol, and a driver that
        // surprised us here should still render something true.
        other => Some(other.as_sql(true).trim_matches('\'').to_string().into()),
    })
}

/// `bit`, `vector` and the spatial types come back as bytes too, without being
/// the blobs an edit refuses, and a literal that quoted their hex would store
/// its text. An empty `0x` is no literal here: it reads as a column of that name.
pub(super) fn fetched_literal(value: &str, data_type: &str) -> Option<String> {
    let bytes = Engine::MySql.is_binary_type(data_type)
        || matches!(data_type, "bit" | "geometry" | "vector");
    (bytes && value.starts_with("0x")).then(|| match value {
        "0x" => "x''".to_string(),
        hex => hex.to_string(),
    })
}

/// The one table every column that came from a table came from.
///
/// A result set spanning two of them is a join, and a row of it is not a row of
/// either table, so there is nothing to write back to. A result set spanning
/// none is entirely computed. Two tables of the same name in different schemas
/// are two tables, which is why the schema is half of the answer.
fn sole_table(probed: &[ProbedColumn]) -> Option<(String, String)> {
    let mut named = probed
        .iter()
        .filter_map(|column| Some((column.schema.clone()?, column.table.clone()?)));
    let first = named.next()?;
    named.all(|table| table == first).then_some(first)
}

/// The description decided against the table's key.
///
/// Refuses unless *every* primary key column is present in the result set: a
/// partial key matches more rows than the one the user is looking at, and an
/// empty one matches all of them.
fn resolve_edit_target(
    probed: &[ProbedColumn],
    schema: &str,
    table: &str,
    key: &[String],
) -> Option<EditTarget> {
    // The caller has already established that the columns carrying a table all
    // carry the same one, so carrying a table at all means carrying this one.
    let column_of = |column: &ProbedColumn| column.table.as_ref().and(column.column.clone());
    // Two result columns reading the same table column are the two sides of a
    // self-join, and no driver reports the alias that tells them apart. The key
    // below is located by position, so it would resolve to whichever side came
    // first and write the edit at the other row's key; the same shape also
    // generates one SET clause per side for the same column. Refusing the whole
    // result set is one answer to both.
    let mut origins = HashSet::new();
    if !probed
        .iter()
        .filter_map(column_of)
        .all(|column| origins.insert(column))
    {
        return None;
    }
    let keys = key
        .iter()
        .map(|name| {
            probed
                .iter()
                .position(|column| column_of(column).as_deref() == Some(name.as_str()))
        })
        .collect::<Option<Vec<usize>>>()?;
    if keys.is_empty() {
        return None;
    }

    Some(EditTarget {
        schema: schema.to_string(),
        table: table.to_string(),
        columns: probed.iter().map(column_of).collect(),
        keys,
        ..Default::default()
    })
}

fn graph_sql(template: &str, schema: &str) -> String {
    // The quoted name goes in last: a database may be called `{stored}`.
    template
        .replace("{stored}", STORED_TABLES)
        .replace("{schema}", &Engine::MySql.quote_literal(schema))
}

/// One column of a table as [`EDIT_COLUMNS_SQL`] describes it.
struct TableColumn {
    name: String,
    /// The catalog's type name, which [`is_matchable`] is asked about.
    data_type: String,
    /// Computed by the server: matched, never set.
    generated: bool,
    /// A `timestamp` read under a session time zone that is not a fixed
    /// offset: in the hour a daylight-saving change repeats, two instants
    /// render as the same local text, whose literal names only one of them.
    zoned: bool,
}

/// Whether a session renders a `timestamp` under a zone with no daylight
/// saving: UTC or a fixed offset, or `SYSTEM`, the default on both servers,
/// where the server's own zone is UTC. Any other system zone is refused: its
/// name is the abbreviation in force at startup, and `GMT` is London's winter.
fn fixed_time_zone(session: &str, system: &str) -> bool {
    let offset = |zone: &str| {
        let bytes = zone.as_bytes();
        bytes.len() == 6
            && matches!(bytes[0], b'+' | b'-')
            && bytes[1..3].iter().all(u8::is_ascii_digit)
            && bytes[3] == b':'
            && bytes[4..].iter().all(u8::is_ascii_digit)
    };
    match session {
        "SYSTEM" => system == "UTC",
        zone => zone == "UTC" || offset(zone),
    }
}

/// The table's columns in order, or `None` where the catalog said none (a view,
/// or a table that is not there) or an answer was malformed.
fn table_columns(result: &QueryResult) -> Option<Vec<TableColumn>> {
    let columns = result
        .rows
        .iter()
        .map(|row| {
            let data_type = required_cell(result, row, "data_type").ok()?.to_string();
            Some(TableColumn {
                name: required_cell(result, row, "column_name").ok()?.to_string(),
                zoned: data_type == "timestamp"
                    && !fixed_time_zone(
                        required_cell(result, row, "session_time_zone").ok()?,
                        required_cell(result, row, "system_time_zone").ok()?,
                    ),
                data_type,
                generated: required_cell(result, row, "is_generated").ok()? == "yes",
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (!columns.is_empty()).then_some(columns)
}

/// Whether `=` against a column's value rendered as text finds it, for the
/// type [`EDIT_COLUMNS_SQL`] names. Fail closed: only types the compose servers
/// were seen to match, MySQL's and MariaDB's alike, are listed.
///
/// ponytail: a type is added when
/// `tests::live_every_listed_type_matches_its_row_by_its_rendered_text_on_mysql`
/// and `_on_mariadb` both exercise it. Left off: `float` and `json`, whose `=`
/// against their own text finds nothing (a `FLOAT` is held as a single and
/// compared as a double; a `JSON` value is never equal to a string), so a
/// matched row would read as gone; the byte types (`binary`, `varbinary`, the
/// blobs, `bit`), which the grid renders as `0x…` and the writer quotes as that
/// text; and `geometry` and `vector`, never exercised.
fn is_matchable(data_type: &str) -> bool {
    matches!(
        data_type,
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "bigint"
            | "decimal"
            | "double"
            | "char"
            | "varchar"
            | "tinytext"
            | "text"
            | "mediumtext"
            | "longtext"
            | "date"
            | "time"
            | "datetime"
            | "timestamp"
            | "year"
            | "enum"
            | "set"
    )
}

/// The target of a result set over a table with no primary key: every column
/// of the table names the row, a NULL as `IS NULL`, the computed columns
/// matched but never set. Or the reason it cannot be, when the user can do
/// something about it.
///
/// Never a unique index, and never some of the columns: a column left out of
/// the `WHERE` matches rows the user is not looking at, so a column that cannot
/// be matched by its value, or that the result omits, makes the whole result
/// read-only.
fn resolve_keyless_target(
    probed: &[ProbedColumn],
    schema: &str,
    table: &str,
    columns: &[TableColumn],
) -> (Option<EditTarget>, Option<String>) {
    let column_of = |column: &ProbedColumn| column.table.as_ref().and(column.column.clone());
    // As for a key: two result columns reading one table column are the two
    // sides of a self-join, and a column computed beside the real ones is no
    // table's row.
    let mut origins = HashSet::new();
    if !probed
        .iter()
        .map(column_of)
        .all(|column| column.is_some_and(|column| origins.insert(column)))
    {
        return (None, None);
    }
    let refusal = |what: String| {
        Some(format!(
            "A table without a primary key is edited by matching every column, and {what}."
        ))
    };
    if let Some(column) = columns.iter().find(|column| column.zoned) {
        return (
            None,
            refusal(format!(
                "{} (timestamp) cannot be matched by its value under a session time zone \
                 that is not a fixed offset",
                column.name
            )),
        );
    }
    if let Some(column) = columns
        .iter()
        .find(|column| !is_matchable(&column.data_type))
    {
        return (
            None,
            refusal(format!(
                "{} ({}) cannot be matched by its value",
                column.name, column.data_type
            )),
        );
    }
    let mut keys = Vec::new();
    let mut fixed = Vec::new();
    for column in columns {
        let Some(at) = probed
            .iter()
            .position(|probed| column_of(probed).as_deref() == Some(column.name.as_str()))
        else {
            return (
                None,
                refusal(format!("{} is not in the result", column.name)),
            );
        };
        keys.push(at);
        if column.generated {
            fixed.push(at);
        }
    }
    let target = EditTarget {
        schema: schema.to_string(),
        table: table.to_string(),
        columns: probed.iter().map(column_of).collect(),
        keys,
        row_match: RowMatch::EveryColumn { fixed },
        ..Default::default()
    };
    (Some(target), None)
}

fn structure_sql(template: &str, schema: &str, relation: &str) -> String {
    super::structure_sql(Engine::MySql, template, schema, relation)
}

/// The columns of the primary key [`PRIMARY_KEY_SQL`] found, in key order:
/// none for a table without one, whose one row has a NULL column.
fn primary_key_columns(result: &QueryResult) -> Vec<String> {
    result
        .rows
        .iter()
        .filter_map(|row| optional_cell(result, row, "column_name"))
        .map(str::to_string)
        .collect()
}

/// Why a table [`PRIMARY_KEY_SQL`] found is not edited, `None` when it
/// found a transactional one.
fn untransactional_reason(result: &QueryResult) -> Option<String> {
    let engine = result
        .rows
        .iter()
        .find_map(|row| optional_cell(result, row, "untransactional_engine"))?;
    Some(untransactional(engine))
}

/// Why a table on `engine`, a storage engine with no transactions, is not
/// edited.
fn untransactional(engine: &str) -> String {
    format!(
        "The table's storage engine, {engine}, has no transactions, so a failed edit \
         could not be rolled back; dbdelve will not edit it."
    )
}

/// Keep the server's order for databases without a relation in the result.
/// Only the first listing of a database adds a row, even on a lazy read.
fn add_schemas(schemas: &mut Vec<Schema>, listed: &[String], names: Option<&[String]>) {
    let empty = |name: &String| Schema {
        name: name.clone(),
        relations: Vec::new(),
        routines: Vec::new(),
        sequences: Vec::new(),
    };
    // A short listing costs less to scan than to index.
    if listed.len() <= 16 {
        for name in listed {
            if names.is_none_or(|names| names.contains(name))
                && !schemas.iter().any(|schema| schema.name == *name)
            {
                schemas.push(empty(name));
            }
        }
        return;
    }
    let drawn = names.map(|names| names.iter().collect::<HashSet<_>>());
    let mut seen: HashSet<_> = schemas.iter().map(|schema| &schema.name).collect();
    let missing: Vec<_> = listed
        .iter()
        .filter(|name| drawn.as_ref().is_none_or(|names| names.contains(name)) && seen.insert(name))
        .collect();
    schemas.extend(missing.into_iter().map(empty));
}

/// Every row's value for one column, for the catalog queries that return a
/// single column and would otherwise each grow their own loop.
fn column_of(result: &QueryResult, column: &str) -> Result<Vec<String>, DbError> {
    result
        .rows
        .iter()
        .map(|row| required_cell(result, row, column).map(str::to_string))
        .collect()
}

/// dbdelve's five rungs as the driver's options.
///
/// The driver verifies certificates itself, so `tls::connector`'s verifiers are
/// not reusable here — see the multi-engine spec, section 4.3, for the trust
/// store that entails and why the divergence is acceptable. What matters for
/// hard rule 6 is that nothing below quietly accepts less than it was asked for:
/// each rung either gets its checks or fails saying so.
fn ssl_options(server: &ServerConfig) -> Option<SslOpts> {
    let with_root = || {
        SslOpts::default().with_root_cert_path(
            server
                .root_certificate
                .as_deref()
                .map(crate::store::home_expanded),
        )
    };

    match server.sslmode {
        SslMode::Disable => None,
        // Encrypted, but checking nothing about who answered — which is exactly
        // what these two rungs promise and no more.
        SslMode::Prefer | SslMode::Require => Some(
            SslOpts::default()
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true),
        ),
        SslMode::VerifyCa => Some(with_root().with_danger_skip_domain_validation(true)),
        SslMode::VerifyFull => Some(with_root()),
    }
}

/// The driver checks the certificate's name against the address it dials and
/// offers no way to name another, so through a tunnel verify-full could only
/// ever check the name against the loopback address (AGENTS.md, hard rule 6).
fn unverifiable_through_a_tunnel(server: &ServerConfig, engine: Engine) -> DbError {
    plain_error(format!(
        "sslmode=verify-full cannot be honoured through {} on {}: \
         the driver checks the certificate against the address it dials, which is \
         the forward's loopback address rather than {}.",
        server.transport(),
        engine.label(),
        server.host
    ))
}

fn connect_error(error: &::mysql::Error, server: &ServerConfig) -> DbError {
    // A refused connection is the most common failure by a wide margin, and the
    // driver's own wording buries the endpoint. Say what happened, and nothing
    // about what the user should do -- we cannot see their machine.
    let refused = match error {
        ::mysql::Error::IoError(io) => io.kind() == std::io::ErrorKind::ConnectionRefused,
        // How the driver reports a TCP connect it could not make.
        ::mysql::Error::DriverError(::mysql::DriverError::CouldNotConnect(Some((_, _, kind)))) => {
            *kind == std::io::ErrorKind::ConnectionRefused
        }
        _ => false,
    };
    if refused {
        return plain_error(format!(
            "Connection refused: nothing is listening on {}",
            server.endpoint()
        ));
    }
    if wants_cleartext(error) {
        return plain_error(
            "The server asked for the password in clear text (mysql_clear_password), \
             which DBDelve sends only over TLS. That needs a server that supports TLS, \
             with Encryption set to Require or stricter."
                .into(),
        );
    }

    plain_error(describe(error))
}

/// The driver refusing `mysql_clear_password`, which [`over`] allows on every
/// encrypted attempt, so this is a plaintext one: `disable`, or `prefer`'s retry
/// after a server that could not take TLS ([`after_prefer`]).
fn wants_cleartext(error: &::mysql::Error) -> bool {
    use ::mysql::DriverError::{CleartextPluginDisabled, UnknownAuthPlugin};
    matches!(error, ::mysql::Error::DriverError(CleartextPluginDisabled))
        || matches!(
            error,
            ::mysql::Error::DriverError(UnknownAuthPlugin(plugin)) if plugin == "mysql_clear_password"
        )
}

/// The opening of a verified apply, `opening`, sent only when the session is
/// in no transaction. A `BEGIN` inside one commits it, the user's writes with
/// it, so the server is asked first: `@@autocommit` off is a session whose
/// every statement opens one, and `SET TRANSACTION` is refused with 1568
/// while one is open, a `BEGIN`'s even before any statement ran in it.
///
/// The `SET` applies to the next transaction alone, the apply's. Under
/// `SERIALIZABLE` InnoDB reads each re-read row with a shared lock held to the
/// `COMMIT`, so no other session changes a row between its re-read and its
/// write: a writer waits, or one side fails with a deadlock and rolls back.
fn open_verified(
    owner: &Connection,
    connection: &mut Conn,
    opening: &str,
    steps: &[VerifiedStep],
) -> Result<QueryResult, DbError> {
    let engine = owner.engine;
    let autocommit: Option<i64> = connection
        .query_first("SELECT @@autocommit")
        .map_err(|error| query_error(&error))?;
    if autocommit == Some(0) {
        return Err(super::in_a_transaction());
    }
    let mut tables: Vec<Vec<String>> = Vec::new();
    for step in steps {
        let table = crate::sql::written_table(engine, &step.sql).ok_or_else(|| {
            plain_error("The table an edit writes could not be read off its statement.".into())
        })?;
        if !tables.contains(&table) {
            tables.push(table);
        }
    }
    match connection.query_drop("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE") {
        Err(::mysql::Error::MySqlError(error)) if error.code == 1568 => {
            return Err(super::in_a_transaction());
        }
        Err(error) => return Err(query_error(&error)),
        Ok(()) => {}
    }
    connection
        .query_drop(opening)
        .map_err(|error| query_error(&error))?;
    // The transaction is the apply's own now, so a refusal ends it.
    if let Err(error) = transactional_targets(owner, connection, &tables) {
        if connection.query_drop("ROLLBACK").is_err() {
            let _ = owner.reset_session(connection);
        }
        return Err(error);
    }
    Ok(QueryResult::default())
}

/// A table's storage engine was asked when its grid loaded; it is asked again
/// inside the apply's transaction, since an `ALTER TABLE … ENGINE` since then
/// would leave the `ROLLBACK` undoing nothing. Each table is read first, which
/// takes the metadata lock the transaction then holds to its end: an `ALTER`
/// from another session waits for it, so the engine checked is the engine the
/// writes land in.
fn transactional_targets(
    owner: &Connection,
    connection: &mut Conn,
    tables: &[Vec<String>],
) -> Result<(), DbError> {
    let engine = owner.engine;
    for table in tables {
        let (schema, relation) = match table.as_slice() {
            [schema, relation] => (schema.clone(), relation.clone()),
            [relation] => (
                connection
                    .query_first::<String, _>("SELECT DATABASE()")
                    .map_err(|error| query_error(&error))?
                    .unwrap_or_default(),
                relation.clone(),
            ),
            _ => {
                return Err(plain_error(
                    "The table an edit writes could not be read off its statement.".into(),
                ));
            }
        };
        connection
            .query_drop(metadata_lock_sql(engine, &schema, &relation))
            .map_err(|error| query_error(&error))?;
        let engine_query =
            table_engine_query(owner.engine, owner.server_version, &schema, &relation);
        if uses_show_metadata(owner.engine, owner.server_version) {
            let (status, _) =
                owner.ran(connection, &engine_query, false, Fetch::default(), false)?;
            if let Some(storage) = assemble_show_table_status_engine(&status) {
                let engines = match owner.engines.get() {
                    Some(map) => map,
                    None => {
                        let (shown, _) = owner.ran(
                            connection,
                            "SHOW ENGINES",
                            false,
                            Fetch::default(),
                            false,
                        )?;
                        let _ = owner.engines.set(assemble_show_engines(&shown));
                        owner.engines.get().expect("just set")
                    }
                };
                if !engines
                    .get(&storage.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(false)
                {
                    return Err(plain_error(untransactional(&storage)));
                }
            }
            continue;
        }
        let engines: Vec<String> = connection
            .query(engine_query)
            .map_err(|error| query_error(&error))?;
        if let Some(storage) = engines.first() {
            return Err(plain_error(untransactional(storage)));
        }
    }
    Ok(())
}

/// A read of no rows of `schema.relation`, sent only to open the table.
fn metadata_lock_sql(engine: Engine, schema: &str, relation: &str) -> String {
    format!(
        "SELECT 1 FROM {}.{} LIMIT 0",
        engine.quote_identifier(schema),
        engine.quote_identifier(relation)
    )
}

/// Whether `error` is the connection breaking rather than the server's
/// answer: a socket error mid-statement (a reset, a broken pipe, an end of
/// stream). The statement may have run. A refused connect never reaches here:
/// [`connect_error`] reads it.
fn lost_connection(error: &::mysql::Error) -> bool {
    matches!(error, ::mysql::Error::IoError(_))
}

/// `KILL QUERY`'s doing: "Query execution was interrupted", on both servers.
fn interrupted(error: &::mysql::Error) -> bool {
    matches!(error, ::mysql::Error::MySqlError(error) if error.code == 1317)
}

/// `ping` with `within` as the read and write bound of `socket`, which the
/// driver offers no way to set on an open session, so it is set on the
/// descriptor. The session's own bounds go back after; when they cannot, or
/// the ping failed on the wire, the socket is shut, its stream being
/// mid-packet: the next statement then finds the session lost at once rather
/// than reading the ping's late answer as its own.
#[cfg(unix)]
fn bounded<S: std::os::fd::AsRawFd, T>(
    socket: &mut S,
    within: Duration,
    ping: impl FnOnce(&mut S) -> Result<T, ::mysql::Error>,
) -> Result<T, ::mysql::Error> {
    use std::os::fd::FromRawFd;
    // SAFETY: the descriptor stays owned by `socket`, which outlives this
    // borrow; `ManuallyDrop` keeps it from being closed here. Only socket
    // options are set through it, and a Unix socket takes the same ones.
    let raw = std::mem::ManuallyDrop::new(unsafe {
        std::net::TcpStream::from_raw_fd(socket.as_raw_fd())
    });
    let own = (raw.read_timeout()?, raw.write_timeout()?);
    raw.set_read_timeout(Some(within))?;
    raw.set_write_timeout(Some(within))?;
    let pinged = ping(socket);
    let restored = raw
        .set_read_timeout(own.0)
        .and_then(|()| raw.set_write_timeout(own.1));
    if restored.is_err() || matches!(pinged, Err(::mysql::Error::IoError(_))) {
        _ = raw.shutdown(std::net::Shutdown::Both);
    }
    restored?;
    pinged
}

fn query_error(error: &::mysql::Error) -> DbError {
    if lost_connection(error) {
        return super::lost_reply(&describe(error));
    }
    DbError {
        message: describe(error),
        // MySQL reports no offset into the statement, so there is nothing to
        // point the editor at. Absent rather than guessed.
        position: None,
    }
}

/// Errors MySQL and MariaDB raise while parsing a statement, before the
/// implicit commit at its start: a syntax error, an identifier too long or a
/// character set unknown, and a stored program's body that cannot compile.
/// Each was seen to leave the transaction open on both servers.
const BEFORE_IMPLICIT_COMMIT: [u16; 10] =
    [1059, 1064, 1103, 1115, 1193, 1308, 1313, 1327, 1331, 1415];

/// A deadlock, which rolls back the whole transaction and not the statement.
const ER_LOCK_DEADLOCK: u16 = 1213;

/// `error` from the first statement of `sql`, at which the server stops the
/// submission: nothing after it ran. Where the submission reads as ending the
/// transaction, it says the transaction is still open where the failure is
/// known to have come short of ending it ([`kept_open`]).
fn first_failed(engine: Engine, sql: &str, error: &::mysql::Error) -> DbError {
    let failed = query_error(error);
    match error {
        ::mysql::Error::MySqlError(server) if kept_open(engine, sql, server.code) => DbError {
            message: format!("{}\n\n{}", failed.message, super::TRANSACTION_KEPT_OPEN),
            position: failed.position,
        },
        _ => failed,
    }
}

/// Whether a failure with `code` of the first statement of `sql`, which reads
/// as ending the transaction, left it open. A first statement that would not
/// end it stops the submission short of the one that would. One that would
/// is believed to have committed unless its error is one
/// [`BEFORE_IMPLICIT_COMMIT`] lists: most of its failures (the object is
/// already there, a column is not, the privilege is missing) come after the
/// commit, and reading those as open would offer to roll back committed work.
/// A failed `COMMIT` or `ROLLBACK` ends the transaction anyway.
fn kept_open(engine: Engine, sql: &str, code: u16) -> bool {
    if code == ER_LOCK_DEADLOCK || crate::sql::leaves(engine, sql).transaction != Some(false) {
        return false;
    }
    let first = crate::sql::Buffer::for_engine(engine, sql)
        .statements()
        .first()
        .map_or(sql, |first| &sql[first.clone()]);
    if crate::sql::ends_transaction(engine, first) {
        return false;
    }
    crate::sql::leaves(engine, first).transaction != Some(false)
        || BEFORE_IMPLICIT_COMMIT.contains(&code)
}

/// A failure lists nothing: the statement already succeeded, and a refused
/// `SHOW WARNINGS` must not turn that into an error.
///
/// `SHOW WARNINGS` leaves `ROW_COUNT()` at -1, so a later statement that reads
/// it sees that rather than the count of the statement that warned. The mysql
/// client's `\W` costs the same, and the warnings are worth it.
fn warnings(connection: &mut Conn) -> Vec<String> {
    connection
        .query::<(String, u32, String), _>("SHOW WARNINGS")
        .unwrap_or_default()
        .into_iter()
        .map(|(level, code, message)| format!("{level} ({code}): {message}"))
        .collect()
}

/// End the transaction a failed batch left open, and say so in the error.
///
/// MySQL stops a multi-statement submission at the failing statement, so the
/// `COMMIT` dbdelve wrote into the text never runs and the transaction stays open
/// on a connection that outlives it — the refresh that follows would read the
/// uncommitted rows back as though the apply had succeeded, and every statement
/// after it would join a transaction nobody closes.
///
/// Only a transaction *this* submission opened is rolled back, so one the user
/// began in an earlier run is theirs to finish. Unlike SQLite, MySQL cannot be
/// asked: the driver keeps the server's `SERVER_STATUS_IN_TRANS` flag private,
/// so the submitted text is what there is to read, and it is the text dbdelve
/// wrote or the user can see.
fn rolled_back(connection: &mut Conn, sql: &str, error: DbError) -> DbError {
    let Some(start) = Engine::MySql.transaction_start() else {
        return error;
    };
    if !sql
        .trim_start()
        .get(..start.len())
        .is_some_and(|word| word.eq_ignore_ascii_case(start))
    {
        return error;
    }

    let outcome = match connection.query_drop("ROLLBACK") {
        Ok(()) => "The transaction the batch opened was rolled back; nothing it wrote remains."
            .to_string(),
        Err(failure) => format!(
            "The transaction the batch opened is still open: the rollback failed too. {}",
            describe(&failure)
        ),
    };
    DbError {
        message: format!("{}\n\n{outcome}", error.message),
        position: error.position,
    }
}

/// The rows an `UPDATE` matched, which is not what `affected_rows` says:
/// that counts the rows that *changed*, so a statement that writes the value a
/// row already holds counts none, and a count of none cannot be told from a
/// statement that matched nothing. The OK packet's info text carries the
/// matched count, as three integers (matched, changed, warnings) in the
/// server's language, which `lc_messages` sets: Russian and Japanese keep the
/// words different and the order the same. It is read by position, never by
/// label.
///
/// The changed number must be what the server affected. A locale that
/// reorders the numbers then fails that check and refuses the count, rather
/// than being believed. Text that is not three integers, or one no `u64`
/// holds, is not read, and the affected count stands only when it names a row.
fn matched_count(affected: u64, info: &str) -> Option<u64> {
    let numbers: Option<Vec<u64>> = info
        .split(|c: char| !c.is_ascii_digit())
        .filter(|run| !run.is_empty())
        .map(|run| run.parse().ok())
        .collect();
    match numbers.as_deref() {
        Some(&[matched, changed, _warnings]) => (changed == affected).then_some(matched),
        _ => (affected > 0).then_some(affected),
    }
}

/// Prefer the server's own message. It is written for humans and already says
/// the useful part; the driver's wrapper adds an error code and a SQLSTATE that
/// mostly repeat it.
fn describe(error: &::mysql::Error) -> String {
    match error {
        ::mysql::Error::MySqlError(server) => server.message.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        ColumnDefinition, FetchedCell, ForeignKey, IndexKind, RelationKind, VerifiedStep,
    };

    /// A socket with a peer that accepts and never writes, as a blackholed
    /// link looks from this end.
    #[cfg(unix)]
    fn unanswered() -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        (socket, peer)
    }

    #[cfg(unix)]
    fn read_one(socket: &mut std::net::TcpStream) -> Result<usize, ::mysql::Error> {
        std::io::Read::read(socket, &mut [0; 1]).map_err(::mysql::Error::from)
    }

    /// A ping with no answer gives up within its bound rather than holding the
    /// session's mutex for good, and shuts the socket, whose stream is now
    /// mid-packet: the next statement fails at once instead of reading the
    /// late answer as its own.
    #[cfg(unix)]
    #[test]
    fn a_ping_with_no_answer_gives_up_within_its_bound_and_shuts_the_socket() {
        let (mut socket, _peer) = unanswered();
        let started = Instant::now();
        let pinged = bounded(&mut socket, Duration::from_millis(200), read_one);
        assert!(pinged.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(read_one(&mut socket).ok(), Some(0), "the socket is shut");
    }

    /// One that is answered leaves the session's own bound as it was.
    #[cfg(unix)]
    #[test]
    fn an_answered_ping_puts_the_sessions_bound_back() {
        let (mut socket, mut peer) = unanswered();
        std::io::Write::write_all(&mut peer, b"x").unwrap();
        let pinged = bounded(&mut socket, Duration::from_millis(200), read_one);
        assert_eq!(pinged.ok(), Some(1));
        assert_eq!(socket.read_timeout().unwrap(), None);
        assert_eq!(socket.write_timeout().unwrap(), None);
    }

    /// The server the `live_` tests talk to, from `dbdelve_MYSQL_URL` or
    /// `dbdelve_MARIADB_URL`.
    fn live_config(engine: Engine) -> ServerConfig {
        let variable = match engine {
            Engine::MariaDb => "dbdelve_MARIADB_URL",
            _ => "dbdelve_MYSQL_URL",
        };
        let url = std::env::var(variable).unwrap_or_else(|_| panic!("{variable} is required"));
        config_from_url(&url).unwrap_or_else(|_| panic!("{variable} should parse"))
    }

    fn live(engine: Engine) -> Connection {
        Connection::open(
            &ServerConfig {
                // The compose database speaks no TLS, and these tests are the one
                // place a plaintext connection is the point.
                sslmode: SslMode::Disable,
                ..live_config(engine)
            },
            engine,
        )
        .expect("connection should open")
    }

    /// A server before 8.0 lists every database and reads the relations of
    /// the connection's own alone; another's are read when asked for, and
    /// sizes only for the ones named. Needs `dbdelve_MYSQL56_URL` naming a
    /// database that holds a table, on a server with another that does too.
    #[test]
    #[ignore = "requires a MySQL before 8.0 configured through dbdelve_MYSQL56_URL"]
    fn live_a_server_before_8_reads_another_databases_relations_when_asked() {
        // Seeded by hand; CI has no server before 8.0 and runs every ignored
        // test, so an unset variable skips.
        let Ok(url) = std::env::var("dbdelve_MYSQL56_URL") else {
            eprintln!("skipped: dbdelve_MYSQL56_URL is not set");
            return;
        };
        let config = config_from_url(&url).expect("dbdelve_MYSQL56_URL should parse");
        let own = config.database.clone();
        let connection = Connection::open(
            &ServerConfig {
                sslmode: SslMode::Disable,
                ..config
            },
            Engine::MySql,
        )
        .expect("connection should open");
        assert!(connection.lists_lazily);

        let catalog = connection.catalog(&Shown::everything()).unwrap();
        assert!(!catalog.unread.contains_key(&own));
        let mine = catalog.schemas.iter().find(|schema| schema.name == own);
        assert!(mine.is_some_and(|schema| !schema.relations.is_empty()));
        let other = catalog
            .unread
            .keys()
            .next()
            .expect("another database is listed unread")
            .clone();
        assert!(catalog.unread.values().all(Option::is_none));
        for schema in catalog.schemas.iter().filter(|schema| schema.name != own) {
            assert!(schema.relations.is_empty(), "{}", schema.name);
        }

        let read = connection.schema_relations(&other).unwrap();
        assert_eq!(read.schemas.len(), 1);
        assert_eq!(read.schemas[0].name, other);
        let mut merged = catalog.clone();
        merged.read_relations(&other, read);
        assert!(!merged.unread.contains_key(&other));
        assert_eq!(merged.read_schemas().len(), 2);

        let sizes = connection.sizes_of(std::slice::from_ref(&own)).unwrap();
        assert_eq!(sizes.keys().collect::<Vec<_>>(), [&own]);
    }

    /// `information_schema.COLUMNS` has no `GENERATION_EXPRESSION` before
    /// 5.7.6, and naming it failed the whole Structure tab.
    #[test]
    #[ignore = "requires a MySQL before 5.7.6 configured through dbdelve_MYSQL56_URL"]
    fn live_a_server_before_5_7_opens_structure() {
        let Ok(url) = std::env::var("dbdelve_MYSQL56_URL") else {
            eprintln!("skipped: dbdelve_MYSQL56_URL is not set");
            return;
        };
        let config = config_from_url(&url).expect("dbdelve_MYSQL56_URL should parse");
        let own = config.database.clone();
        let connection = Connection::open(
            &ServerConfig {
                sslmode: SslMode::Disable,
                ..config
            },
            Engine::MySql,
        )
        .expect("connection should open");
        connection
            .internal_query(
                "CREATE TABLE IF NOT EXISTS structure_before_57 \
                 (id INT PRIMARY KEY AUTO_INCREMENT, label VARCHAR(8) DEFAULT 'x')",
            )
            .unwrap();

        let structure = connection.structure(&own, "structure_before_57");
        connection
            .internal_query("DROP TABLE structure_before_57")
            .unwrap();
        let defaults: Vec<_> = structure
            .expect("structure should load")
            .columns
            .into_iter()
            .map(|column| (column.name, column.default))
            .collect();
        assert_eq!(
            defaults,
            [
                ("id".into(), Some("AUTO_INCREMENT".into())),
                ("label".into(), Some("x".into())),
            ]
        );
    }

    #[test]
    fn a_broken_socket_is_a_lost_reply_and_a_server_error_is_not() {
        let reset =
            ::mysql::Error::IoError(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(query_error(&reset).lost_reply());
        let refused = ::mysql::Error::MySqlError(::mysql::MySqlError {
            state: "23000".into(),
            code: 1062,
            message: "Duplicate entry '1' for key 'PRIMARY'".into(),
        });
        assert!(!query_error(&refused).lost_reply());
    }

    #[test]
    fn a_mysql_count_is_the_matched_number_read_by_position_and_refuses_when_changed_disagrees() {
        // Matched, changed and warnings, in that order, whatever the language.
        let english = "Rows matched: 1  Changed: 0  Warnings: 0";
        let russian = "Совпало записей: 1  Изменено: 0  Предупреждений: 0";
        let japanese = "該当した行: 1  変更: 0  警告: 0";
        for info in [english, russian, japanese] {
            assert_eq!(matched_count(0, info), Some(1), "{info}");
        }
        // A changed row is a matched one, and the changed count must be what
        // the server said it affected.
        let changed = "Rows matched: 1  Changed: 1  Warnings: 0";
        assert_eq!(matched_count(1, changed), Some(1));
        assert_eq!(matched_count(0, changed), None);
        // Two rows matched is two, never read as one, whether or not the
        // second differs.
        let two = "Rows matched: 2  Changed: 1  Warnings: 0";
        assert_eq!(matched_count(1, two), Some(2));
        assert_eq!(matched_count(2, two), None);
        assert_eq!(
            matched_count(0, "Rows matched: 0  Changed: 0  Warnings: 0"),
            Some(0)
        );
        // No text to read: the affected count stands when it names a row, and
        // none at all is a count that cannot be told from a miss.
        assert_eq!(matched_count(0, ""), None);
        assert_eq!(matched_count(1, ""), Some(1));
        // Not three numbers: not the text this reads.
        assert_eq!(matched_count(1, "Records: 1  Duplicates: 0"), Some(1));
        assert_eq!(matched_count(0, "Records: 1  Duplicates: 0"), None);
        // A run of digits no `u64` holds is not a count.
        let long = "Rows matched: 99999999999999999999999  Changed: 1  Warnings: 0";
        assert_eq!(matched_count(1, long), Some(1));
        assert_eq!(matched_count(0, long), None);
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_startup_script_holds_on_every_user_session() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let config = ServerConfig {
                sslmode: SslMode::Disable,
                ..live_config(engine)
            };
            let count = |connection: &Connection| {
                let result = connection
                    .query("SELECT @dbdelve_n", Fetch::default())
                    .expect("the variable reads");
                result.rows[0].get(0).map(str::to_string)
            };
            let script = || vec!["SET @dbdelve_n = COALESCE(@dbdelve_n, 0) + 1".to_string()];
            let scripted = Connection::open(&config, engine)
                .and_then(|connection| connection.with_startup(script()))
                .expect("the script runs");
            assert_eq!(count(&scripted).as_deref(), Some("1"), "{engine:?}");
            let beside = scripted.alongside().expect("a session beside it opens");
            assert_eq!(count(&beside).as_deref(), Some("1"), "{engine:?}");
            let other = scripted
                .on_database("dbdelve_archive")
                .expect("a session opens");
            assert_eq!(count(&other).as_deref(), Some("1"), "{engine:?}");
            assert_eq!(count(&scripted).as_deref(), Some("1"), "{engine:?}");

            let plain = Connection::open(&config, engine).expect("the connection opens");
            assert_eq!(count(&plain), None, "{engine:?}");

            let Err(error) = Connection::open(&config, engine).and_then(|connection| {
                connection.with_startup(vec!["SELECT * FROM no_such_table".into()])
            }) else {
                panic!("{engine:?}: a failing script should fail the open");
            };
            assert!(error.message.contains("no_such_table"), "{}", error.message);
        }
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_time_zone_the_server_refuses_fails_the_connect_in_one_attempt() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let with_zone = |zone: &str| ServerConfig {
                sslmode: SslMode::Prefer,
                time_zone: Some(zone.into()),
                ..live_config(engine)
            };
            OPEN_ATTEMPTS.set(0);
            let refused = connect(&with_zone("Nowhere/Invalid"), engine, None)
                .err()
                .unwrap_or_else(|| panic!("{engine:?} accepted a zone it does not know"));
            assert!(
                refused.message.contains("time zone"),
                "{engine:?}: {}",
                refused.message
            );
            assert_eq!(OPEN_ATTEMPTS.get(), 1, "{engine:?} retried after the zone");

            // Control: a first attempt that completes TLS is one attempt, so a
            // retry would have shown as two.
            OPEN_ATTEMPTS.set(0);
            connect(&with_zone("+02:00"), engine, None).expect("a valid zone connects");
            assert_eq!(OPEN_ATTEMPTS.get(), 1, "{engine:?} did not complete TLS");
        }
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_time_zone_reaches_every_session() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let config = ServerConfig {
                sslmode: SslMode::Disable,
                time_zone: Some("+02:00".into()),
                ..live_config(engine)
            };
            let zone = |connection: &Connection| {
                let result = connection
                    .query("SELECT @@session.time_zone", Fetch::default())
                    .expect("the variable reads");
                result.rows[0].get(0).map(str::to_string)
            };
            let main = Connection::open(&config, engine).expect("the connection opens");
            assert_eq!(zone(&main).as_deref(), Some("+02:00"), "{engine:?}");
            let beside = main.alongside().expect("a session beside it opens");
            assert_eq!(zone(&beside).as_deref(), Some("+02:00"), "{engine:?}");
            let other = main
                .on_database("dbdelve_archive")
                .expect("a session opens");
            assert_eq!(zone(&other).as_deref(), Some("+02:00"), "{engine:?}");

            // Without one the session is the server's own.
            let bare = Connection::open(
                &ServerConfig {
                    time_zone: None,
                    ..config
                },
                engine,
            )
            .expect("the connection opens");
            assert_eq!(zone(&bare).as_deref(), Some("SYSTEM"), "{engine:?}");
        }
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_driver_properties_reach_the_server() {
        let properties = crate::db::Properties {
            application_name: Some("billing app".into()),
            connect_timeout: Some(5),
        };
        for engine in [Engine::MySql, Engine::MariaDb] {
            let config = ServerConfig {
                sslmode: SslMode::Disable,
                properties: properties.clone(),
                ..live_config(engine)
            };
            let main = Connection::open(&config, engine).expect("the connection opens");
            let beside = main.alongside().expect("a session beside it opens");
            if engine == Engine::MariaDb {
                // The dev image leaves `performance_schema` off, so the attribute
                // is not readable back; the connect and an answer are what shows
                // the options were accepted.
                let result = main
                    .query("SELECT 1", Fetch::default())
                    .expect("the session answers");
                assert_eq!(result.rows[0].get(0), Some("1"));
                let read = beside
                    .query("SELECT 1", Fetch::default())
                    .expect("the session beside answers");
                assert_eq!(read.rows[0].get(0), Some("1"));
                continue;
            }
            // The account's own view: the dev user may read it, where the table
            // of every session needs a grant on `performance_schema`.
            let attribute = "SELECT ATTR_VALUE FROM performance_schema.session_account_connect_attrs \
                WHERE PROCESSLIST_ID = CONNECTION_ID() AND ATTR_NAME = 'program_name'";
            let result = main
                .query(attribute, Fetch::default())
                .expect("the attribute reads");
            assert_eq!(result.rows[0].get(0), Some("billing app"));
            let read = beside
                .query(attribute, Fetch::default())
                .expect("the attribute reads beside it");
            assert_eq!(read.rows[0].get(0), Some("billing app"));
        }
    }

    /// The compose database as the bastion sees it, by service name and the
    /// port inside the network.
    fn live_tunnelled() -> ServerConfig {
        let url = std::env::var("dbdelve_MYSQL_URL").expect("dbdelve_MYSQL_URL is required");
        ServerConfig {
            host: "mysql".into(),
            port: Some(3306),
            sslmode: SslMode::Disable,
            ssm: None,
            ssh: crate::db::ssh::live_bastion("dbdelve-bastion"),
            ..config_from_url(&url).expect("dbdelve_MYSQL_URL should parse")
        }
    }

    fn names(result: &QueryResult) -> Vec<&str> {
        result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect()
    }

    fn types(result: &QueryResult) -> Vec<Option<&str>> {
        result
            .columns
            .iter()
            .map(|column| column.data_type.as_deref())
            .collect()
    }

    const BEFORE_RELATIONS: &str = r#"
SELECT TABLE_SCHEMA AS schema_name,
       TABLE_NAME AS relation_name,
       CASE
           WHEN TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED') THEN 'table'
           WHEN TABLE_TYPE IN ('VIEW', 'SYSTEM VIEW') THEN 'view'
       END AS relation_kind,
       CASE WHEN TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED') THEN TABLE_COMMENT END AS relation_comment
FROM information_schema.TABLES
WHERE (TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') OR TABLE_SCHEMA = DATABASE())
  AND (TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED') OR TABLE_TYPE IN ('VIEW', 'SYSTEM VIEW'))
ORDER BY TABLE_SCHEMA, TABLE_NAME
"#;

    const BEFORE_SIZES: &str = r#"
SELECT TABLE_SCHEMA AS schema_name,
       TABLE_NAME AS relation_name,
       DATA_LENGTH + INDEX_LENGTH AS size_bytes,
       TABLE_ROWS AS row_estimate
FROM information_schema.TABLES
WHERE (TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') OR TABLE_SCHEMA = DATABASE())
  AND TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED')
"#;

    const BEFORE_ROUTINES: &str = r#"
SELECT routine.ROUTINE_SCHEMA AS schema_name,
       routine.ROUTINE_NAME AS routine_name,
       CASE routine.ROUTINE_TYPE
           WHEN 'FUNCTION' THEN 'function'
           WHEN 'PROCEDURE' THEN 'procedure'
       END AS routine_kind,
       COALESCE(argument.list, '') AS identity_arguments,
       COALESCE(routine.DTD_IDENTIFIER, '') AS result_type,
       LOWER(COALESCE(routine.ROUTINE_BODY, '')) AS language,
       COALESCE(routine.ROUTINE_DEFINITION, '') AS definition
FROM information_schema.ROUTINES AS routine
LEFT JOIN (
    SELECT parameter.SPECIFIC_SCHEMA AS routine_schema,
           parameter.SPECIFIC_NAME AS specific_name,
           GROUP_CONCAT(
               CONCAT_WS(' ', parameter.PARAMETER_NAME, parameter.DTD_IDENTIFIER)
               ORDER BY parameter.ORDINAL_POSITION
               SEPARATOR ', '
           ) AS list
    FROM information_schema.PARAMETERS AS parameter
    WHERE (parameter.SPECIFIC_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') OR parameter.SPECIFIC_SCHEMA = DATABASE())
      -- Position zero is a function's return value, not an argument.
      AND parameter.ORDINAL_POSITION > 0
    GROUP BY parameter.SPECIFIC_SCHEMA, parameter.SPECIFIC_NAME
) AS argument
    ON argument.routine_schema = routine.ROUTINE_SCHEMA
   AND argument.specific_name = routine.SPECIFIC_NAME
WHERE (routine.ROUTINE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') OR routine.ROUTINE_SCHEMA = DATABASE())
  AND routine.ROUTINE_TYPE IN ('FUNCTION', 'PROCEDURE')
ORDER BY routine.ROUTINE_SCHEMA, routine.ROUTINE_NAME
"#;

    const BEFORE_SEQUENCES: &str = r#"
SELECT TABLE_SCHEMA AS schema_name,
       TABLE_NAME AS sequence_name
FROM information_schema.TABLES
WHERE TABLE_TYPE = 'SEQUENCE'
  AND TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys')
ORDER BY 1, 2
"#;

    #[test]
    fn listed_schemas_follow_relations_once_in_server_order_with_exact_names() {
        let mut schemas = Vec::new();
        add_schemas(&mut schemas, &["db".into(), "db".into()], None);
        let mut listed = vec!["hidden".to_string(); 20];
        listed.extend(["z", "db", "DB", "z", "a"].map(String::from));
        let names = ["a", "DB", "z"].map(String::from);
        add_schemas(&mut schemas, &listed, Some(&names));
        assert_eq!(
            schemas.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["db", "z", "DB", "a"]
        );
    }

    #[test]
    fn an_unfiltered_catalog_statement_is_byte_identical_to_the_one_before_the_filter() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            assert_eq!(relations_sql(engine, None), BEFORE_RELATIONS);
            assert_eq!(sizes_sql(engine, None), BEFORE_SIZES);
            assert_eq!(routines_sql(engine, None), BEFORE_ROUTINES);
            assert_eq!(sequences_sql(engine, None), BEFORE_SEQUENCES);
            for sql in [
                relations_sql(engine, None),
                sizes_sql(engine, None),
                routines_sql(engine, None),
                sequences_sql(engine, None),
            ] {
                assert!(!sql.contains("{only}"));
            }
        }
    }

    /// A subquery per routine rescans `PARAMETERS` for each on a server with no
    /// data dictionary: seven seconds for 900 routines on 5.6.
    #[test]
    fn a_routines_parameters_are_aggregated_once_and_joined_not_read_per_routine() {
        let names = ["app".to_string()];
        for names in [None, Some(&names[..])] {
            let sql = routines_sql(Engine::MySql, names);
            assert_eq!(sql.matches("information_schema.PARAMETERS").count(), 1);
            assert!(sql.contains("GROUP BY parameter.SPECIFIC_SCHEMA, parameter.SPECIFIC_NAME"));
            assert!(sql.contains("LEFT JOIN ("), "{sql}");
            let derived =
                &sql[sql.find("LEFT JOIN (").unwrap()..sql.find(") AS argument").unwrap()];
            assert!(
                !derived.contains("routine."),
                "a correlated predicate: {sql}"
            );
            assert!(!sql.contains('{'), "{sql}");
            if names.is_some() {
                assert!(sql.contains("AND parameter.SPECIFIC_SCHEMA IN ('app')"));
                assert!(sql.contains("AND routine.ROUTINE_SCHEMA IN ('app')"));
            }
        }
    }

    /// Before 8.0 `TABLE_TYPE` opens a table's definition file, so a read of
    /// every schema's relations opens every table on the server. Such a
    /// server's relations are read one schema at a time, by equality.
    #[test]
    fn a_server_without_a_data_dictionary_reads_one_schemas_relations_by_equality() {
        assert!(lists_lazily(Engine::MySql, (5, 6, 21)));
        assert!(lists_lazily(Engine::MySql, (5, 7, 44)));
        assert!(!lists_lazily(Engine::MySql, (8, 0, 0)));
        assert!(!lists_lazily(Engine::MariaDb, (5, 5, 5)));
        assert!(!lists_lazily(Engine::MariaDb, (10, 6, 0)));

        let sql = schema_relations_sql(Engine::MySql, "my'db");
        assert!(sql.contains("WHERE TABLE_SCHEMA = 'my''db'\n"), "{sql}");
        assert!(!sql.contains("NOT IN"), "{sql}");
        assert!(!sql.contains(" IN ('my"), "{sql}");
        assert!(!sql.contains('{'), "{sql}");
        // The same columns and kinds as the whole server's read.
        let every = relations_sql(Engine::MySql, None);
        assert_eq!(
            sql.split("WHERE").next(),
            every.split("WHERE").next(),
            "{sql}"
        );
    }

    #[test]
    fn only_the_matched_names_reach_the_statement_quoted_by_the_engine() {
        let names = ["a'b".to_string(), "c\\d".to_string()];
        let relations = relations_sql(Engine::MySql, Some(&names));
        assert!(
            relations.contains("AND TABLE_SCHEMA IN ('a''b', 'c\\\\d')"),
            "{relations}"
        );
        assert!(
            routines_sql(Engine::MySql, Some(&names)).contains("AND routine.ROUTINE_SCHEMA IN ("),
        );
        assert!(sizes_sql(Engine::MariaDb, Some(&names)).contains("AND TABLE_SCHEMA IN ("));
        assert!(sequences_sql(Engine::MariaDb, Some(&names)).contains("AND TABLE_SCHEMA IN ("));

        let matched = ["dbdelve_archive".to_string()];
        for sql in [
            relations_sql(Engine::MySql, Some(&matched)),
            sizes_sql(Engine::MySql, Some(&matched)),
            routines_sql(Engine::MySql, Some(&matched)),
            sequences_sql(Engine::MariaDb, Some(&matched)),
        ] {
            assert!(sql.contains("'dbdelve_archive'"), "{sql}");
            assert!(!sql.contains("dbdelve_arch*"), "{sql}");
            assert!(!sql.contains("{only}"), "{sql}");
        }
    }

    #[test]
    fn the_listing_a_filtered_catalog_counts_over_reads_with_the_schemas_predicate() {
        let predicate = "WHERE SCHEMA_NAME NOT IN {system} OR SCHEMA_NAME = DATABASE()";
        assert!(SCHEMAS_SQL.contains(predicate));
        assert!(CATALOG_DATABASES_SQL.contains(predicate));
        let listing = catalog_databases_sql();
        assert_eq!(listing.matches(SYSTEM_SCHEMAS).count(), 1, "{listing}");
        assert!(!listing.contains('{'), "{listing}");
    }

    /// The picker's list, the unfiltered tree and a filtered one count the
    /// same databases, so a filtered total never exceeds the unfiltered one.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_pickers_total_and_a_filtered_total_are_the_unfiltered_count() {
        use crate::db::{Include, Levels};

        for engine in [Engine::MySql, Engine::MariaDb] {
            let connection = live_profile(engine);
            let mut picker = connection
                .catalog_databases(engine)
                .expect("databases should list")
                .names;
            let drawn = |shown: &Shown| {
                let mut catalog = connection.catalog(shown).expect("catalog should read");
                catalog.merge(connection.routines(shown).expect("routines should read"));
                catalog
            };
            let unfiltered = drawn(&Shown::everything());
            let filtered = drawn(
                &Include {
                    databases: vec!["dbdelve_arch*".into()],
                    ..Include::default()
                }
                .resolve(Levels::DatabaseIsSchema, None, None),
            );

            assert_eq!(
                filtered.schemas.len() + filtered.left_out,
                unfiltered.schemas.len(),
                "{engine:?}"
            );
            let mut tree: Vec<_> = unfiltered.schemas.iter().map(|s| s.name.clone()).collect();
            picker.sort();
            tree.sort();
            assert_eq!(picker, tree, "{engine:?}");
            for system in ["information_schema", "mysql", "performance_schema", "sys"] {
                assert!(!picker.iter().any(|name| name == system), "{engine:?}");
            }
        }
    }

    #[test]
    fn the_in_list_keeps_the_server_order_and_each_listed_spelling_once() {
        let names = ["Zed".to_string(), "Ab".to_string(), "ab".to_string()];
        assert!(
            relations_sql(Engine::MySql, Some(&names)).contains("IN ('Zed', 'Ab', 'ab')"),
            "case-sensitive servers keep both spellings"
        );
    }

    /// One test over both servers: the filter is matched in Rust against the
    /// server's own listing, so only a listed name reaches a statement, and a
    /// match of nothing sends none (an empty `IN ()` is error 1064).
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_include_list_reads_only_the_listed_databases() {
        use crate::db::{Include, Levels};

        for engine in [Engine::MySql, Engine::MariaDb] {
            let connection = live(engine);
            let user_databases = connection
                .catalog_databases()
                .expect("databases should list")
                .names
                .len();
            let shown = |entries: &[&str]| {
                Include {
                    databases: entries.iter().map(|entry| (*entry).to_string()).collect(),
                    ..Include::default()
                }
                .resolve(Levels::DatabaseIsSchema, None, None)
            };

            let archive = shown(&["dbdelve_arch*"]);
            let catalog = connection.catalog(&archive).expect("catalog should load");
            let schema_names = catalog
                .schemas
                .iter()
                .map(|schema| schema.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(schema_names, ["dbdelve_archive"], "{engine:?}");
            assert_eq!(catalog.left_out, user_databases - 1, "{engine:?}");
            let routines = connection.routines(&archive).expect("routines should load");
            assert!(
                routines
                    .schemas
                    .iter()
                    .all(|schema| schema.name == "dbdelve_archive"),
                "{engine:?}"
            );
            let sequences = connection
                .sequences(&archive)
                .expect("sequences should load");
            assert!(
                sequences
                    .schemas
                    .iter()
                    .all(|schema| schema.name == "dbdelve_archive"),
                "{engine:?}"
            );
            let sizes = connection.sizes(&archive).expect("sizes should load");
            assert!(
                sizes.keys().all(|schema| schema == "dbdelve_archive"),
                "{engine:?}: {:?}",
                sizes.keys().collect::<Vec<_>>()
            );
            assert!(!sizes.is_empty(), "{engine:?}");

            let nothing = shown(&["no_such*"]);
            let catalog = connection
                .catalog(&nothing)
                .expect("a match of nothing is an empty catalog, not error 1064");
            assert!(catalog.schemas.is_empty(), "{engine:?}");
            assert_eq!(catalog.left_out, user_databases, "{engine:?}");
            assert!(
                connection
                    .routines(&nothing)
                    .expect("no routines statement is sent")
                    .schemas
                    .is_empty()
            );
            assert!(
                connection
                    .sizes(&nothing)
                    .expect("no sizes statement is sent")
                    .is_empty()
            );

            let all = connection
                .catalog(&Shown::everything())
                .expect("catalog should load");
            let all_names = all
                .schemas
                .iter()
                .map(|schema| schema.name.as_str())
                .collect::<Vec<_>>();
            assert!(all_names.contains(&"dbdelve_dev"), "{engine:?}");
            assert!(all_names.contains(&"dbdelve_archive"), "{engine:?}");
            assert_eq!(all.left_out, 0, "{engine:?}");
        }
    }

    /// A filter makes the sizes read list databases first; that listing must
    /// not queue on the user's connection behind a statement holding it.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_filtered_sizes_read_answers_while_a_statement_holds_the_users_connection() {
        use crate::db::{Include, Levels};

        /// How long the user's statement holds the connection.
        const HELD_FOR: Duration = Duration::from_secs(10);
        /// How long the sizes read may take; well under `HELD_FOR`.
        const ANSWER_WITHIN: Duration = Duration::from_secs(5);

        for engine in [Engine::MySql, Engine::MariaDb] {
            let connection = live(engine);
            let observer = live(engine);
            let id = connection.connection_id;
            let sleeper = connection.clone();
            let holding = std::thread::spawn(move || {
                let _ = sleeper.query(
                    &format!("SELECT SLEEP({})", HELD_FOR.as_secs()),
                    Fetch::default(),
                );
            });

            // The processlist, not a fixed sleep, says the statement is running.
            let polled = Instant::now();
            loop {
                let running = observer
                    .query(
                        &format!(
                            "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                             WHERE ID = {id} AND COMMAND = 'Query'"
                        ),
                        Fetch::default(),
                    )
                    .expect("the processlist should read");
                if running.rows != vec![vec![Some("0".into())]] {
                    break;
                }
                assert!(
                    polled.elapsed() < Duration::from_secs(5),
                    "{engine:?}: the user's statement never started"
                );
                std::thread::sleep(Duration::from_millis(50));
            }

            let archive = Include {
                databases: vec!["dbdelve_arch*".into()],
                ..Include::default()
            }
            .resolve(Levels::DatabaseIsSchema, None, None);
            let started = Instant::now();
            let sizes = connection.sizes(&archive);
            let elapsed = started.elapsed();
            let still_holding = !holding.is_finished();

            observer
                .query(&format!("KILL QUERY {id}"), Fetch::default())
                .expect("the sleeping statement should be killed");
            holding.join().expect("the sleeping statement should end");

            assert!(sizes.is_ok(), "{engine:?}: {sizes:?}");
            assert!(
                elapsed < ANSWER_WITHIN,
                "{engine:?}: sizes waited {elapsed:?} on the user's connection"
            );
            assert!(still_holding, "{engine:?}: the user's statement had ended");
        }
    }

    fn probed(columns: &[(Option<&str>, Option<&str>)]) -> Vec<ProbedColumn> {
        columns
            .iter()
            .map(|(table, column)| ProbedColumn {
                name: column.unwrap_or("?").to_string(),
                type_name: "int".to_string(),
                schema: table.map(|_| "dbdelve_dev".to_string()),
                table: table.map(str::to_string),
                column: column.map(str::to_string),
                binary: false,
            })
            .collect()
    }

    #[test]
    fn a_url_fills_the_fields_without_inventing_a_port() {
        let config =
            config_from_url("mysql://person%40example.com:pa%20ss@db.example.test/dbdelve_test")
                .unwrap();

        assert_eq!(
            config,
            ServerConfig {
                host: "db.example.test".into(),
                port: None,
                database: "dbdelve_test".into(),
                // Cloud IAM usernames are email addresses, and a password may
                // contain anything a URL can encode.
                user: "person@example.com".into(),
                password: "pa ss".into(),
                ..ServerConfig::default()
            }
        );
        assert_eq!(
            config_from_url("mysql://someone@db.example.test:3307/dbdelve_test")
                .unwrap()
                .port,
            Some(3307)
        );
    }

    #[test]
    fn a_url_carries_the_two_keys_dbdelve_owns() {
        let config = config_from_url(
            "mysql://someone@db.example.test/dbdelve_test\
             ?sslmode=verify-full&sslrootcert=/tmp/rds.pem",
        )
        .unwrap();

        assert_eq!(config.sslmode, SslMode::VerifyFull);
        assert_eq!(config.root_certificate.as_deref(), Some("/tmp/rds.pem"));
    }

    #[test]
    fn a_url_missing_a_part_or_carrying_an_unknown_one_says_which() {
        for (url, expected) in [
            ("mysql://db.example.test/dbdelve_test", "username"),
            (
                "mysql://someone@db.example.test/dbdelve_test?charset=utf8",
                "charset",
            ),
            (
                "mysql://someone@db.example.test/dbdelve_test?sslmode=allow",
                "allow",
            ),
        ] {
            let error = config_from_url(url).unwrap_err();
            assert!(error.contains(expected), "{url} said: {error}");
        }
    }

    #[test]
    fn a_url_without_a_database_leaves_it_blank() {
        let config = config_from_url("mysql://someone@db.example.test/").unwrap();
        assert_eq!(config.database, "");
    }

    #[test]
    fn every_rung_gets_the_checks_it_asked_for() {
        // Hard rule 6 in code. `disable` builds nothing, the two middle rungs
        // encrypt without checking who answered, and the two verifying rungs
        // switch the checks back on -- `verify-ca` keeping only the hostname
        // check off, which is the whole difference between it and `verify-full`.
        let server = |sslmode| ServerConfig {
            sslmode,
            root_certificate: Some("/tmp/rds.pem".into()),
            ..ServerConfig::default()
        };

        assert!(ssl_options(&server(SslMode::Disable)).is_none());
        for mode in [SslMode::Prefer, SslMode::Require] {
            let options = ssl_options(&server(mode)).expect("a connector is built");
            assert!(options.accept_invalid_certs(), "{mode:?}");
            assert!(options.skip_domain_validation(), "{mode:?}");
        }

        let verify_ca = ssl_options(&server(SslMode::VerifyCa)).expect("a connector is built");
        assert!(!verify_ca.accept_invalid_certs());
        assert!(verify_ca.skip_domain_validation());

        let verify_full = ssl_options(&server(SslMode::VerifyFull)).expect("a connector is built");
        assert!(!verify_full.accept_invalid_certs());
        assert!(!verify_full.skip_domain_validation());
    }

    #[test]
    fn an_encrypted_attempt_never_moves_to_the_unix_socket() {
        let prefers_socket = |tls| {
            ::mysql::Opts::from(over(OptsBuilder::new().prefer_socket(true), tls))
                .get_prefer_socket()
        };
        let tls = ssl_options(&ServerConfig {
            sslmode: SslMode::Require,
            ..ServerConfig::default()
        });
        assert!(!prefers_socket(tls));
        assert!(prefers_socket(None));
    }

    #[test]
    fn only_an_encrypted_attempt_may_answer_in_cleartext() {
        let cleartext = |sslmode| {
            let tls = ssl_options(&ServerConfig {
                sslmode,
                ..ServerConfig::default()
            });
            let opened = |tls| {
                ::mysql::Opts::from(over(OptsBuilder::new(), tls)).get_enable_cleartext_plugin()
            };
            // The second is `prefer`'s plaintext retry.
            (opened(tls), opened(None))
        };
        assert_eq!(cleartext(SslMode::Disable), (false, false));
        for mode in [
            SslMode::Prefer,
            SslMode::Require,
            SslMode::VerifyCa,
            SslMode::VerifyFull,
        ] {
            assert_eq!(cleartext(mode), (true, false), "{mode:?}");
        }
    }

    #[test]
    fn a_refused_cleartext_password_says_to_require_encryption() {
        use ::mysql::DriverError::{CleartextPluginDisabled, UnknownAuthPlugin};
        let server = ServerConfig::default();
        for refused in [
            UnknownAuthPlugin("mysql_clear_password".into()),
            CleartextPluginDisabled,
        ] {
            let message = connect_error(&::mysql::Error::DriverError(refused), &server).message;
            assert!(message.contains("Encryption set to Require"), "{message}");
        }
        let other = UnknownAuthPlugin("auth_gssapi_client".into());
        assert!(
            !connect_error(&::mysql::Error::DriverError(other), &server)
                .message
                .contains("Encryption")
        );
    }

    #[test]
    fn prefer_shows_the_encrypted_error_unless_the_server_refused_tls() {
        use ::mysql::DriverError::{TlsNotSupported, UnknownAuthPlugin};
        let cleartext =
            || ::mysql::Error::DriverError(UnknownAuthPlugin("mysql_clear_password".into()));
        let denied = || {
            ::mysql::Error::MySqlError(::mysql::MySqlError {
                state: "28000".into(),
                message: "Access denied".into(),
                code: 1045,
            })
        };
        let refused = || {
            ::mysql::Error::DriverError(::mysql::DriverError::CouldNotConnect(Some((
                "127.0.0.1".into(),
                "refused".into(),
                std::io::ErrorKind::ConnectionRefused,
            ))))
        };

        assert!(matches!(
            after_prefer(denied(), cleartext()),
            ::mysql::Error::MySqlError(ref error) if error.code == 1045
        ));
        assert!(wants_cleartext(&after_prefer(
            ::mysql::Error::DriverError(TlsNotSupported),
            cleartext(),
        )));
        assert!(matches!(
            after_prefer(denied(), refused()),
            ::mysql::Error::MySqlError(_)
        ));
        assert!(matches!(
            after_prefer(::mysql::Error::DriverError(TlsNotSupported), denied()),
            ::mysql::Error::MySqlError(_)
        ));
    }

    #[test]
    fn sole_table_needs_one_table_and_at_least_one() {
        assert_eq!(
            sole_table(&probed(&[(Some("accounts"), Some("id")), (None, None)])),
            Some(("dbdelve_dev".into(), "accounts".into()))
        );
        assert_eq!(
            sole_table(&probed(&[
                (Some("accounts"), Some("id")),
                (Some("locations"), Some("id")),
            ])),
            None
        );
        assert_eq!(sole_table(&probed(&[(None, None)])), None);
        assert_eq!(sole_table(&[]), None);
    }

    #[test]
    fn an_edit_target_names_real_columns_and_locates_the_whole_key() {
        // The grid holds the aliases the user typed; an UPDATE has to name the
        // columns the table actually has. A computed column has none.
        let target = resolve_edit_target(
            &probed(&[
                (Some("accounts"), Some("id")),
                (None, None),
                (Some("accounts"), Some("name")),
            ]),
            "dbdelve_dev",
            "accounts",
            &["id".to_string()],
        )
        .expect("one table with its key present is editable");

        assert_eq!(target.schema, "dbdelve_dev");
        assert_eq!(
            target.columns,
            vec![Some("id".to_string()), None, Some("name".to_string())]
        );
        assert_eq!(target.keys, vec![0]);
    }

    #[test]
    fn a_self_join_is_not_editable() {
        // `org_table` is the same on both sides and the alias is not reported,
        // so `sole_table` sees one table and the key resolves to the first
        // side -- an edit typed on b.name would be written at a's id.
        assert_eq!(
            resolve_edit_target(
                &probed(&[
                    (Some("accounts"), Some("id")),
                    (Some("accounts"), Some("name")),
                    (Some("accounts"), Some("name")),
                ]),
                "dbdelve_dev",
                "accounts",
                &["id".to_string()],
            ),
            None
        );
    }

    #[test]
    fn a_result_set_missing_part_of_the_key_is_not_editable() {
        // Half a composite key matches more rows than the one on screen, and no
        // key at all matches every row in the table.
        assert_eq!(
            resolve_edit_target(
                &probed(&[(Some("t"), Some("left_id")), (Some("t"), Some("label"))]),
                "dbdelve_dev",
                "t",
                &["left_id".to_string(), "right_id".to_string()],
            ),
            None
        );
        assert_eq!(
            resolve_edit_target(
                &probed(&[(Some("t"), Some("label"))]),
                "dbdelve_dev",
                "t",
                &[],
            ),
            None
        );
    }

    fn keyless(columns: &[(&str, &str, bool)]) -> Vec<TableColumn> {
        columns
            .iter()
            .map(|(name, data_type, generated)| TableColumn {
                name: (*name).to_string(),
                data_type: (*data_type).to_string(),
                generated: *generated,
                zoned: false,
            })
            .collect()
    }

    /// A `timestamp` renders in the session's time zone, so under one with
    /// daylight saving the hour that repeats names two instants by one text:
    /// such a table is read-only unless the zone is a fixed offset.
    #[test]
    fn a_timestamp_under_a_zone_with_daylight_saving_is_not_matched_by_its_value() {
        let catalog = |session: &str| QueryResult {
            columns: [
                "column_name",
                "data_type",
                "is_generated",
                "session_time_zone",
                "system_time_zone",
            ]
            .map(|name| Column {
                name: name.into(),
                data_type: None,
            })
            .into(),
            rows: vec![
                crate::db::Row::new([
                    Some("bird"),
                    Some("varchar"),
                    Some("no"),
                    Some(session),
                    Some("CET"),
                ])
                .unwrap(),
                crate::db::Row::new([
                    Some("at"),
                    Some("timestamp"),
                    Some("no"),
                    Some(session),
                    Some("CET"),
                ])
                .unwrap(),
            ],
            ..QueryResult::default()
        };
        let resolve = |session: &str| {
            let columns = table_columns(&catalog(session)).expect("two columns");
            let probed = probed(&[
                (Some("sightings"), Some("bird")),
                (Some("sightings"), Some("at")),
            ]);
            resolve_keyless_target(&probed, "dbdelve_dev", "sightings", &columns)
        };
        let (target, reason) = resolve("SYSTEM");
        assert!(target.is_none());
        assert_eq!(
            reason.as_deref(),
            Some(
                "A table without a primary key is edited by matching every column, and at \
                 (timestamp) cannot be matched by its value under a session time zone that \
                 is not a fixed offset."
            )
        );
        let (target, reason) = resolve("+05:30");
        assert!(target.is_some(), "{reason:?}");
    }

    /// `SYSTEM` is the default zone on both servers, and a server running on
    /// UTC renders every instant by one text.
    #[test]
    fn a_system_session_zone_is_fixed_only_where_the_server_runs_on_utc() {
        assert!(fixed_time_zone("SYSTEM", "UTC"));
        assert!(!fixed_time_zone("SYSTEM", "GMT"));
        assert!(!fixed_time_zone("SYSTEM", "CET"));
        assert!(fixed_time_zone("UTC", "CET"));
        assert!(fixed_time_zone("+00:00", "CET"));
        assert!(fixed_time_zone("-03:30", "CET"));
        assert!(!fixed_time_zone("Europe/Paris", "UTC"));
        assert!(!fixed_time_zone("+5:30", "UTC"));
    }

    /// A result over `sightings` carrying these columns, in this order.
    fn sightings(columns: &[&str]) -> Vec<ProbedColumn> {
        probed(
            &columns
                .iter()
                .map(|column| (Some("sightings"), Some(*column)))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn a_table_without_a_primary_key_is_matched_by_every_column_or_read_only_with_a_reason() {
        use crate::db::RowMatch;
        let table = keyless(&[
            ("bird", "varchar", false),
            ("place", "text", false),
            ("seen", "int", false),
            ("weight", "double", false),
            ("at", "datetime", false),
        ]);
        let whole = sightings(&["bird", "place", "seen", "weight", "at"]);
        let (target, reason) = resolve_keyless_target(&whole, "dbdelve_dev", "sightings", &table);
        let target = target.expect("every column is of a listed type");
        assert_eq!(target.schema, "dbdelve_dev");
        assert_eq!(target.table, "sightings");
        assert_eq!(target.keys, [0, 1, 2, 3, 4]);
        assert_eq!(
            target.columns,
            ["bird", "place", "seen", "weight", "at"].map(|name| Some(name.to_string()))
        );
        assert_eq!(target.row_match, RowMatch::EveryColumn { fixed: vec![] });
        assert_eq!(reason, None);

        // Table order, whatever order the result lists them in.
        let (reordered, _) = resolve_keyless_target(
            &sightings(&["place", "bird", "seen", "weight", "at"]),
            "dbdelve_dev",
            "sightings",
            &table,
        );
        assert_eq!(reordered.expect("reordered").keys, [1, 0, 2, 3, 4]);

        // A column the server computes is matched and never set.
        let (computed, _) = resolve_keyless_target(
            &sightings(&["bird", "place", "label"]),
            "dbdelve_dev",
            "sightings",
            &keyless(&[
                ("bird", "varchar", false),
                ("place", "varchar", false),
                ("label", "varchar", true),
            ]),
        );
        assert_eq!(
            computed.expect("a computed column is matched").row_match,
            RowMatch::EveryColumn { fixed: vec![2] }
        );

        let refused = |column: &str| {
            Some(format!(
                "A table without a primary key is edited by matching every column, \
                 and {column} cannot be matched by its value."
            ))
        };
        // FLOAT and JSON find nothing by `=` against their own text; the rest are
        // types no test matched.
        for data_type in [
            "float",
            "json",
            "bit",
            "geometry",
            "point",
            "blob",
            "binary",
            "varbinary",
            "tinyblob",
            "mediumblob",
            "longblob",
            "vector",
            "null",
            "",
        ] {
            let (target, reason) = resolve_keyless_target(
                &sightings(&["bird", "shape"]),
                "dbdelve_dev",
                "sightings",
                &keyless(&[("bird", "varchar", false), ("shape", data_type, false)]),
            );
            assert!(target.is_none(), "{data_type}");
            assert_eq!(
                reason,
                refused(&format!("shape ({data_type})")),
                "{data_type}"
            );
        }
        for data_type in [
            "tinyint",
            "smallint",
            "mediumint",
            "int",
            "bigint",
            "decimal",
            "double",
            "char",
            "varchar",
            "tinytext",
            "text",
            "mediumtext",
            "longtext",
            "date",
            "time",
            "datetime",
            "timestamp",
            "year",
            "enum",
            "set",
        ] {
            let (target, reason) = resolve_keyless_target(
                &sightings(&["one"]),
                "dbdelve_dev",
                "sightings",
                &keyless(&[("one", data_type, false)]),
            );
            assert!(target.is_some(), "{data_type}");
            assert_eq!(reason, None, "{data_type}");
        }

        // A column the result leaves out would be left out of the WHERE.
        let (target, reason) =
            resolve_keyless_target(&sightings(&["bird"]), "dbdelve_dev", "sightings", &table);
        assert!(target.is_none());
        assert_eq!(
            reason,
            Some(
                "A table without a primary key is edited by matching every column, \
                 and place is not in the result."
                    .to_string()
            )
        );
        // Computed beside real columns, and a self-join, are no table's rows.
        let one = keyless(&[("bird", "varchar", false)]);
        assert_eq!(
            resolve_keyless_target(
                &probed(&[(Some("sightings"), Some("bird")), (None, None)]),
                "dbdelve_dev",
                "sightings",
                &one,
            ),
            (None, None)
        );
        assert_eq!(
            resolve_keyless_target(
                &sightings(&["bird", "bird"]),
                "dbdelve_dev",
                "sightings",
                &one
            ),
            (None, None)
        );
    }

    #[test]
    fn a_tunnelled_connection_dials_the_tunnel_and_never_a_local_socket() {
        let opts: ::mysql::Opts = base_options(
            &ServerConfig::default(),
            Some("127.0.0.1:40000".parse().unwrap()),
        )
        .into();
        assert_eq!(opts.get_ip_or_hostname(), "127.0.0.1");
        assert_eq!(opts.get_tcp_port(), 40000);
        assert!(!opts.get_prefer_socket());
    }

    #[test]
    fn a_name_whose_first_address_refuses_is_tried_at_its_others() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listening = listener.local_addr().unwrap();
        // Hanging up is enough: the handshake then fails as something other
        // than a refusal, which only reaching the listener can cause.
        let reached = std::thread::spawn(move || listener.accept().is_ok());
        let at = |address| Conn::new(base_options(&ServerConfig::default(), Some(address)));
        let first = at(closed).expect_err("nothing listens on a closed port");
        assert!(unusable_address(&first), "{first}");

        let error = on_any_address(vec![closed, listening], first, at)
            .expect_err("the listener speaks no MySQL");
        assert!(!unusable_address(&error), "{error}");
        assert!(reached.join().unwrap());
    }

    #[test]
    fn an_address_dialled_for_a_name_never_switches_to_a_local_socket() {
        let server = ServerConfig {
            host: "db.example.test".into(),
            ..ServerConfig::default()
        };
        let opts: ::mysql::Opts = session_options(
            &server,
            Engine::MySql,
            Some("127.0.0.1:3306".parse().unwrap()),
        )
        .into();
        assert_eq!(opts.get_ip_or_hostname(), "127.0.0.1");
        assert!(!opts.get_prefer_socket());
    }

    #[test]
    fn a_cancel_dials_the_address_its_session_reached() {
        let server = ServerConfig {
            host: "db.example.test".into(),
            ..ServerConfig::default()
        };
        let reached = "192.0.2.7:3307".parse().unwrap();
        let opts: ::mysql::Opts = cancel_options(
            &server,
            Engine::MySql,
            dialled(None, Some(reached)).unwrap(),
        )
        .into();
        assert_eq!(opts.get_ip_or_hostname(), "192.0.2.7");
        assert_eq!(opts.get_tcp_port(), 3307);
        assert!(!opts.get_prefer_socket());
    }

    #[test]
    fn a_refused_connect_names_the_endpoint() {
        let server = ServerConfig {
            host: "db.example.test".into(),
            port: Some(3307),
            ..ServerConfig::default()
        };
        let refused = ::mysql::Error::DriverError(::mysql::DriverError::CouldNotConnect(Some((
            "db.example.test:3307".into(),
            "Connection refused (os error 111)".into(),
            std::io::ErrorKind::ConnectionRefused,
        ))));
        assert_eq!(
            connect_error(&refused, &server).message,
            "Connection refused: nothing is listening on db.example.test:3307"
        );
    }

    #[test]
    fn driver_properties_ride_the_options() {
        let opts = |properties| -> ::mysql::Opts {
            base_options(
                &ServerConfig {
                    properties,
                    ..ServerConfig::default()
                },
                None,
            )
            .into()
        };
        let set = opts(crate::db::Properties {
            application_name: Some("billing".into()),
            connect_timeout: Some(5),
        });
        assert_eq!(
            set.get_connect_attrs()
                .and_then(|attrs| attrs.get("program_name"))
                .map(String::as_str),
            Some("billing")
        );
        assert_eq!(set.get_tcp_connect_timeout(), Some(Duration::from_secs(5)));
        // Nothing set is as it was: the driver's own attributes, a ten-second dial.
        let bare = opts(crate::db::Properties::default());
        assert!(
            bare.get_connect_attrs()
                .is_none_or(|attrs| !attrs.contains_key("program_name")),
            "DBDelve names no program of its own"
        );
        assert_eq!(
            bare.get_tcp_connect_timeout(),
            Some(Duration::from_secs(10))
        );
        // The init channel is not touched.
        assert!(set.get_init().is_empty());
    }

    #[test]
    fn verify_full_through_a_tunnel_is_refused_before_ssh_starts() {
        let server = ServerConfig {
            host: "db.example.test".into(),
            sslmode: SslMode::VerifyFull,
            // Nothing that resolves: starting ssh at all would fail differently.
            ssm: None,
            ssh: Some(crate::db::SshTunnel {
                host: "dbdelve-nowhere.invalid".into(),
                ..crate::db::SshTunnel::default()
            }),
            ..ServerConfig::default()
        };
        let Err(error) = Connection::open(&server, Engine::MySql) else {
            panic!("verify-full through a tunnel connected");
        };
        assert!(
            error.message.starts_with(
                "sslmode=verify-full cannot be honoured through an SSH tunnel on MySQL"
            ),
            "{}",
            error.message
        );
    }

    #[test]
    fn ssm_does_not_weaken_mysql_hostname_verification() {
        for (server, phrase) in [
            (
                ServerConfig {
                    host: "db.example.test".into(),
                    sslmode: SslMode::VerifyFull,
                    ssm: Some(crate::db::SsmTunnel {
                        target: "i-0123456789abcdef0".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                "cannot be honoured through an SSM tunnel",
            ),
            (
                ServerConfig {
                    host: "localhost".into(),
                    sslmode: SslMode::VerifyFull,
                    kubernetes: Some(crate::db::k8s::test_tunnel()),
                    ..Default::default()
                },
                "cannot be honoured through a Kubernetes port forward on MySQL",
            ),
        ] {
            let error = Connection::open(&server, Engine::MySql).err().unwrap();
            assert!(error.message.contains(phrase), "{}", error.message);
        }
    }

    #[test]
    fn a_proxy_does_not_weaken_mysql_hostname_verification() {
        let server = ServerConfig {
            host: "db.example.test".into(),
            sslmode: SslMode::VerifyFull,
            proxy: Some(crate::db::proxy::Proxy {
                host: "127.0.0.1".into(),
                port: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        let error = Connection::open(&server, Engine::MySql).err().unwrap();
        assert!(
            error
                .message
                .starts_with("sslmode=verify-full cannot be honoured through a proxy on MySQL"),
            "{}",
            error.message
        );
    }

    #[test]
    fn the_cancel_connection_is_bounded_and_carries_no_init_statement() {
        // The bug this guards: a cancel that reuses the query connection's
        // options has no read/write timeout and runs an init statement it has
        // no use for, so it can hang a thread forever instead of failing fast.
        let server = ServerConfig {
            statement_timeout: 5,
            ..ServerConfig::default()
        };
        let opts: ::mysql::Opts = cancel_options(&server, Engine::MySql, None).into();

        let timeout = Some(Duration::from_secs(CANCEL_TIMEOUT_SECONDS));
        assert_eq!(opts.get_read_timeout(), timeout.as_ref());
        assert_eq!(opts.get_write_timeout(), timeout.as_ref());
        assert!(opts.get_init().is_empty());
    }

    #[test]
    fn a_placeholder_inside_a_name_is_not_replaced_again() {
        assert_eq!(
            structure_sql(
                "WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {relation}",
                "a{relation}",
                "; DROP TABLE t; --",
            ),
            "WHERE TABLE_SCHEMA = 'a{relation}' AND TABLE_NAME = '; DROP TABLE t; --'"
        );
    }

    #[test]
    fn a_table_found_without_transactions_is_named_in_the_refusal() {
        let column = |name: &str| Column {
            name: name.into(),
            data_type: None,
        };
        let found = QueryResult {
            columns: vec![column("column_name"), column("untransactional_engine")],
            rows: crate::db::rows(vec![
                vec![Some("id".into()), Some("MyISAM".into())],
                vec![Some("tenant".into()), Some("MyISAM".into())],
            ]),
            ..QueryResult::default()
        };
        assert!(untransactional_reason(&found).is_some_and(|reason| reason.contains("MyISAM")));
        assert_eq!(primary_key_columns(&found), ["id", "tenant"]);
        let transactional = QueryResult {
            rows: crate::db::rows(vec![vec![Some("id".into()), None]]),
            ..found.clone()
        };
        assert_eq!(untransactional_reason(&transactional), None);
        assert_eq!(primary_key_columns(&transactional), ["id"]);
    }

    #[test]
    fn a_table_with_no_primary_key_comes_back_as_one_row_with_no_column() {
        let column = |name: &str| Column {
            name: name.into(),
            data_type: None,
        };
        let keyless = QueryResult {
            columns: vec![column("column_name"), column("untransactional_engine")],
            rows: crate::db::rows(vec![vec![None, None]]),
            ..QueryResult::default()
        };
        assert_eq!(untransactional_reason(&keyless), None);
        assert!(primary_key_columns(&keyless).is_empty());
    }

    #[test]
    fn index_sql_reads_the_expression_column_only_when_the_server_has_it() {
        let with = structure_indexes_sql(true);
        let without = structure_indexes_sql(false);
        assert!(with.contains("COALESCE(COLUMN_NAME, EXPRESSION)"));
        assert!(!without.contains("EXPRESSION"));
        assert!(!with.contains("{key_name}") && !without.contains("{key_name}"));
        assert!(!with.contains("/*!") && !without.contains("/*!"));
    }

    #[test]
    fn column_sql_reads_the_generation_expression_only_when_the_server_has_it() {
        let with = structure_columns_sql(true);
        let without = structure_columns_sql(false);
        assert!(with.contains("GENERATION_EXPRESSION"));
        assert!(!without.contains("GENERATION_EXPRESSION"));
        assert!(!with.contains("{generated}") && !without.contains("{generated}"));
    }

    #[test]
    fn literal_defaults_that_look_generated_are_writable_on_both_metadata_paths() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            for literal in [
                "VIRTUAL GENERATED",
                "STORED GENERATED",
                "AUTO_INCREMENT",
                "GENERATED ALWAYS AS (1)",
            ] {
                let mut result = described(&["Field", "Type", "Null", "Default", "Extra"]).unwrap();
                result.rows = crate::db::rows(vec![vec![
                    Some("label".into()),
                    Some("varchar(50)".into()),
                    Some("YES".into()),
                    Some(literal.into()),
                    Some(String::new()),
                ]]);
                let columns = assemble_mysql_columns(engine, &result).unwrap();
                assert!(!engine.generates(&columns[0]), "{literal}");
                assert_eq!(columns[0].default, Some(engine.quote_literal(literal)));
            }
            let mut result = described(&[
                "Field",
                "Type",
                "Null",
                "Default",
                "Extra",
                "generation_expression",
            ])
            .unwrap();
            result.rows = crate::db::rows(vec![vec![
                Some("derived".into()),
                Some("int".into()),
                Some("YES".into()),
                None,
                Some("STORED GENERATED".into()),
                Some("1 + 2".into()),
            ]]);
            let columns = assemble_mysql_columns(engine, &result).unwrap();
            assert!(engine.spec().computes(&columns[0]));
            assert_eq!(
                columns[0].default.as_deref(),
                Some("GENERATED ALWAYS AS (1 + 2)")
            );
        }
    }

    fn described(names: &[&str]) -> Result<QueryResult, DbError> {
        Ok(QueryResult {
            columns: names
                .iter()
                .map(|name| Column {
                    name: (*name).into(),
                    data_type: None,
                })
                .collect(),
            ..QueryResult::default()
        })
    }

    #[test]
    fn column_probe_finds_the_column_in_any_case() {
        for name in ["EXPRESSION", "expression", "Expression"] {
            assert_eq!(
                column_probe(described(&["TABLE_NAME", name]), "EXPRESSION"),
                Some(true)
            );
        }
        assert_eq!(
            column_probe(described(&["TABLE_NAME", "COLUMN_NAME"]), "EXPRESSION"),
            Some(false)
        );
        assert_eq!(column_probe(described(&[]), "EXPRESSION"), Some(false));
    }

    #[test]
    fn a_failed_probe_is_unknown() {
        assert_eq!(
            column_probe(Err(plain_error("down".into())), "EXPRESSION"),
            None
        );
    }

    #[test]
    fn a_failure_ahead_of_the_implicit_commit_keeps_the_transaction_open() {
        let procedure = "CREATE PROCEDURE p() BEGIN SELEC 1; END";
        for engine in [Engine::MySql, Engine::MariaDb] {
            assert!(kept_open(engine, procedure, 1064), "{engine:?}");
            assert!(!kept_open(engine, procedure, 1304), "{engine:?}");
            assert!(!kept_open(engine, "CREATE TABLE t (a INT)", 1050));
            assert!(!kept_open(engine, "ALTER TABLE t ADD COLUMN a INT", 1060));
            assert!(!kept_open(engine, "CREATE TABLE t (a INT)", 1142));
            // A first statement that commits nothing stops the submission
            // before the one that would.
            let ahead = "UPDATE t SET a = 1; CREATE TABLE u (a INT)";
            assert!(kept_open(engine, ahead, 1146), "{engine:?}");
            assert!(!kept_open(engine, ahead, ER_LOCK_DEADLOCK), "{engine:?}");
            assert!(!kept_open(engine, "COMMIT", 1180), "{engine:?}");
            assert!(!kept_open(engine, "SELEC 1", 1064), "{engine:?}");
        }
    }

    #[test]
    fn a_failed_probe_is_asked_again_and_an_answer_is_kept() {
        let cell = OnceLock::new();
        assert!(!cached_probe(&cell, || None));
        assert!(cell.get().is_none());
        assert!(cached_probe(&cell, || Some(true)));
        assert!(cached_probe(&cell, || panic!("answered already")));

        let negative = OnceLock::new();
        assert!(!cached_probe(&negative, || Some(false)));
        assert!(!cached_probe(&negative, || panic!("answered already")));
    }

    #[test]
    fn indexes_assemble_when_a_functional_key_part_has_no_column_name() {
        let result = QueryResult {
            columns: ["object_name", "non_unique", "column_name", "key_part"]
                .iter()
                .map(|name| Column {
                    name: (*name).into(),
                    data_type: None,
                })
                .collect(),
            rows: crate::db::rows(vec![
                vec![
                    Some("by_lower".into()),
                    Some("1".into()),
                    None,
                    Some("(expression)".into()),
                ],
                vec![
                    Some("by_lower".into()),
                    Some("1".into()),
                    Some("id".into()),
                    Some("id".into()),
                ],
            ]),
            ..QueryResult::default()
        };
        let indexes = assemble_indexes(&result).unwrap();
        assert_eq!(indexes[0].columns, ["(expression)", "id"]);
        assert_eq!(indexes[0].definition, "INDEX (id)");
    }

    #[test]
    fn metadata_sql_chosen_by_engine_and_version() {
        let show_cases = [(Engine::MySql, (5, 6, 21)), (Engine::MySql, (5, 7, 44))];
        let info_schema_cases = [
            (Engine::MySql, (8, 0, 36)),
            (Engine::MariaDb, (10, 0, 38)),
            (Engine::MariaDb, (10, 5, 23)),
        ];

        for (engine, version) in show_cases {
            assert!(
                uses_show_metadata(engine, version),
                "{engine:?} {version:?} should use SHOW metadata"
            );
            let catalog = schema_relations_query(engine, version, "shop");
            assert_eq!(catalog, "SHOW FULL TABLES FROM `shop`");
            assert!(!catalog.contains("information_schema"));

            let columns = structure_columns_query(engine, version, false, "shop", "orders");
            assert_eq!(columns, "SHOW FULL COLUMNS FROM `shop`.`orders`");

            let indexes = structure_indexes_query(engine, version, false, "shop", "orders");
            assert_eq!(indexes, "SHOW INDEX FROM `shop`.`orders`");

            let status = table_engine_query(engine, version, "shop", "orders");
            assert_eq!(
                status,
                "SHOW TABLE STATUS FROM `shop` WHERE Name = _utf8 X'6F7264657273'"
            );
        }

        for (engine, version) in info_schema_cases {
            assert!(
                !uses_show_metadata(engine, version),
                "{engine:?} {version:?} should keep information_schema"
            );
            assert!(
                schema_relations_query(engine, version, "shop")
                    .contains("information_schema.TABLES"),
                "{engine:?} {version:?}"
            );
            assert!(
                structure_columns_query(engine, version, false, "shop", "orders")
                    .contains("information_schema.COLUMNS"),
                "{engine:?} {version:?}"
            );
            assert!(
                structure_indexes_query(engine, version, false, "shop", "orders")
                    .contains("information_schema.STATISTICS"),
                "{engine:?} {version:?}"
            );
            assert!(
                table_engine_query(engine, version, "shop", "orders")
                    .contains("information_schema.TABLES"),
                "{engine:?} {version:?}"
            );
        }

        // Backticks inside identifiers are doubled, and the table is named by
        // its bytes: a backslash reads differently under NO_BACKSLASH_ESCAPES.
        assert_eq!(show_tables_sql("my`db"), "SHOW FULL TABLES FROM `my``db`");
        assert_eq!(
            show_columns_sql("my`db", "a`b"),
            "SHOW FULL COLUMNS FROM `my``db`.`a``b`"
        );
        assert_eq!(
            show_index_sql("my`db", "a`b"),
            "SHOW INDEX FROM `my``db`.`a``b`"
        );
        assert_eq!(
            show_table_status_sql("my`db", Some("a_b%c\\d'e")),
            "SHOW TABLE STATUS FROM `my``db` WHERE Name = _utf8 X'615F6225635C642765'"
        );
    }

    #[test]
    fn a_timeout_kill_never_outlives_its_statement() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        // Over before the limit: nothing is sent.
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        drop(Deadline::arm(Duration::from_millis(20), move || {
            flag.store(true, Ordering::SeqCst)
        }));
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !fired.load(Ordering::SeqCst),
            "a kill went after the statement ended"
        );

        // Over while the kill is on its way: the drop, and so the session's
        // release, waits until it has landed.
        let landed = Arc::new(AtomicBool::new(false));
        let flag = landed.clone();
        let deadline = Deadline::arm(Duration::from_millis(1), move || {
            std::thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(40));
        drop(deadline);
        assert!(
            landed.load(Ordering::SeqCst),
            "the session was let go mid-kill"
        );
    }

    #[test]
    fn show_metadata_assemblers_handle_tables_columns_indexes_engines_and_sizes() {
        let cols = |names: &[&str]| {
            names
                .iter()
                .map(|name| Column {
                    name: (*name).into(),
                    data_type: None,
                })
                .collect::<Vec<_>>()
        };

        let tables = QueryResult {
            columns: cols(&["Tables_in_shop", "Table_type"]),
            rows: crate::db::rows(vec![
                vec![Some("z_view".into()), Some("VIEW".into())],
                vec![Some("orders".into()), Some("BASE TABLE".into())],
            ]),
            ..QueryResult::default()
        };
        let catalog = assemble_show_tables("shop", &tables);
        assert_eq!(catalog.schemas.len(), 1);
        assert_eq!(catalog.schemas[0].relations[0].name, "orders");
        assert_eq!(catalog.schemas[0].relations[0].kind, RelationKind::Table);
        assert_eq!(catalog.schemas[0].relations[1].name, "z_view");
        assert_eq!(catalog.schemas[0].relations[1].kind, RelationKind::View);

        let columns_res = QueryResult {
            columns: cols(&["Field", "Type", "Null", "Default", "Extra"]),
            rows: crate::db::rows(vec![
                vec![
                    Some("id".into()),
                    Some("int(11)".into()),
                    Some("NO".into()),
                    None,
                    Some("auto_increment".into()),
                ],
                vec![
                    Some("name".into()),
                    Some("varchar(64)".into()),
                    Some("YES".into()),
                    Some("anon".into()),
                    Some("".into()),
                ],
            ]),
            ..QueryResult::default()
        };
        let assembled_cols = assemble_mysql_columns(Engine::MySql, &columns_res).unwrap();
        assert_eq!(assembled_cols.len(), 2);
        assert_eq!(assembled_cols[0].name, "id");
        assert!(!assembled_cols[0].nullable);
        assert_eq!(assembled_cols[0].default.as_deref(), Some("AUTO_INCREMENT"));
        assert!(assembled_cols[1].nullable);
        assert_eq!(assembled_cols[1].default.as_deref(), Some("anon"));

        for extra in ["VIRTUAL GENERATED", "STORED GENERATED"] {
            let shown = QueryResult {
                columns: columns_res.columns.clone(),
                rows: crate::db::rows(vec![vec![
                    Some("derived".into()),
                    Some("int(11)".into()),
                    Some("YES".into()),
                    None,
                    Some(extra.into()),
                ]]),
                ..QueryResult::default()
            };
            let derived = assemble_mysql_columns(Engine::MySql, &shown).unwrap();
            assert!(Engine::MySql.spec().computes(&derived[0]), "{extra}");
        }

        let index_res = QueryResult {
            columns: cols(&[
                "Table",
                "Non_unique",
                "Key_name",
                "Seq_in_index",
                "Column_name",
                "Collation",
                "Sub_part",
            ]),
            rows: crate::db::rows(vec![
                vec![
                    Some("orders".into()),
                    Some("0".into()),
                    Some("PRIMARY".into()),
                    Some("1".into()),
                    Some("id".into()),
                    Some("A".into()),
                    None,
                ],
                vec![
                    Some("orders".into()),
                    Some("1".into()),
                    Some("idx_name".into()),
                    Some("1".into()),
                    Some("name".into()),
                    Some("A".into()),
                    Some("20".into()),
                ],
            ]),
            ..QueryResult::default()
        };
        assert_eq!(assemble_show_primary_key(&index_res), ["id"]);
        let (indexes, constraints) = assemble_show_indexes(&index_res).unwrap();
        assert_eq!(indexes.len(), 2);
        assert_eq!(indexes[0].name, "PRIMARY");
        assert_eq!(indexes[0].kind, IndexKind::Primary);
        assert_eq!(indexes[1].name, "idx_name");
        assert_eq!(indexes[1].columns, ["name(20)"]);
        assert_eq!(constraints.len(), 1);
        assert_eq!(constraints[0].definition, "PRIMARY KEY (id)");

        let engines_res = QueryResult {
            columns: cols(&["Engine", "Support", "Transactions"]),
            rows: crate::db::rows(vec![
                vec![
                    Some("InnoDB".into()),
                    Some("DEFAULT".into()),
                    Some("YES".into()),
                ],
                vec![Some("MyISAM".into()), Some("YES".into()), Some("NO".into())],
            ]),
            ..QueryResult::default()
        };
        let engines = assemble_show_engines(&engines_res);
        assert_eq!(engines.get("innodb"), Some(&true));
        assert_eq!(engines.get("myisam"), Some(&false));

        let status_res = QueryResult {
            columns: cols(&["Name", "Engine", "Rows", "Data_length", "Index_length"]),
            rows: crate::db::rows(vec![
                vec![
                    Some("orders".into()),
                    Some("InnoDB".into()),
                    Some("42".into()),
                    Some("16384".into()),
                    Some("8192".into()),
                ],
                vec![Some("z_view".into()), None, None, None, None],
            ]),
            ..QueryResult::default()
        };
        assert_eq!(
            assemble_show_table_status_engine(&status_res).as_deref(),
            Some("InnoDB")
        );
        let sizes = assemble_show_table_status_sizes("shop", &status_res);
        let stat = &sizes["shop"]["orders"];
        assert_eq!(stat.size, Some(24576));
        assert_eq!(stat.rows, Some(42));
        assert!(!sizes["shop"].contains_key("z_view"));
    }

    #[test]
    fn elevated_grants_detector_flags_super_and_all_privileges_only() {
        assert!(grants_have_elevated_privileges(&[
            "GRANT ALL PRIVILEGES ON *.* TO 'root'@'localhost' WITH GRANT OPTION"
        ]));
        assert!(grants_have_elevated_privileges(&[
            "GRANT SELECT, SUPER ON *.* TO 'ops'@'%'"
        ]));
        assert!(grants_have_elevated_privileges(&[
            "GRANT ALL ON `shop`.* TO 'app'@'%'"
        ]));
        assert!(!grants_have_elevated_privileges(&[
            "GRANT SELECT ON `super_db`.* TO 'readonly'@'%'"
        ]));
        assert!(!grants_have_elevated_privileges(&[
            "GRANT USAGE ON *.* TO 'readonly'@'%'"
        ]));
    }

    #[test]
    fn init_carries_only_the_read_only_hold_and_never_the_timeout_or_time_zone() {
        // The timeout depends on the server's handshake version and the zone is
        // user-typed text the server may refuse; a refused `init` is retried in
        // plaintext under `prefer`, so both run after `open`.
        let init = |read_only: bool, time_zone: Option<&str>| -> Vec<String> {
            let server = ServerConfig {
                read_only,
                statement_timeout: 30,
                time_zone: time_zone.map(str::to_string),
                ..ServerConfig::default()
            };
            ::mysql::Opts::from(session_options(&server, Engine::MySql, None))
                .get_init()
                .to_vec()
        };
        assert!(init(false, Some("Europe/Paris")).is_empty());
        assert!(init(false, None).is_empty());
        assert_eq!(
            init(true, Some("Europe/Paris")),
            ["SET SESSION TRANSACTION READ ONLY"]
        );
    }

    #[test]
    fn a_read_only_hold_and_versioned_timeout_run_at_connect() {
        let server = |read_only, statement_timeout| ServerConfig {
            read_only,
            statement_timeout,
            ..ServerConfig::default()
        };
        // MySQL < 5.7.8 lacks `max_execution_time`; keep the read-only hold only.
        for old_mysql in [(5, 6, 21), (5, 7, 7)] {
            assert_eq!(
                init_statements(&server(true, 30), Engine::MySql, old_mysql),
                ["SET SESSION TRANSACTION READ ONLY"],
                "MySQL {old_mysql:?}"
            );
            assert!(
                init_statements(&server(false, 30), Engine::MySql, old_mysql).is_empty(),
                "MySQL {old_mysql:?}"
            );
        }
        // MySQL >= 5.7.8 sets `max_execution_time` in milliseconds after the hold.
        for new_mysql in [(5, 7, 8), (8, 0, 36)] {
            assert_eq!(
                init_statements(&server(true, 30), Engine::MySql, new_mysql),
                [
                    "SET SESSION TRANSACTION READ ONLY",
                    "SET SESSION max_execution_time = 30000"
                ],
                "MySQL {new_mysql:?}"
            );
            assert_eq!(
                init_statements(&server(false, 30), Engine::MySql, new_mysql),
                ["SET SESSION max_execution_time = 30000"],
                "MySQL {new_mysql:?}"
            );
        }
        // MariaDB < 10.1 lacks `max_statement_time`; keep the read-only hold only.
        assert_eq!(
            init_statements(&server(true, 30), Engine::MariaDb, (10, 0, 38)),
            ["SET SESSION TRANSACTION READ ONLY"]
        );
        assert!(init_statements(&server(false, 30), Engine::MariaDb, (10, 0, 38)).is_empty());
        // MariaDB >= 10.1 sets `max_statement_time` in seconds after the hold.
        for new_mariadb in [(10, 1, 0), (11, 4, 0)] {
            assert_eq!(
                init_statements(&server(true, 30), Engine::MariaDb, new_mariadb),
                [
                    "SET SESSION TRANSACTION READ ONLY",
                    "SET SESSION max_statement_time = 30"
                ],
                "MariaDB {new_mariadb:?}"
            );
            assert_eq!(
                init_statements(&server(false, 30), Engine::MariaDb, new_mariadb),
                ["SET SESSION max_statement_time = 30"],
                "MariaDB {new_mariadb:?}"
            );
        }
        assert_eq!(
            init_statements(&server(true, 0), Engine::MySql, (8, 0, 36)),
            ["SET SESSION TRANSACTION READ ONLY"]
        );
        assert!(init_statements(&server(false, 0), Engine::MySql, (8, 0, 36)).is_empty());
    }

    /// A MySQL 5.6 server lacks `max_execution_time`: `Connection::open` still
    /// sends the read-only hold, skips the missing variable, and falls back to
    /// the client-side timer firing `KILL QUERY` on a long read.
    #[test]
    fn client_timeout_cancels_a_long_read_on_an_older_server() {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        fn write_packet(stream: &mut std::net::TcpStream, seq: u8, payload: &[u8]) {
            let len = payload.len() as u32;
            let header = [
                (len & 0xff) as u8,
                ((len >> 8) & 0xff) as u8,
                ((len >> 16) & 0xff) as u8,
                seq,
            ];
            stream.write_all(&header).unwrap();
            stream.write_all(payload).unwrap();
            stream.flush().unwrap();
        }

        fn read_packet(stream: &mut std::net::TcpStream) -> Option<(u8, Vec<u8>)> {
            let mut header = [0u8; 4];
            if stream.read_exact(&mut header).is_err() {
                return None;
            }
            let len = usize::from(header[0])
                | (usize::from(header[1]) << 8)
                | (usize::from(header[2]) << 16);
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).ok()?;
            Some((header[3], payload))
        }

        fn write_single_cell(stream: &mut std::net::TcpStream, seq: u8, bytes: &[u8]) {
            write_packet(stream, seq.wrapping_add(1), &[1]); // 1 column
            #[rustfmt::skip]
            let col_def = [
                3, b'd', b'e', b'f', // catalog
                0, 0, 0,             // schema, table, org_table
                1, b'v',             // name
                0,                   // org_name
                0x0c,                // length of fixed-length fields
                0x21, 0x00,          // charset utf8
                0x10, 0x00, 0x00, 0x00, // column_length
                0xfd,                // MYSQL_TYPE_VAR_STRING
                0x00, 0x00,          // flags
                0x00,                // decimals
                0x00, 0x00,          // filler
            ];
            write_packet(stream, seq.wrapping_add(2), &col_def);
            write_packet(stream, seq.wrapping_add(3), &[0xfe, 0, 0, 2, 0]); // EOF
            let mut row = Vec::with_capacity(1 + bytes.len());
            row.push(bytes.len() as u8);
            row.extend_from_slice(bytes);
            write_packet(stream, seq.wrapping_add(4), &row);
            write_packet(stream, seq.wrapping_add(5), &[0xfe, 0, 0, 2, 0]); // EOF
        }

        fn send_handshake(stream: &mut std::net::TcpStream, connection_id: u32) {
            let mut body = Vec::new();
            body.push(0x0a); // protocol v10
            body.extend_from_slice(b"5.6.21\0");
            body.extend_from_slice(&connection_id.to_le_bytes());
            body.extend_from_slice(&[1u8; 8]); // auth-plugin-data-part-1
            body.push(0x00); // filler
            // CLIENT_LONG_PASSWORD | CLIENT_LONG_FLAG | CLIENT_PROTOCOL_41 | CLIENT_SECURE_CONNECTION
            body.extend_from_slice(&0x8205u16.to_le_bytes());
            body.push(0x21); // utf8_general_ci
            body.extend_from_slice(&0x0002u16.to_le_bytes()); // SERVER_STATUS_AUTOCOMMIT
            // CLIENT_PLUGIN_AUTH >> 16
            body.extend_from_slice(&0x0008u16.to_le_bytes());
            body.push(21); // auth_plugin_data_len
            body.extend_from_slice(&[0u8; 10]); // reserved
            body.extend_from_slice(&[2u8; 12]); // auth-plugin-data-part-2
            body.push(0x00);
            body.extend_from_slice(b"mysql_native_password\0");
            write_packet(stream, 0, &body);
            let _ = read_packet(stream); // HandshakeResponse41
            write_packet(stream, 2, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]); // OK
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (kill_tx, kill_rx) = mpsc::channel::<()>();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_server = Arc::clone(&seen);

        let server = std::thread::spawn(move || {
            // Connection 1: the agent read session.
            let (mut main, _) = listener.accept().unwrap();
            let seen_main = Arc::clone(&seen_server);
            let main_thread = std::thread::spawn(move || {
                send_handshake(&mut main, 42);
                while let Some((seq, payload)) = read_packet(&mut main) {
                    if payload.first() == Some(&0x01) {
                        break; // COM_QUIT
                    }
                    if payload.first() != Some(&0x03) {
                        write_packet(&mut main, seq.wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]);
                        continue;
                    }
                    let sql = String::from_utf8_lossy(&payload[1..]).into_owned();
                    seen_main.lock().unwrap().push(sql.clone());
                    if sql == "SELECT 1" {
                        // Stall until the client-side timer sends KILL QUERY 42.
                        let _ = kill_rx.recv_timeout(Duration::from_secs(5));
                        let mut err = vec![0xff];
                        err.extend_from_slice(&1317u16.to_le_bytes());
                        err.extend_from_slice(b"#70100Query execution was interrupted");
                        write_packet(&mut main, seq.wrapping_add(1), &err);
                    } else if sql.to_ascii_lowercase().contains("max_allowed_packet") {
                        write_single_cell(&mut main, seq, b"4194304");
                    } else if sql.to_ascii_uppercase().starts_with("SELECT ") {
                        write_single_cell(&mut main, seq, b"");
                    } else {
                        write_packet(&mut main, seq.wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                }
            });

            // Connection 2: the cancel socket opened by `Connection::deadline`.
            let (mut cancel, _) = listener.accept().unwrap();
            send_handshake(&mut cancel, 43);
            while let Some((seq, payload)) = read_packet(&mut cancel) {
                if payload.first() == Some(&0x01) {
                    break;
                }
                if payload.first() == Some(&0x03) {
                    let sql = String::from_utf8_lossy(&payload[1..]).into_owned();
                    seen_server.lock().unwrap().push(sql.clone());
                    if sql.to_ascii_lowercase().contains("max_allowed_packet") {
                        write_single_cell(&mut cancel, seq, b"4194304");
                    } else if sql.to_ascii_uppercase().starts_with("SELECT ") {
                        write_single_cell(&mut cancel, seq, b"");
                    } else {
                        write_packet(&mut cancel, seq.wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]);
                    }
                    if sql == "KILL QUERY 42" {
                        let _ = kill_tx.send(());
                    }
                }
            }
            main_thread.join().unwrap();
        });

        let config = ServerConfig {
            host: "127.0.0.1".into(),
            port: Some(port),
            user: "agent".into(),
            sslmode: SslMode::Disable,
            read_only: true,
            statement_timeout: 1,
            ..ServerConfig::default()
        };
        let connection =
            Connection::open(&config, Engine::MySql).expect("5.6 connect should succeed");
        let started = Instant::now();
        let error = connection
            .query("SELECT 1", Fetch::default())
            .expect_err("the client-side timeout should interrupt the long read");
        assert!(
            error.message.contains("Query execution was interrupted"),
            "{}",
            error.message
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        drop(connection);
        server.join().unwrap();

        let statements = seen.lock().unwrap();
        assert!(
            statements
                .iter()
                .any(|sql| sql == "SET SESSION TRANSACTION READ ONLY"),
            "missing read-only hold: {statements:?}"
        );
        assert!(
            !statements
                .iter()
                .any(|sql| sql.contains("max_execution_time")),
            "5.6 should not receive max_execution_time: {statements:?}"
        );
        assert!(
            statements.iter().any(|sql| sql == "KILL QUERY 42"),
            "client timeout should fire KILL QUERY: {statements:?}"
        );
    }

    #[test]
    fn a_held_cancel_session_runs_the_hold() {
        let init = |read_only, statement_timeout| {
            let server = ServerConfig {
                read_only,
                statement_timeout,
                ..ServerConfig::default()
            };
            let opts: ::mysql::Opts = cancel_options(&server, Engine::MySql, None).into();
            opts.get_init().to_vec()
        };
        assert_eq!(init(true, 5), ["SET SESSION TRANSACTION READ ONLY"]);
        assert_eq!(init(true, 0), ["SET SESSION TRANSACTION READ ONLY"]);
        assert!(init(false, 5).is_empty());
    }

    #[test]
    fn structure_sql_quotes_a_name_containing_a_quote() {
        assert_eq!(
            structure_sql(
                "WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {relation}",
                "dbdelve_dev",
                "odd'name",
            ),
            "WHERE TABLE_SCHEMA = 'dbdelve_dev' AND TABLE_NAME = 'odd''name'"
        );
    }

    #[test]
    fn a_schema_named_like_a_placeholder_is_not_substituted_into() {
        assert_eq!(
            structure_sql(
                "WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {relation}",
                "{relation}",
                "a'b",
            ),
            "WHERE TABLE_SCHEMA = '{relation}' AND TABLE_NAME = 'a''b'"
        );
    }

    /// A statement the server has to work through, rather than one it waits
    /// out.
    ///
    /// `SELECT SLEEP(n)` is the obvious probe and it is the wrong one:
    /// `SLEEP()` is documented to return **1 when it is interrupted** rather
    /// than raising, so a cancelled or timed-out sleep comes back as an
    /// ordinary one-row result. Both tests below asserted on an error and
    /// failed against MySQL 8.4 for that reason alone -- the interrupt was
    /// landing on time, and the probe was swallowing it.
    ///
    /// 25 million rows of `SHA2` is real work on real table data, so the server
    /// is genuinely mid-statement when the interrupt arrives and answers the
    /// way anything else would. A cartesian `COUNT(*)` is not a substitute:
    /// the optimizer answers that one from statistics without reading a row.
    const LIVE_SLOW_SELECT: &str =
        "SELECT MAX(SHA2(CONCAT(a.id, b.id), 512)) FROM measurements a JOIN measurements b";

    #[test]
    #[ignore = "requires the dev bastions and MySQL configured through dbdelve_SSH_CONFIG and dbdelve_MYSQL_URL"]
    fn live_ssh_a_query_and_a_cancel_run_through_the_bastion() {
        let connection =
            Connection::open(&live_tunnelled(), Engine::MySql).expect("connection should open");
        let result = connection
            .query("SELECT 1 AS one", Fetch::default())
            .expect("query should succeed");
        assert_eq!(result.rows, vec![vec![Some("1".into())]]);

        // `KILL QUERY` needs a second connection, which has to find the
        // server through the same tunnel; so do the sizes, which also must not
        // wait behind the sleep holding the mutex.
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            assert!(
                canceller
                    .sizes(&Shown::everything())
                    .expect("sizes should load")["dbdelve_dev"]
                    .contains_key("accounts")
            );
            canceller.cancel().expect("the KILL QUERY should send");
        });
        let started = Instant::now();
        let _ = connection.query("SELECT SLEEP(30)", Fetch::default());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A session on another database is held to reads when it is asked to be,
    /// from the moment it exists; one that was not asked is not.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_session_on_another_database_is_held_to_reads_when_asked() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let plain = live(engine);
            let clean = || {
                plain
                    .query("DROP TABLE IF EXISTS dbdelve_held_probe", Fetch::default())
                    .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
            };
            clean();
            for statement in [
                "CREATE TABLE dbdelve_held_probe (id int)",
                "INSERT INTO dbdelve_held_probe VALUES (1)",
            ] {
                plain
                    .query(statement, Fetch::default())
                    .unwrap_or_else(|error| panic!("{engine:?}: {statement}: {error}"));
            }

            let profile = live_profile(engine);
            let unheld = profile
                .on_database("dbdelve_dev")
                .expect("a session should open");
            let write = |session: &super::super::Connection| {
                session.query(
                    "INSERT INTO dbdelve_held_probe VALUES (2)",
                    &crate::db::CancelToken::default(),
                    Fetch::default(),
                )
            };
            write(&unheld).unwrap_or_else(|error| panic!("{engine:?}: unheld: {error}"));

            let held = profile
                .on_database("dbdelve_dev")
                .expect("a session should open");
            held.set_read_only(true).expect("the hold should take");
            let refusal = write(&held)
                .err()
                .unwrap_or_else(|| panic!("{engine:?}: a held session accepted a write"));
            assert!(
                refusal.message.contains("READ ONLY"),
                "{engine:?}, the server's own words: {}",
                refusal.message
            );
            clean();
        }
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_session_on_another_database_is_on_it() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let profile = live_profile(engine);
            let database = |connection: &super::super::Connection| {
                connection
                    .query(
                        "SELECT DATABASE()",
                        &crate::db::CancelToken::default(),
                        Fetch::default(),
                    )
                    .unwrap_or_else(|error| panic!("{engine:?}: {error}"))
                    .rows[0]
                    .iter()
                    .next()
                    .flatten()
                    .map(str::to_string)
            };
            let session = profile
                .on_database("information_schema")
                .expect("a session should open");
            assert_eq!(database(&session).as_deref(), Some("information_schema"));
            assert_eq!(
                database(&profile).as_deref(),
                Some("dbdelve_dev"),
                "{engine:?}: the profile's own connection is where it was"
            );
        }
    }

    /// A Cancel on a session opened for another database is that session's,
    /// and the next diagram read on the first is sent as usual.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_cancel_on_another_databases_session_leaves_the_firsts_diagram_alone() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let first = live(engine);
            let other = first
                .on_database("information_schema")
                .expect("a session should open");
            other.cancel().expect("the cancel should be asked");
            first
                .schema_graph(&["dbdelve_dev".into()])
                .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
        }
    }

    /// A used session is put back on its own database by a bound run, whichever
    /// database a statement of the user's moved it to.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_bound_run_moves_a_used_session_back_to_its_database() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let session = live_profile(engine)
                .on_database("information_schema")
                .expect("a session should open");
            let cancel = crate::db::CancelToken::default();
            let database = |bound: bool| {
                let sql = "SELECT DATABASE()";
                let result = match bound {
                    true => session.query_bound(None, sql, &cancel, Fetch::default()),
                    false => session.query(sql, &cancel, Fetch::default()),
                };
                result
                    .ok()
                    .and_then(|result| result.rows.first()?.get(0).map(str::to_string))
            };
            session
                .query("USE dbdelve_dev", &cancel, Fetch::default())
                .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
            assert_eq!(database(false), Some("dbdelve_dev".into()), "{engine:?}");
            assert_eq!(
                database(true),
                Some("information_schema".into()),
                "{engine:?}: put back before the statement"
            );
            assert_eq!(
                database(false),
                Some("information_schema".into()),
                "{engine:?}: and it stays there"
            );
        }
    }

    /// The reads behind Show DDL, the diagram and an object tab's structure
    /// name their schema, so a `USE` of a tab's own cannot send them to a table
    /// of the same name in the database it named.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_used_sessions_reads_name_their_schema() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let session = live(engine)
                .on_database("information_schema")
                .expect("a session should open");
            session
                .query("USE dbdelve_dev", Fetch::default())
                .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
            let structure = session
                .structure("information_schema", "SCHEMATA")
                .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
            assert!(
                structure
                    .columns
                    .iter()
                    .any(|column| column.name == "SCHEMA_NAME"),
                "{engine:?}"
            );
            let ddl = session
                .ddl("information_schema", "SCHEMATA")
                .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
            assert!(ddl.contains("SCHEMA_NAME"), "{engine:?}: {ddl}");
        }
    }

    /// One test over both servers: an agent's config holds every session
    /// opened from it, the one `sizes()` reads through and the one that
    /// cancels a statement included.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_side_session_sizes_opens_is_read_only() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let plain = live(engine);
            for statement in [
                "DROP TABLE IF EXISTS dbdelve_side_probe",
                "CREATE TABLE dbdelve_side_probe (x int)",
                "INSERT INTO dbdelve_side_probe VALUES (1), (2), (3)",
                "ANALYZE TABLE dbdelve_side_probe",
            ] {
                plain
                    .query(statement, Fetch::default())
                    .unwrap_or_else(|error| panic!("{engine:?}: {statement}: {error}"));
            }

            let held = Connection::open(
                &ServerConfig {
                    sslmode: SslMode::Disable,
                    read_only: true,
                    ..live_config(engine)
                },
                engine,
            )
            .expect("a held connection should open");
            let side = held.sizes_session().expect("the side session should open");
            // MySQL 8.4 dropped `tx_read_only`, which MariaDB still spells so.
            let variable = match engine {
                Engine::MariaDb => "@@SESSION.tx_read_only",
                _ => "@@SESSION.transaction_read_only",
            };
            let setting = side
                .query(&format!("SELECT {variable}"), Fetch::default())
                .expect("the setting should read");
            assert_eq!(setting.rows, vec![vec![Some("1".into())]], "{engine:?}");
            let refusal = side
                .query(
                    "INSERT INTO dbdelve_side_probe VALUES (4)",
                    Fetch::default(),
                )
                .expect_err("a held side session must refuse a write");
            assert!(
                refusal.message.contains("READ ONLY"),
                "{engine:?}, the server's own words: {}",
                refusal.message
            );
            let sizes = held
                .sizes(&Shown::everything())
                .expect("sizes should load on a held connection");
            assert!(
                sizes["dbdelve_dev"].contains_key("dbdelve_side_probe"),
                "{engine:?}: the hold must not empty the estimates"
            );

            // A held cancel session still stops a running statement.
            let sleeper = held.clone();
            let started = Instant::now();
            let running = std::thread::spawn(move || {
                let _ = sleeper.query("SELECT SLEEP(10)", Fetch::default());
            });
            std::thread::sleep(Duration::from_millis(500));
            held.cancel().expect("the KILL QUERY should send");
            running.join().expect("the sleeping statement should end");
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{engine:?}: a held cancel session did not stop the statement"
            );

            // The seeded rows are all there is: the refused write did not land.
            let count = plain
                .query("SELECT count(*) FROM dbdelve_side_probe", Fetch::default())
                .expect("the plain connection should read");
            assert_eq!(count.rows, vec![vec![Some("3".into())]], "{engine:?}");
            plain
                .query("DROP TABLE dbdelve_side_probe", Fetch::default())
                .expect("the probe table should drop");
        }
    }

    fn live_profile(engine: Engine) -> super::super::Connection {
        super::super::Connection::MySql(live(engine))
    }

    fn live_reads_run_at_once_take_the_time_of_one(engine: Engine) {
        super::super::at_once::reads_overlap(
            &live_profile(engine),
            engine,
            "SELECT SLEEP(1), 1",
            "INSERT INTO accounts () VALUES ()",
        );
    }

    fn live_a_cancel_stops_every_read_run_at_once(engine: Engine) {
        super::super::at_once::a_cancel_stops_them_all(
            &live_profile(engine),
            engine,
            LIVE_SLOW_SELECT,
        );
    }

    fn live_a_procedure_the_server_cannot_parse_leaves_the_transaction_open(engine: Engine) {
        let connection = live(engine);
        connection
            .query("CREATE TEMPORARY TABLE unparsed (n INT)", Fetch::default())
            .unwrap();
        connection.query("BEGIN", Fetch::default()).unwrap();
        connection
            .query("INSERT INTO unparsed VALUES (1)", Fetch::default())
            .unwrap();
        let error = connection
            .query(
                "CREATE PROCEDURE unparsed_p() BEGIN SELEC 1; END",
                Fetch::default(),
            )
            .unwrap_err();
        assert!(crate::db::transaction_kept_open(&error), "{error}");

        // Committed, the row would outlive the rollback.
        connection.query("ROLLBACK", Fetch::default()).unwrap();
        let left = connection
            .query("SELECT COUNT(*) FROM unparsed", Fetch::default())
            .unwrap();
        assert_eq!(left.rows, vec![vec![Some("0".to_string())]]);
    }

    fn live_a_ddl_statement_failing_after_its_implicit_commit_ends_the_transaction(engine: Engine) {
        let connection = live(engine);
        for statement in [
            "DROP TABLE IF EXISTS dbdelve_test_committed",
            "CREATE TABLE dbdelve_test_committed (n INT) ENGINE = InnoDB",
            "BEGIN",
            "INSERT INTO dbdelve_test_committed VALUES (1)",
        ] {
            connection.query(statement, Fetch::default()).unwrap();
        }
        let error = connection
            .query(
                "ALTER TABLE dbdelve_test_committed ADD COLUMN n INT",
                Fetch::default(),
            )
            .unwrap_err();
        assert!(!crate::db::transaction_kept_open(&error), "{error}");

        connection.query("ROLLBACK", Fetch::default()).unwrap();
        let left = connection
            .query(
                "SELECT COUNT(*) FROM dbdelve_test_committed",
                Fetch::default(),
            )
            .unwrap();
        connection
            .query("DROP TABLE dbdelve_test_committed", Fetch::default())
            .unwrap();
        assert_eq!(left.rows, vec![vec![Some("1".to_string())]]);
    }

    fn live_a_killed_session_is_lost_and_a_failed_statement_is_not(engine: Engine) {
        let connection = live(engine);
        assert!(connection.query("SELECT broken", Fetch::default()).is_err());
        assert!(!connection.is_lost());

        assert!(
            connection
                .query("KILL CONNECTION_ID()", Fetch::default())
                .is_err()
        );
        assert!(connection.is_lost());
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_keep_alive_ping_answers_and_never_waits_on_a_busy_session() {
        for engine in [Engine::MySql, Engine::MariaDb] {
            let connection = live(engine);
            assert!(
                connection.ping().is_ok(),
                "{engine:?}: an idle session answers"
            );

            // A statement holds the connection for as long as it runs; the
            // round skips that session rather than queue behind it.
            let busy = connection.connection.lock().expect("nothing else holds it");
            let started = Instant::now();
            assert!(
                connection.ping().is_ok(),
                "{engine:?}: a busy session is skipped"
            );
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{engine:?}: and the skip does not wait"
            );
            drop(busy);

            live(engine)
                .query(
                    &format!("KILL {}", connection.connection_id),
                    Fetch::default(),
                )
                .expect("the kill runs");
            assert!(
                connection.ping().is_err(),
                "{engine:?}: a killed session is lost"
            );
        }
    }

    fn live_a_cancel_stops_a_running_statement_without_closing_the_session(engine: Engine) {
        // The connection id has to have been read in `open`: asking the live
        // connection for it here would want the mutex the sleeping statement is
        // holding, and this would hang rather than fail.
        let connection = live(engine);
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the KILL QUERY should send");
        });

        let error = connection
            .query(LIVE_SLOW_SELECT, Fetch::default())
            .expect_err("the statement should be cancelled");
        assert!(
            error.message.contains("interrupt"),
            "the server's own words: {}",
            error.message
        );
        // `KILL QUERY` ends the statement, not the session.
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    fn live_a_schema_graph_reads_the_seeds_keys_back(engine: Engine) {
        use crate::db::graph::seed;

        let graph = live_profile(engine)
            .schema_graph(&["dbdelve_dev".into()])
            .expect("the graph should read");

        assert!(
            graph
                .tables
                .iter()
                .all(|table| table.name.as_ref() != "account_overview"),
            "a view is not drawn"
        );
        seed::assert_keys_read_back(&graph);
        assert_eq!(
            graph.types[seed::column(&graph, "orders", "total").type_label as usize].as_ref(),
            "decimal(14,2)"
        );

        let archive = live_profile(engine)
            .schema_graph(&["dbdelve_archive".into()])
            .expect("the graph should read");
        seed::assert_archive_points_at_accounts(&archive, "dbdelve_dev");
        let both = live_profile(engine)
            .schema_graph(&["dbdelve_dev".into(), "dbdelve_archive".into()])
            .expect("the graph should read");
        seed::assert_archive_resolves_to_accounts(&both, "dbdelve_dev", "dbdelve_archive");
    }

    fn live_a_unique_index_on_a_prefix_makes_its_column_unique(engine: Engine) {
        let connection = live(engine);
        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_prefix; \
                 CREATE TABLE dbdelve_test_prefix (id INT PRIMARY KEY, email VARCHAR(80), \
                     UNIQUE KEY by_email (email(10)))",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let graph = connection.schema_graph(&["dbdelve_dev".into()]);
        connection
            .query("DROP TABLE dbdelve_test_prefix", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let graph = graph.expect("the graph should read");
        assert!(crate::db::graph::seed::column(&graph, "dbdelve_test_prefix", "email").unique);
    }

    #[test]
    fn a_schema_named_like_a_placeholder_keeps_its_name_in_the_graph_sql() {
        let sql = graph_sql(GRAPH_COLUMNS_SQL, "tenant{stored}");
        assert!(sql.contains("'tenant{stored}'"), "{sql}");
        assert!(
            sql.contains("IN ('BASE TABLE', 'SYSTEM VERSIONED')"),
            "{sql}"
        );
    }

    fn live_a_cancel_on_its_own_connection_stops_a_catalog_statement(engine: Engine) {
        // The catalog reads of a diagram take no lock a second session could
        // hold, so a sleeping statement stands in for a slow one. `schema_graph`
        // is nothing but three of these on the side connection.
        let side = live(engine)
            .alongside()
            .expect("a side connection should open");
        let canceller = super::super::Connection::MySql(side.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller
                .cancel(&crate::db::CancelToken::default())
                .expect("the KILL QUERY should send");
        });

        let started = Instant::now();
        let error = side
            .internal_query(LIVE_SLOW_SELECT)
            .expect_err("the statement should be cancelled");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(error.message.contains("interrupt"), "{}", error.message);
    }

    fn live_a_cancel_before_a_schema_graph_read_drops_it_unsent(engine: Engine) {
        // A `KILL QUERY` on an idle session stops nothing, so a Cancel that
        // came before the read, or between its statements, is kept for it.
        let side = live(engine)
            .alongside()
            .expect("a side connection should open");
        side.cancel().expect("the KILL QUERY should send");
        let error = side
            .schema_graph(&["dbdelve_dev".into()])
            .expect_err("the read should be dropped");
        assert_eq!(error.message, "Cancelled before it was sent.");
        assert!(
            side.schema_graph(&["dbdelve_dev".into()]).is_ok(),
            "kept for one read"
        );
    }

    fn live_a_statement_timeout_bounds_a_select_and_a_write_only_on_mariadb(engine: Engine) {
        let config = live_config(engine);
        let connection = Connection::open(
            &ServerConfig {
                sslmode: SslMode::Disable,
                statement_timeout: 1,
                ..config
            },
            engine,
        )
        .expect("connection should open");

        let error = connection
            .query(LIVE_SLOW_SELECT, Fetch::default())
            .expect_err("a read-only SELECT should time out");
        assert!(error.message.contains("exceeded"), "{}", error.message);

        // The asymmetry `ServerConfig::statement_timeout` names: on MySQL the
        // same wait inside a statement that is not a `SELECT` is not bounded at
        // all, and Cancel is the only thing that reaches it.
        if engine == Engine::MariaDb {
            // Not `DO`, which MariaDB lets off with a warning when interrupted.
            let error = connection
                .query(
                    &format!("SET @bounded = ({LIVE_SLOW_SELECT})"),
                    Fetch::default(),
                )
                .expect_err("MariaDB bounds every statement");
            assert!(error.message.contains("exceeded"), "{}", error.message);
        } else {
            assert!(
                connection
                    .query("DO SLEEP(2)", Fetch::default())
                    .expect("a non-SELECT is not bounded")
                    .rows
                    .is_empty()
            );
        }
    }

    /// What each mode does against the compose server, which speaks TLS with a
    /// certificate signed by nobody.
    ///
    /// Hard rule 6 in code, and the mode the connection form actually defaults
    /// to. `prefer` and `require` promise encryption and no more, so a
    /// certificate they cannot check is not their business. The two verifying
    /// rungs refuse it and say TLS was the reason, rather than quietly
    /// connecting anyway.
    fn live_only_the_modes_that_tolerate_an_unchecked_certificate_connect(engine: Engine) {
        let base = live_config(engine);
        let connect = |sslmode| {
            Connection::open(
                &ServerConfig {
                    sslmode,
                    ..base.clone()
                },
                engine,
            )
        };

        for mode in [SslMode::Disable, SslMode::Prefer, SslMode::Require] {
            assert!(connect(mode).is_ok(), "{mode:?} should connect");
        }

        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let Err(error) = connect(mode) else {
                panic!("{mode:?} must not accept a certificate it cannot verify");
            };
            assert!(
                error.message.to_lowercase().contains("tls")
                    || error.message.to_lowercase().contains("certificate"),
                "{mode:?} failed without saying why: {}",
                error.message
            );
        }
    }

    fn live_the_development_database_is_fully_seeded(engine: Engine) {
        // The seed is applied by a tool outside this test suite, and a seed that
        // half-applied still leaves something to connect to -- the MySQL
        // container reports itself healthy either way. So the volume table is
        // checked by count rather than assumed.
        let result = live(engine)
            .query(
                "SELECT count(*) AS rows_seeded FROM measurements",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(result.rows[0].get(0), Some("5000"));
    }

    fn live_the_databases_list_flags_the_one_connected_to(engine: Engine) {
        let databases = live(engine).databases().expect("databases should list");

        assert!(databases.names.contains(&"dbdelve_dev".to_string()));
        assert!(databases.names.contains(&"information_schema".to_string()));
        assert_eq!(databases.current.as_deref(), Some("dbdelve_dev"));
    }

    fn live_a_blank_database_connects_to_none(engine: Engine) {
        let databases = Connection::open(
            &ServerConfig {
                database: String::new(),
                sslmode: SslMode::Disable,
                ..live_config(engine)
            },
            engine,
        )
        .expect("a blank database should connect")
        .databases()
        .expect("databases should list");

        assert_eq!(databases.current, None);
        assert!(databases.names.contains(&"dbdelve_dev".to_string()));
    }

    fn live_a_database_copy_preserves_an_auto_increment_zero_or_stops(engine: Engine) {
        let connection = live(engine);
        let run = |sql| connection.internal_query(sql).unwrap();
        run("CREATE TEMPORARY TABLE dup_source (id INT PRIMARY KEY AUTO_INCREMENT)");
        run("CREATE TEMPORARY TABLE dup_target LIKE dup_source");
        let guard = crate::db::duplicate_database::mysql_zero_guard("`id`");
        let insert = format!("INSERT INTO dup_target (id) SELECT id FROM dup_source{guard}");

        // A zero can arrive after the editor displays the script.
        run("SET SESSION sql_mode = 'STRICT_TRANS_TABLES,NO_AUTO_VALUE_ON_ZERO'");
        run("INSERT INTO dup_source VALUES (0), (2)");
        run("SET SESSION sql_mode = 'STRICT_TRANS_TABLES'");
        assert!(connection.internal_query(&insert).is_err());
        assert!(run("SELECT id FROM dup_target").rows.is_empty());
        run("SET SESSION sql_mode = 'STRICT_TRANS_TABLES,NO_AUTO_VALUE_ON_ZERO'");
        run(&insert);
        let copied = run("SELECT id FROM dup_target ORDER BY id");
        assert_eq!(copied.rows[0].get(0), Some("0"));
        assert_eq!(copied.rows[1].get(0), Some("2"));
    }

    fn live_query_round_trip(engine: Engine) {
        let result = live(engine)
            .query(
                "SELECT 1 AS id, 'alpha' AS label UNION ALL SELECT 2, NULL",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["id", "label"]);
        assert_eq!(
            result.rows,
            vec![
                vec![Some("1".into()), Some("alpha".into())],
                vec![Some("2".into()), None],
            ]
        );
        assert_eq!(result.rows_affected, Some(2));
        assert_eq!(result.bytes, 7);
    }

    fn live_a_multi_statement_selection_keeps_one_result_shape(engine: Engine) {
        let connection = live(engine);

        let result = connection
            .query("SELECT 1 AS a, 2 AS b; SELECT 4 AS d", Fetch::default())
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["d"]);
        assert_eq!(result.rows, vec![vec![Some("4".into())]]);
        assert!(
            result
                .rows
                .iter()
                .all(|row| row.len() == result.columns.len()),
            "every row must match the column count"
        );

        // A valid empty result still has to carry its headers.
        let empty = connection
            .query(
                "SELECT 1 AS id, 'x' AS label FROM DUAL WHERE false",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(names(&empty), vec!["id", "label"]);
        assert!(empty.rows.is_empty());
    }

    fn live_a_column_is_tagged_with_the_type_the_server_would_name(engine: Engine) {
        let result = live(engine)
            .query("SELECT id, name, email FROM accounts", Fetch::default())
            .expect("query should succeed");

        // `bigint` and not `int`: the wire protocol carries a type code rather
        // than a name, and reading it as the narrower type would be a quiet lie
        // about what the column holds.
        assert_eq!(
            types(&result),
            vec![Some("bigint"), Some("text"), Some("text")]
        );
    }

    fn live_the_editor_runs_while_the_initial_catalog_holds_its_session(engine: Engine) {
        let editor = live(engine);
        let primary = crate::db::Connection::MySql(editor.clone());
        let crate::db::Connection::MySql(reader) = primary.initial_catalog_reader().unwrap() else {
            unreachable!()
        };
        reader.catalog(&Shown::everything()).unwrap();
        let _held = reader.connection.lock().unwrap();
        assert!(editor.connection.try_lock().is_ok());
        let answer = editor.query("SELECT 620", Fetch::default()).unwrap();
        assert_eq!(answer.rows[0].get(0), Some("620"));
    }

    fn live_catalog_round_trip(engine: Engine) {
        let connection = live(engine);
        let mut catalog = connection
            .catalog(&Shown::everything())
            .expect("catalog should load");
        catalog.merge(
            connection
                .routines(&Shown::everything())
                .expect("routines should load"),
        );
        let schema = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "dbdelve_dev")
            .expect("dbdelve_dev should exist");

        assert!(
            schema
                .relations
                .iter()
                .any(|relation| relation.name == "accounts" && relation.kind == RelationKind::Table)
        );
        assert!(
            schema
                .relations
                .iter()
                .any(|relation| relation.name == "account_overview"
                    && relation.kind == RelationKind::View)
        );
        assert!(
            schema
                .relations
                .iter()
                .all(|relation| relation.size.is_none()),
            "sizes arrive separately"
        );
        assert!(schema.routines.iter().any(
            |routine| routine.name == "account_label" && routine.kind == RoutineKind::Function
        ));
        // The four schemas the server owns are not the user's.
        assert!(
            !catalog
                .schemas
                .iter()
                .any(|schema| schema.name == "mysql" || schema.name == "sys")
        );

        let sizes = connection
            .sizes(&Shown::everything())
            .expect("sizes should load");
        assert!(sizes["dbdelve_dev"].contains_key("accounts"));
        assert!(!sizes["dbdelve_dev"].contains_key("account_overview"));
        catalog.set_sizes(&sizes);
        assert!(
            catalog
                .schemas
                .iter()
                .filter(|schema| schema.name == "dbdelve_dev")
                .flat_map(|schema| &schema.relations)
                .any(|relation| relation.name == "accounts" && relation.size.is_some())
        );
    }

    /// The user's own database alone is no proof: the system schemas have to
    /// stay out while the one selected comes in. `information_schema` is the
    /// one an ordinary user may select.
    fn live_the_selected_database_is_listed_even_when_the_server_owns_it(engine: Engine) {
        let connection = Connection::open(
            &ServerConfig {
                sslmode: SslMode::Disable,
                database: "information_schema".into(),
                ..live_config(engine)
            },
            engine,
        )
        .expect("connection should open");
        let catalog = connection
            .catalog(&Shown::everything())
            .expect("catalog should load");
        let names = catalog
            .schemas
            .iter()
            .map(|schema| schema.name.as_str())
            .collect::<Vec<_>>();

        assert!(names.contains(&"dbdelve_dev"), "{names:?}");
        assert!(!names.contains(&"mysql"), "{names:?}");
        assert!(!names.contains(&"performance_schema"), "{names:?}");
        let selected = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "information_schema")
            .expect("the selected database should be listed");
        assert!(
            selected
                .relations
                .iter()
                .any(|relation| relation.name == "TABLES" && relation.kind == RelationKind::View)
        );
    }

    fn live_an_empty_database_is_listed(engine: Engine) {
        let catalog = live(engine)
            .catalog(&Shown::everything())
            .expect("catalog should load");
        let empty = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "dbdelve_empty")
            .expect("the seeded empty database should be listed");
        assert!(empty.relations.is_empty());
    }

    /// MariaDB's own two kinds of table, which MySQL has neither of.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MARIADB_URL"]
    fn live_mariadb_lists_a_versioned_table_and_a_sequence() {
        let connection = live(Engine::MariaDb);
        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_versioned; \
                 DROP SEQUENCE IF EXISTS dbdelve_test_sequence; \
                 CREATE TABLE dbdelve_test_versioned (id INT PRIMARY KEY, label TEXT) \
                     WITH SYSTEM VERSIONING; \
                 CREATE SEQUENCE dbdelve_test_sequence",
                Fetch::default(),
            )
            .expect("the fixtures should create");
        let catalog = connection.catalog(&Shown::everything());
        let sequences = connection.sequences(&Shown::everything());
        let sizes = connection.sizes(&Shown::everything());
        let versioned = connection.query("SELECT * FROM dbdelve_test_versioned", Fetch::default());
        let sequence = connection.query("SELECT * FROM dbdelve_test_sequence", Fetch::default());
        connection
            .query(
                "DROP TABLE dbdelve_test_versioned; DROP SEQUENCE dbdelve_test_sequence",
                Fetch::default(),
            )
            .expect("the fixtures should drop");

        let catalog = catalog.expect("catalog should load");
        let relations = &catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "dbdelve_dev")
            .expect("dbdelve_dev should exist")
            .relations;
        assert!(
            relations
                .iter()
                .any(|relation| relation.name == "dbdelve_test_versioned"
                    && relation.kind == RelationKind::Table)
        );
        assert!(
            !relations
                .iter()
                .any(|relation| relation.name == "dbdelve_test_sequence"),
            "a sequence is listed as a sequence and not among the relations"
        );
        let sequences = sequences.expect("sequences should load");
        assert!(
            sequences
                .schemas
                .iter()
                .find(|schema| schema.name == "dbdelve_dev")
                .is_some_and(|schema| schema
                    .sequences
                    .iter()
                    .any(|name| name == "dbdelve_test_sequence"))
        );
        assert!(
            sizes.expect("sizes should load")["dbdelve_dev"].contains_key("dbdelve_test_versioned")
        );
        let edit = versioned
            .expect("the versioned table should read")
            .edit
            .expect("a versioned table is edited by its primary key");
        assert_eq!(edit.table, "dbdelve_test_versioned");
        assert!(
            sequence.expect("the sequence should read").edit.is_none(),
            "a sequence has no primary key to name a row by"
        );
    }

    fn live_table_copy_preserves_values_over_generated_looking_defaults(engine: Engine) {
        let connection = crate::db::Connection::MySql(live(engine));
        let run = |sql| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap()
        };
        let cleanup = "DROP TABLE IF EXISTS dbdelve_marker_source, dbdelve_marker_copy";
        run(cleanup);
        run(
            "CREATE TABLE dbdelve_marker_source (a VARCHAR(50) DEFAULT 'VIRTUAL GENERATED', b VARCHAR(50) DEFAULT 'STORED GENERATED', c INT AS (CHAR_LENGTH(a)) STORED) ENGINE=InnoDB",
        );
        run("INSERT INTO dbdelve_marker_source (a, b) VALUES ('alpha', 'beta')");
        let draft = crate::db::Target::built_in(engine)
            .duplicate_table_sql(
                &connection,
                "dbdelve_dev",
                "dbdelve_marker_source",
                "dbdelve_marker_copy",
                true,
            )
            .unwrap();
        run(&draft);
        let copied = run("SELECT a, b, c FROM dbdelve_marker_copy");
        run(cleanup);
        assert_eq!(
            copied.rows,
            vec![vec![
                Some("alpha".into()),
                Some("beta".into()),
                Some("5".into())
            ]]
        );
    }

    fn live_structure_round_trip(engine: Engine) {
        let structure = live(engine)
            .structure("dbdelve_dev", "accounts")
            .expect("structure should load");

        assert!(
            structure.columns.contains(&ColumnDefinition {
                choices: Vec::new(),
                name: "id".into(),
                // MariaDB still reports the display width MySQL 8 dropped.
                data_type: match engine {
                    Engine::MariaDb => "bigint(20)",
                    _ => "bigint",
                }
                .into(),
                nullable: false,
                // Not the empty default `COLUMN_DEFAULT` reports: the server
                // supplies this one, and saying otherwise would tell the user they
                // have to.
                default: Some("AUTO_INCREMENT".into()),
                comment: None,
            })
        );
        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "email" && column.nullable)
        );
        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition.starts_with("PRIMARY KEY"))
        );
        let mut kinds: Vec<_> = structure
            .indexes
            .iter()
            .map(|index| (index.name.as_str(), index.kind, index.columns.clone()))
            .collect();
        kinds.sort_by_key(|(name, ..)| *name);
        assert_eq!(
            kinds,
            [
                ("PRIMARY", IndexKind::Primary, vec!["id".into()]),
                ("external_id", IndexKind::Unique, vec!["external_id".into()]),
            ]
        );

        let connection = live(engine);
        // MariaDB has no functional key part. The second is longer than
        // `group_concat_max_len`'s default 1024 bytes.
        let functional = match engine {
            Engine::MariaDb => String::new(),
            _ => format!(
                ", KEY by_lower ((lower(email)), id DESC), KEY by_sum ((id{}))",
                " + 1".repeat(300)
            ),
        };
        connection
            .query(
                &format!(
                    "DROP TABLE IF EXISTS dbdelve_test_indexes; \
                     CREATE TABLE dbdelve_test_indexes (id INT, email VARCHAR(80), \
                         UNIQUE KEY by_email (email(10), id){functional})"
                ),
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let fixture = connection.structure("dbdelve_dev", "dbdelve_test_indexes");
        connection
            .query("DROP TABLE dbdelve_test_indexes", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let fixture = fixture.expect("structure should load");
        let by_email = &fixture.indexes[0];
        assert_eq!(by_email.kind, IndexKind::Unique);
        assert_eq!(by_email.columns, ["email(10)", "id"]);
        assert_eq!(by_email.predicate, None);
        if engine == Engine::MySql {
            assert_eq!(fixture.indexes[1].columns, ["lower(`email`)", "id DESC"]);
            assert_eq!(fixture.indexes[1].definition, "INDEX (id)");
            let by_sum = &fixture.indexes[2].columns;
            assert!(
                by_sum[0].len() > 1200 && by_sum[0].ends_with("+ 1)"),
                "{by_sum:?}"
            );
        }
    }

    fn live_a_single_table_select_is_editable_by_its_primary_key(engine: Engine) {
        let edit = live(engine)
            .query("SELECT name, id FROM accounts", Fetch::default())
            .expect("query should succeed")
            .edit
            .expect("accounts has a primary key");

        assert_eq!(edit.schema, "dbdelve_dev");
        assert_eq!(edit.table, "accounts");
        assert_eq!(
            edit.columns,
            vec![Some("name".to_string()), Some("id".to_string())]
        );
        assert_eq!(edit.keys, vec![1]);
    }

    fn live_an_aliased_or_computed_column_reports_what_the_table_calls_it(engine: Engine) {
        let edit = live(engine)
            .query(
                "SELECT id AS ident, upper(name) AS shouted, name FROM accounts",
                Fetch::default(),
            )
            .expect("query should succeed")
            .edit
            .expect("accounts has a primary key");

        assert_eq!(
            edit.columns,
            vec![Some("id".to_string()), None, Some("name".to_string())]
        );
        assert_eq!(edit.keys, vec![0]);
    }

    /// A table on an engine with no transactions is not edited: the verified
    /// apply's `ROLLBACK` would not undo what it wrote.
    fn live_a_table_without_transactions_is_not_editable(engine: Engine) {
        let connection = live(engine);
        // Not a temporary table: `information_schema.TABLES` does not list one.
        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_myisam; \
                 CREATE TABLE dbdelve_test_myisam (id INT PRIMARY KEY, name TEXT) \
                 ENGINE = MyISAM",
                Fetch::default(),
            )
            .expect("a MyISAM table is created");
        let result = connection.query("SELECT id, name FROM dbdelve_test_myisam", Fetch::default());
        connection
            .query("DROP TABLE dbdelve_test_myisam", Fetch::default())
            .expect("the table is dropped");
        let result = result.expect("query should succeed");
        assert!(result.edit.is_none());
        assert!(
            result
                .read_only_reason
                .is_some_and(|reason| reason.contains("MyISAM")),
        );
    }

    fn live_a_join_an_aggregate_or_a_missing_key_is_not_editable(engine: Engine) {
        let connection = live(engine);

        for sql in [
            "SELECT accounts.id, locations.name
             FROM accounts JOIN locations ON locations.id = accounts.id",
            "SELECT plan, count(*) FROM accounts GROUP BY plan",
            "SELECT 1 AS one",
            // Nothing in this result set identifies which account a row is.
            "SELECT name, email FROM accounts",
        ] {
            assert!(
                connection
                    .query(sql, Fetch::default())
                    .expect("query should succeed")
                    .edit
                    .is_none(),
                "{sql}"
            );
        }
    }

    fn live_the_foreign_key_fixtures_are_seeded(engine: Engine) {
        // The foreign-key tests have nothing to read unless the reseed that
        // added `orders`, `order_items` and the `dbdelve_archive` database has
        // actually been applied.
        let connection = live(engine);

        let items = connection
            .query(
                "SELECT count(*) AS rows_seeded FROM order_items",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(items.rows[0].get(0), Some("3"));

        let closed = connection
            .query(
                "SELECT count(*) AS rows_seeded FROM dbdelve_archive.closed_accounts",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(closed.rows[0].get(0), Some("2"));
    }

    fn live_a_composite_foreign_key_arrives_as_one_key_per_column_in_key_order(engine: Engine) {
        let structure = live(engine)
            .structure("dbdelve_dev", "order_items")
            .expect("structure should load");

        assert_eq!(
            structure.foreign_keys,
            vec![
                ForeignKey {
                    column: "order_account_id".into(),
                    referenced_schema: "dbdelve_dev".into(),
                    referenced_table: "orders".into(),
                    referenced_column: "account_id".into(),
                },
                ForeignKey {
                    column: "order_number".into(),
                    referenced_schema: "dbdelve_dev".into(),
                    referenced_table: "orders".into(),
                    referenced_column: "number".into(),
                },
            ]
        );
    }

    fn live_a_foreign_key_across_databases_names_the_database_it_references(engine: Engine) {
        let structure = live(engine)
            .structure("dbdelve_archive", "closed_accounts")
            .expect("structure should load");

        assert_eq!(
            structure.foreign_keys,
            vec![ForeignKey {
                column: "account_id".into(),
                referenced_schema: "dbdelve_dev".into(),
                referenced_table: "accounts".into(),
                referenced_column: "id".into(),
            }]
        );
    }

    fn live_a_table_referencing_nothing_reports_no_foreign_keys(engine: Engine) {
        let structure = live(engine)
            .structure("dbdelve_dev", "accounts")
            .expect("structure should load");

        assert!(structure.foreign_keys.is_empty());
    }

    fn live_a_column_comment_reads_back_and_an_uncommented_column_has_none(engine: Engine) {
        let connection = live(engine);
        for statement in [
            "DROP TABLE IF EXISTS dbdelve_test_comments",
            "DROP VIEW IF EXISTS dbdelve_test_comments_view",
            "CREATE TABLE dbdelve_test_comments (id bigint COMMENT 'The row''s key', note text) \
             COMMENT 'What was said'",
            "CREATE VIEW dbdelve_test_comments_view AS SELECT 1 AS one",
        ] {
            connection
                .query(statement, Fetch::default())
                .expect("the fixture table should be created");
        }
        let structure = connection.structure("dbdelve_dev", "dbdelve_test_comments");
        let catalog = connection.catalog(&Shown::everything());
        connection
            .query("DROP VIEW dbdelve_test_comments_view", Fetch::default())
            .expect("the fixture view should be cleaned up");
        connection
            .query("DROP TABLE dbdelve_test_comments", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let comments: Vec<_> = structure
            .expect("structure should load")
            .columns
            .into_iter()
            .map(|column| (column.name, column.comment))
            .collect();
        assert_eq!(
            comments,
            [
                ("id".to_string(), Some("The row's key".to_string())),
                ("note".to_string(), None),
            ]
        );
        assert_eq!(
            crate::db::table_comments(&catalog.expect("catalog should load"), "dbdelve_dev"),
            [
                ("dbdelve_test_comments", Some("What was said")),
                ("dbdelve_test_comments_view", None),
            ]
        );
    }

    fn live_an_enum_columns_values_read_back_and_a_set_offers_none(engine: Engine) {
        let connection = live(engine);
        for statement in [
            "DROP TABLE IF EXISTS dbdelve_test_enums",
            "CREATE TABLE dbdelve_test_enums (id bigint, \
             mood ENUM('Sad', 'it''s ok', 'a, b', 'back\\\\slash', ''), \
             face ENUM('😀', 'ok') CHARACTER SET utf8mb4, \
             accent ENUM('é', 'ok') CHARACTER SET utf8mb4, \
             tags SET('x', 'y'), note text)",
        ] {
            connection
                .query(statement, Fetch::default())
                .expect("the fixture table should be created");
        }
        let structure = connection.structure("dbdelve_dev", "dbdelve_test_enums");
        connection
            .query("DROP TABLE dbdelve_test_enums", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let choices: Vec<_> = structure
            .expect("structure should load")
            .columns
            .into_iter()
            .map(|column| (column.name, column.choices))
            .collect();
        assert_eq!(
            choices,
            [
                ("id".to_string(), vec![]),
                (
                    "mood".to_string(),
                    vec![
                        "Sad".to_string(),
                        "it's ok".to_string(),
                        "a, b".to_string(),
                        "back\\slash".to_string(),
                        String::new(),
                    ]
                ),
                // The server gives the first value as `?`.
                ("face".to_string(), vec![]),
                (
                    "accent".to_string(),
                    vec!["é".to_string(), "ok".to_string()]
                ),
                ("tags".to_string(), vec![]),
                ("note".to_string(), vec![]),
            ]
        );
    }

    fn live_the_rendered_foreign_key_ddl_survives_beside_the_structured_form(engine: Engine) {
        let structure = live(engine)
            .structure("dbdelve_dev", "order_items")
            .expect("structure should load");

        assert!(
            structure.constraints.iter().any(|constraint| {
                constraint.definition
                    == "FOREIGN KEY (order_account_id, order_number) \
                        REFERENCES orders (account_id, number)"
            }),
            "{:?}",
            structure.constraints
        );
    }

    /// Every row of the seed's `measurements` against every other: far more
    /// rows than a drain could get through quickly, sent as they are made.
    const LIVE_ENDLESS_SELECT: &str = "SELECT a.id FROM measurements a JOIN measurements b";

    fn live_a_row_limit_keeps_the_first_rows_and_counts_the_rest(engine: Engine) {
        let connection = live(engine);
        let capped = connection
            .query(
                "SELECT id FROM measurements ORDER BY id LIMIT 10",
                Fetch {
                    limit: Some(3),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        assert_eq!(capped.rows.len(), 3);
        assert_eq!(capped.capped_from, Some(10));
        assert_eq!(capped.total_rows(), 10);
    }

    fn live_a_fed_query_hands_its_typed_rows_to_the_feed(engine: Engine) {
        let connection = live(engine);
        let feed = crate::db::Feed::default();
        let result = connection
            .query(
                "SELECT id FROM measurements ORDER BY id LIMIT 10",
                Fetch {
                    limit: Some(3),
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        let fed = feed.take();

        assert!(result.rows.is_empty());
        assert_eq!(fed.rows.len(), 3);
        // Typed from the description, before any row arrived.
        assert!(fed.columns[0].data_type.is_some());
    }

    fn live_a_call_keeps_each_result_set_and_caps_its_rows_separately(engine: Engine) {
        let connection = live(engine);
        let drop = "DROP PROCEDURE IF EXISTS dbdelve_test_multiple_results";
        connection.internal_query(drop).unwrap();
        connection
            .internal_query(
                "CREATE PROCEDURE dbdelve_test_multiple_results() BEGIN
                    SELECT 1 AS first_item UNION ALL SELECT 2 ORDER BY first_item;
                    SELECT 'next' AS second_value, 3 AS n UNION ALL SELECT 'later', 4 ORDER BY n;
                    SELECT 5 AS empty_value FROM DUAL WHERE FALSE;
                END",
            )
            .unwrap();

        let feed = crate::db::Feed::default();
        let result = connection.query(
            "/* keep the comment */ call dbdelve_test_multiple_results()",
            Fetch {
                limit: Some(1),
                feed: Some(&feed),
                ..Fetch::default()
            },
        );
        connection.internal_query(drop).unwrap();
        let result = result.unwrap();
        let fed = feed.take();

        assert_eq!(names(&result), ["first_item"]);
        assert_eq!(result.rows_affected, Some(2));
        assert_eq!(result.capped_from, Some(2));
        assert!(result.rows.is_empty());
        assert_eq!(fed.set, 1);
        assert_eq!(fed.columns, result.columns);
        assert_eq!(fed.rows, vec![vec![Some("1".into())]]);

        let [second, empty] = result.rest.as_slice() else {
            panic!("expected two more result sets");
        };
        assert_eq!(names(second), ["second_value", "n"]);
        assert_eq!(
            second.rows,
            vec![vec![Some("next".into()), Some("3".into())]]
        );
        assert_eq!(second.capped_from, Some(2));
        assert_eq!(names(empty), ["empty_value"]);
        assert!(empty.rows.is_empty());
        assert_eq!(empty.rows_affected, Some(0));
        assert_eq!(empty.capped_from, None);
    }

    fn live_a_call_caps_its_result_sets_and_finishes_the_procedure(engine: Engine) {
        let connection = live(engine);
        let drop = "DROP PROCEDURE IF EXISTS dbdelve_test_many_results";
        connection.internal_query(drop).unwrap();
        connection
            .internal_query(&format!(
                "CREATE PROCEDURE dbdelve_test_many_results() BEGIN
                    DECLARE n INT DEFAULT 1;
                    WHILE n <= {} DO
                        SELECT n AS item;
                        SET n = n + 1;
                    END WHILE;
                    SET @dbdelve_test_call_finished = 1;
                END",
                RESULT_GRID_LIMIT + 2
            ))
            .unwrap();

        let result = connection.query("CALL dbdelve_test_many_results()", Fetch::default());
        connection.internal_query(drop).unwrap();
        let result = result.unwrap();
        assert_eq!(result.rest.len(), RESULT_GRID_LIMIT - 1);
        assert_eq!(result.rows[0].get(0), Some("1"));
        let last = RESULT_GRID_LIMIT.to_string();
        assert_eq!(
            result.rest.last().unwrap().rows[0].get(0),
            Some(last.as_str())
        );
        assert_eq!(
            result.notice.as_deref(),
            Some("The display limit is 16 result sets. Omitted 2 additional sets.")
        );
        let finished = connection
            .internal_query("SELECT @dbdelve_test_call_finished")
            .unwrap();
        assert_eq!(finished.rows[0].get(0), Some("1"));
    }

    fn live_a_read_past_the_limit_is_stopped_rather_than_drained(engine: Engine) {
        let connection = live(engine);
        let started = Instant::now();
        let result = connection
            .query(
                LIVE_ENDLESS_SELECT,
                Fetch {
                    limit: Some(3),
                    reads_only: true,
                    ..Fetch::default()
                },
            )
            .expect("a stopped read is not an error");

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(result.stopped, Some(Stopped::AtLimit));
        assert_eq!(result.rows.len(), 3);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    fn live_a_read_inside_the_users_transaction_is_stopped_and_the_transaction_kept(
        engine: Engine,
    ) {
        let connection = live(engine);
        connection.query("BEGIN", Fetch::default()).unwrap();
        connection
            .query("CREATE TEMPORARY TABLE kept (n INT)", Fetch::default())
            .unwrap();
        connection
            .query("INSERT INTO kept VALUES (1)", Fetch::default())
            .unwrap();
        let result = connection
            .query(
                LIVE_ENDLESS_SELECT,
                Fetch {
                    limit: Some(3),
                    reads_only: true,
                    ..Fetch::default()
                },
            )
            .unwrap();

        assert_eq!(result.stopped, Some(Stopped::AtLimit));
        // A killed statement is rolled back alone: the insert before it is
        // still there to read inside the same transaction.
        let kept = connection
            .query("SELECT n FROM kept", Fetch::default())
            .unwrap();
        assert_eq!(kept.rows, vec![vec![Some("1".to_string())]]);
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    fn live_a_write_reports_the_rows_it_affected(engine: Engine) {
        let connection = live(engine);
        connection
            .query("CREATE TEMPORARY TABLE counted (n INT)", Fetch::default())
            .unwrap();
        let inserted = connection
            .query("INSERT INTO counted VALUES (1), (2), (3)", Fetch::default())
            .unwrap();
        let updated = connection
            .query(
                "UPDATE counted SET n = n + 10 WHERE n > 1",
                Fetch::default(),
            )
            .unwrap();

        assert_eq!(inserted.rows_affected, Some(3));
        assert_eq!(updated.rows_affected, Some(2));
    }

    /// The write lane's session waits at most the lock wait it was opened
    /// with, for a metadata lock and for a row lock, and the read lane's does
    /// not. The row lock is held by a transaction left open on another
    /// session, as a user's would be.
    fn live_an_approved_write_session_carries_the_lock_wait(engine: Engine) {
        use crate::db::{Connection as Open, ConnectionConfig};
        let server = ServerConfig {
            sslmode: SslMode::Disable,
            ..live_config(engine)
        };
        let config = match engine {
            Engine::MariaDb => ConnectionConfig::MariaDb(server),
            _ => ConnectionConfig::MySql(server),
        };
        let run = |connection: &Open, sql: &str| {
            connection.query(sql, &crate::db::CancelToken::default(), Fetch::default())
        };
        let waits = |connection: &Open| {
            let result = run(
                connection,
                "SELECT @@SESSION.lock_wait_timeout, @@SESSION.innodb_lock_wait_timeout",
            )
            .expect("the server answers the read");
            let row = &result.rows[0];
            [0, 1].map(|at| row.get(at).unwrap_or_default().to_string())
        };

        let writer =
            Open::open_for_approved_write(config.clone(), 30).expect("the write connection opens");
        assert_eq!(waits(&writer), ["30", "30"]);
        let reader = Open::open_for_agent(config.clone()).expect("the read connection opens");
        assert_ne!(waits(&reader)[0], "30");

        let table = format!("dbdelve_lock_{}", std::process::id());
        let holder = Open::open(config.clone()).expect("the holding connection opens");
        let drop = format!("DROP TABLE IF EXISTS {table}");
        run(&holder, &drop).expect("a stale table is dropped");
        run(
            &holder,
            &format!("CREATE TABLE {table} (id INT PRIMARY KEY, n INT) ENGINE = InnoDB"),
        )
        .expect("the table is made");
        run(&holder, &format!("INSERT INTO {table} VALUES (1, 0)")).expect("the row is made");
        let outcome = (|| {
            run(&holder, "BEGIN")?;
            run(&holder, &format!("UPDATE {table} SET n = 1 WHERE id = 1"))?;
            let writer = Open::open_for_approved_write(config.clone(), 2)?;
            let began = Instant::now();
            let blocked = run(&writer, &format!("UPDATE {table} SET n = 2 WHERE id = 1"));
            Ok::<_, crate::db::DbError>((blocked, began.elapsed()))
        })();
        let _ = run(&holder, "ROLLBACK");
        run(&holder, &drop).expect("the table is dropped");
        let (blocked, waited) = outcome.expect("the lock is held and the writer opens");
        let error = blocked.expect_err("the approved update waits for the row lock and gives up");
        assert!(
            error.message.contains("Lock wait timeout"),
            "{}",
            error.message
        );
        assert!(waited < Duration::from_secs(20), "it waited {waited:?}");
    }

    fn live_a_statements_warnings_arrive_as_messages(engine: Engine) {
        let connection = live(engine);
        let dropped = connection
            .query("DROP TABLE IF EXISTS no_such_163", Fetch::default())
            .unwrap();
        assert_eq!(dropped.messages.len(), 1);
        assert!(
            dropped.messages[0].starts_with("Note (1051): Unknown table"),
            "{:?}",
            dropped.messages
        );

        connection
            .query(
                "CREATE TEMPORARY TABLE narrow_163 (a CHAR(2))",
                Fetch::default(),
            )
            .unwrap();
        let truncated = connection
            .query(
                "INSERT IGNORE INTO narrow_163 VALUES ('abcd')",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(truncated.rows_affected, Some(1));
        assert_eq!(
            truncated.messages,
            vec!["Warning (1265): Data truncated for column 'a' at row 1".to_string()]
        );

        let selected = connection.query("SELECT 1", Fetch::default()).unwrap();
        assert!(selected.messages.is_empty());

        let cast = connection
            .query("SELECT CAST('abc' AS SIGNED)", Fetch::default())
            .unwrap();
        assert_eq!(cast.messages.len(), 1, "{:?}", cast.messages);
        assert!(cast.messages[0].starts_with("Warning (1292)"));
    }

    fn live_a_multi_statement_submission_counts_the_warnings_it_cannot_list(engine: Engine) {
        let connection = live(engine);
        let result = connection
            .query(
                "DROP TABLE IF EXISTS no_such_163; DROP TABLE IF EXISTS no_such_163_b; SELECT 1",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(
            result.messages,
            vec![
                "An earlier statement raised 2 warnings, which the server no longer lists."
                    .to_string()
            ]
        );

        let last = connection
            .query(
                "SELECT 1; DROP TABLE IF EXISTS no_such_163",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(last.messages.len(), 1, "{:?}", last.messages);
        assert!(last.messages[0].starts_with("Note (1051)"));
    }

    /// The cancel's `KILL QUERY` is a login of its own, so it runs the
    /// command too.
    fn live_a_password_command_signs_in_the_session_and_its_cancel(engine: Engine) {
        let config = live_config(engine);
        let command = format!("printf %s '{}'", config.password.replace('\'', r"'\''"));
        let connection = Connection::open(
            &ServerConfig {
                sslmode: SslMode::Disable,
                password: String::new(),
                password_command: Some(crate::db::PasswordCommand {
                    command,
                    expires: 0,
                }),
                ..config
            },
            engine,
        )
        .expect("the command's password should sign in");
        connection
            .cancel()
            .expect("the cancel's login should sign in too");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_mariadb_lists_a_sequence_in_its_own_kind() {
        // In the database the login owns, which cannot create another.
        let connection = live(Engine::MariaDb);
        let drop = |connection: &Connection| {
            connection
                .query(
                    "DROP SEQUENCE IF EXISTS dbdelve_sequence_probe_ticket",
                    Fetch::default(),
                )
                .expect("the probe sequence should drop");
        };
        drop(&connection);
        connection
            .query(
                "CREATE SEQUENCE dbdelve_sequence_probe_ticket",
                Fetch::default(),
            )
            .expect("the probe sequence should be created");

        let second = super::super::Connection::MySql(live(Engine::MariaDb))
            .routines(&Shown::everything())
            .expect("the second half should read");
        let listed: Vec<_> = second
            .schemas
            .iter()
            .filter(|schema| schema.name == "dbdelve_dev")
            .flat_map(|schema| schema.sequences.clone())
            .filter(|name| name == "dbdelve_sequence_probe_ticket")
            .collect();

        drop(&connection);
        assert_eq!(listed, vec!["dbdelve_sequence_probe_ticket".to_string()]);
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_mariadb_shows_a_sequences_create_statement() {
        let connection = live(Engine::MariaDb);
        let drop = |connection: &Connection| {
            connection
                .query(
                    "DROP SEQUENCE IF EXISTS dbdelve_sequence_probe_ticket",
                    Fetch::default(),
                )
                .expect("the probe sequence should drop");
        };
        drop(&connection);
        connection
            .query(
                "CREATE SEQUENCE dbdelve_sequence_probe_ticket START WITH 5 INCREMENT BY 2",
                Fetch::default(),
            )
            .expect("the probe sequence should be created");
        connection
            .query(
                "SELECT NEXTVAL(dbdelve_sequence_probe_ticket)",
                Fetch::default(),
            )
            .expect("the counter moves");
        let database = live_config(Engine::MariaDb).database;
        let ddl = connection.sequence_ddl(&database, "dbdelve_sequence_probe_ticket");
        drop(&connection);
        let ddl = ddl.expect("the definition is read");
        assert!(ddl.starts_with("CREATE SEQUENCE"), "{ddl}");
        assert!(ddl.contains("dbdelve_sequence_probe_ticket"), "{ddl}");
        assert!(ddl.ends_with(';'), "{ddl}");
        assert!(
            ddl.to_lowercase().contains("start with 5"),
            "the statement carries the start and not the counter: {ddl}"
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_mysql_shows_no_sequence_definition() {
        let connection = live(Engine::MySql);
        assert!(connection.sequence_ddl("dbdelve_dev", "anything").is_err());
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_mysql_lists_no_sequence_and_sends_no_sequence_statement() {
        let connection = live(Engine::MySql);
        let second = super::super::Connection::MySql(live(Engine::MySql))
            .routines(&Shown::everything())
            .expect("the second half should read");
        assert!(
            second
                .schemas
                .iter()
                .all(|schema| schema.sequences.is_empty())
        );

        // A statement sent to a lost session fails, and a MySQL server answers
        // a `TABLE_TYPE = 'SEQUENCE'` filter with no rows anyway, so only a
        // dead session tells a statement never sent from one that found nothing.
        assert!(
            connection
                .query("KILL CONNECTION_ID()", Fetch::default())
                .is_err()
        );
        assert!(connection.is_lost());
        let catalog = connection
            .sequences(&Shown::everything())
            .expect("a MySQL connection sends no sequence statement");
        assert!(catalog.schemas.is_empty());
    }

    /// Each `live_` body above, run once against each server the driver
    /// speaks to.
    macro_rules! on_both_servers {
        ($($name:ident),* $(,)?) => {
            mod on_mysql {
                use crate::db::Engine;
                $(
                    #[test]
                    #[ignore = "requires the repository development database configured through dbdelve_MYSQL_URL"]
                    fn $name() {
                        super::$name(Engine::MySql)
                    }
                )*
            }
            mod on_mariadb {
                use crate::db::Engine;
                $(
                    #[test]
                    #[ignore = "requires the repository development database configured through dbdelve_MARIADB_URL"]
                    fn $name() {
                        super::$name(Engine::MariaDb)
                    }
                )*
            }
        };
    }

    fn live_the_ddl_of_a_table_and_a_view_is_the_servers_own(engine: Engine) {
        let connection = live(engine);
        let table = connection
            .ddl("dbdelve_dev", "accounts")
            .expect("the table's DDL should load");
        let view = connection
            .ddl("dbdelve_dev", "account_overview")
            .expect("the view's DDL should load");

        assert!(table.starts_with("CREATE TABLE `accounts` ("), "{table}");
        assert!(table.contains("`email`"), "{table}");
        assert!(table.ends_with(';'), "{table}");
        assert!(
            view.starts_with("CREATE ") && view.contains("VIEW `"),
            "{view}"
        );
    }

    /// A procedure, because MySQL with its binary log on lets only a
    /// privileged user create a function.
    fn live_the_ddl_of_a_routine_is_the_whole_statement(engine: Engine) {
        let connection = live(engine);
        let drop = |connection: &Connection| {
            connection
                .query(
                    "DROP PROCEDURE IF EXISTS dbdelve_routine_ddl_probe",
                    Fetch::default(),
                )
                .expect("the probe procedure should drop");
        };
        drop(&connection);
        connection
            .query(
                "CREATE PROCEDURE dbdelve_routine_ddl_probe(IN account_id BIGINT) \
                 COMMENT 'probe' SELECT account_id",
                Fetch::default(),
            )
            .expect("the probe procedure should be created");
        let ddl = connection.routine_ddl(
            "dbdelve_dev",
            "dbdelve_routine_ddl_probe",
            RoutineKind::Procedure,
        );
        drop(&connection);

        let ddl = ddl.expect("the definition is read");
        assert!(ddl.starts_with("CREATE DEFINER="), "{ddl}");
        assert!(
            ddl.contains("PROCEDURE `dbdelve_routine_ddl_probe`(IN account_id BIGINT)"),
            "{ddl}"
        );
        assert!(ddl.contains("COMMENT 'probe'"), "{ddl}");
        assert!(ddl.ends_with("SELECT account_id;"), "{ddl}");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_mariadb_shows_a_functions_create_statement() {
        let ddl = live(Engine::MariaDb)
            .routine_ddl("dbdelve_dev", "account_label", RoutineKind::Function)
            .expect("the definition is read");
        assert!(ddl.starts_with("CREATE DEFINER="), "{ddl}");
        assert!(ddl.contains("FUNCTION `account_label`("), "{ddl}");
        assert!(ddl.ends_with("END;"), "{ddl}");
    }

    /// The seed's routines are root's, and MySQL shows the development user
    /// that they exist but not what they say.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_mysql_says_when_a_routines_definition_is_withheld() {
        let connection = live(Engine::MySql);
        for (name, kind) in [
            ("account_label", RoutineKind::Function),
            ("deactivate_account", RoutineKind::Procedure),
        ] {
            let error = connection
                .routine_ddl("dbdelve_dev", name, kind)
                .expect_err("the server withholds the definition");
            assert_eq!(
                error.message,
                format!("The server does not show this user the definition of dbdelve_dev.{name}.")
            );
        }
    }

    /// A one-step verified `UPDATE` through the server's own session, on a row
    /// of `conformance` of this test's alone.
    fn live_a_same_value_update_counts_its_matched_row_in_any_server_language(engine: Engine) {
        use crate::db::{ApplyOutcome, CancelToken, StepKind, conformance::verified_steps};

        let connection = live_profile(engine);
        let table = engine.qualified("dbdelve_dev", "conformance");
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("{engine:?}: `{sql}` failed: {error}"))
        };
        let delete = format!("DELETE FROM {table} WHERE id = 921");
        run(&delete);
        run(&format!(
            "INSERT INTO {table} (id, label) VALUES (921, {})",
            engine.quote_literal("same")
        ));
        let row = run(&format!("SELECT * FROM {table} WHERE id = 921"));
        let before: Vec<FetchedCell> = row
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| FetchedCell {
                column: column.name.clone(),
                text: row.rows[0].get(index).map(str::to_string),
                cell_type: None,
                column_type: column.data_type.clone(),
            })
            .collect();
        let write = |id: u32| {
            format!(
                "UPDATE {table} SET {} = {} WHERE {} = '{id}'",
                engine.quote_identifier("label"),
                engine.quote_literal("same"),
                engine.quote_identifier("id"),
            )
        };
        let steps = verified_steps(
            engine,
            &write(921),
            vec![(StepKind::Update, before.clone())],
        );
        // Every re-read runs before the first write, so both find the row; the
        // `DELETE` before the update then takes it, and the update's count of
        // none is what fails the apply.
        let delete_first = crate::sql::draft_batch(
            engine,
            &[crate::sql::DraftDelete {
                schema: "dbdelve_dev".into(),
                table: "conformance".into(),
                keys: vec![("id".into(), "921".into())],
                null_keys: Vec::new(),
                types: vec![("id".into(), "int".into())],
            }],
            &[],
            &[],
        )
        .expect("the delete is written");
        let missing = [
            verified_steps(engine, &delete_first, vec![(StepKind::Delete, before)]).remove(0),
            steps[0].clone(),
        ];
        for locale in ["en_US", "ru_RU", "ja_JP"] {
            run(&format!("SET SESSION lc_messages = '{locale}'"));
            let outcome = connection.apply_verified(&steps, &CancelToken::default());
            assert!(
                matches!(outcome, ApplyOutcome::Applied { affected: 1, .. }),
                "{engine:?} in {locale}: {outcome:?}"
            );
            let outcome = connection.apply_verified(&missing, &CancelToken::default());
            assert_eq!(
                outcome,
                ApplyOutcome::Miscounted {
                    step: 1,
                    count: Some(0)
                },
                "{engine:?} in {locale}"
            );
        }
        run("SET SESSION lc_messages = 'en_US'");
        run(&delete);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MYSQL_URL"]
    fn live_a_same_value_update_counts_its_matched_row_in_any_server_language_on_mysql() {
        live_a_same_value_update_counts_its_matched_row_in_any_server_language(Engine::MySql);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MARIADB_URL"]
    fn live_a_same_value_update_counts_its_matched_row_in_any_server_language_on_mariadb() {
        live_a_same_value_update_counts_its_matched_row_in_any_server_language(Engine::MariaDb);
    }

    /// MySQL refuses a trigger that writes its own table, so this one only
    /// notes the delete: any trigger on a table the draft wrote first refuses
    /// a later keyless step.
    fn live_a_keyless_edit_after_a_write_a_trigger_follows_is_refused(engine: Engine) {
        crate::db::conformance::keyless_edit_after_a_compacting_delete(
            &live_profile(engine),
            engine,
            "dbdelve_dev",
            &[
                "CREATE TABLE dbdelve_dev.queue (pos INT, name VARCHAR(10)) ENGINE = InnoDB",
                "CREATE TRIGGER dbdelve_dev.queue_noted AFTER DELETE ON dbdelve_dev.queue \
                 FOR EACH ROW SET @dbdelve_deleted = OLD.pos",
            ],
        );
    }

    /// A table moved onto an engine with no transactions after its grid loaded
    /// is refused inside the apply's transaction, under its metadata lock, even
    /// for an insert alone; nothing is written and no transaction is left open.
    fn live_an_apply_to_a_table_moved_off_innodb_is_refused_and_closed(engine: Engine) {
        use crate::db::{ApplyOutcome, ApplyStage, CancelToken, StepKind};

        let connection = live_profile(engine);
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("{engine:?}: `{sql}` failed: {error}"))
        };
        run("DROP TABLE IF EXISTS dbdelve_test_moved_engine");
        run(
            "CREATE TABLE dbdelve_test_moved_engine (id INT PRIMARY KEY, label TEXT) \
             ENGINE = InnoDB",
        );
        let insert = format!(
            "INSERT INTO {} ({}, {}) VALUES ('1', 'new')",
            engine.qualified("dbdelve_dev", "dbdelve_test_moved_engine"),
            engine.quote_identifier("id"),
            engine.quote_identifier("label"),
        );
        let steps = [VerifiedStep {
            sql: crate::sql::generated_writes(engine, &insert)
                .and_then(|mut statements| statements.pop())
                .unwrap_or_else(|| panic!("{engine:?}: the gate refuses `{insert}`")),
            kind: StepKind::Insert,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        }];
        run("ALTER TABLE dbdelve_test_moved_engine ENGINE = MyISAM");

        let outcome = connection.apply_verified(&steps, &CancelToken::default());

        assert!(
            matches!(
                &outcome,
                ApplyOutcome::Failed { stage: ApplyStage::Begin, error }
                    if error.message.contains("MyISAM")
            ),
            "{engine:?}: {outcome:?}"
        );
        // Refused with 1568 inside a transaction.
        run("SET TRANSACTION ISOLATION LEVEL READ COMMITTED");
        let rows = run("SELECT count(*) FROM dbdelve_test_moved_engine");
        run("DROP TABLE dbdelve_test_moved_engine");
        assert_eq!(rows.rows[0].get(0), Some("0"), "{engine:?}");
    }

    #[test]
    fn a_table_is_opened_for_its_metadata_lock_by_a_read_of_no_rows() {
        assert_eq!(
            metadata_lock_sql(Engine::MySql, "shop", "order`s"),
            "SELECT 1 FROM `shop`.`order``s` LIMIT 0"
        );
    }

    /// An apply with `autocommit` off, after a write of the user's in it, is
    /// refused before its `BEGIN`, which would commit that write; the user's
    /// transaction is theirs to end, and `ROLLBACK` still undoes the write.
    fn live_an_apply_with_autocommit_off_is_refused_and_leaves_the_users_write_open(
        engine: Engine,
    ) {
        use crate::db::{ApplyOutcome, ApplyStage, CancelToken, StepKind};

        let connection = live_profile(engine);
        let table = engine.qualified("dbdelve_dev", "conformance");
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("{engine:?}: `{sql}` failed: {error}"))
        };
        let delete = format!("DELETE FROM {table} WHERE id IN (931, 932)");
        run(&delete);
        run(&format!(
            "INSERT INTO {table} (id, label) VALUES (931, 'old')"
        ));
        let insert = format!(
            "INSERT INTO {table} ({}, {}) VALUES ('932', 'new')",
            engine.quote_identifier("id"),
            engine.quote_identifier("label"),
        );
        let steps = [VerifiedStep {
            sql: crate::sql::generated_writes(engine, &insert)
                .and_then(|mut statements| statements.pop())
                .unwrap_or_else(|| panic!("{engine:?}: the gate refuses `{insert}`")),
            kind: StepKind::Insert,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        }];
        run("SET autocommit = 0");
        run(&format!(
            "UPDATE {table} SET label = 'users' WHERE id = 931"
        ));
        let outcome = connection.apply_verified(&steps, &CancelToken::default());
        assert_eq!(
            outcome,
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: crate::db::in_a_transaction(),
            },
            "{engine:?}"
        );
        run("ROLLBACK");
        run("SET autocommit = 1");
        let label = run(&format!("SELECT label FROM {table} WHERE id = 931"));
        assert_eq!(
            label.rows[0].get(0),
            Some("old"),
            "{engine:?}: nothing committed"
        );
        let added = run(&format!("SELECT id FROM {table} WHERE id = 932"));
        assert!(added.rows.is_empty(), "{engine:?}: the apply wrote nothing");
        run(&delete);
    }

    /// Drops scratch tables when a test ends, panicking or not.
    struct Scratch<'a>(&'a Connection, &'a [&'a str]);

    impl Scratch<'_> {
        fn drop_all(&self) {
            for name in self.1 {
                let _ = self.0.query(
                    &format!("DROP TABLE IF EXISTS {name}; DROP VIEW IF EXISTS {name}"),
                    Fetch::default(),
                );
            }
        }
    }

    impl Drop for Scratch<'_> {
        fn drop(&mut self) {
            self.drop_all();
        }
    }

    /// One column of each listed type, with a value that shows how it renders.
    const TYPE_SAMPLES: &[(&str, &str)] = &[
        ("tinyint", "-5"),
        ("tinyint unsigned", "250"),
        ("smallint", "-300"),
        ("mediumint", "-8388608"),
        ("int", "42"),
        ("int unsigned", "4000000000"),
        ("bigint", "9007199254740993"),
        ("bigint unsigned", "18446744073709551615"),
        ("decimal(10,2)", "-12.50"),
        ("double", "0.30000000000000004"),
        ("char(3)", "'ab'"),
        ("varchar(32)", "'h''e llo, \\\\ {a: 1}'"),
        ("varchar(32)", "''"),
        ("tinytext", "'tiny'"),
        ("text", "'tab\\there\\nnewline \u{fc}n\u{ef}'"),
        ("mediumtext", "'medium'"),
        ("longtext", "'long'"),
        ("date", "'2024-02-29'"),
        ("time(6)", "'12:34:56.123456'"),
        ("time", "'-838:59:59'"),
        ("datetime(6)", "'2024-02-29 12:34:56.123456'"),
        ("timestamp(6) NULL", "'2024-06-01 00:00:00.5'"),
        ("year", "2024"),
        ("enum('a','b')", "'b'"),
        ("set('x','y')", "'x,y'"),
    ];

    /// Types left off the list because `=` against the text the grid renders for
    /// them finds nothing, on the engines it holds on: a `FLOAT` is compared to
    /// the text as a double, which it is not, a `JSON` value is never equal to a
    /// string, and the byte types render as `0x…` and are written back as that
    /// text. MariaDB's `JSON` is a `LONGTEXT` the catalog query tells by its
    /// check; the text equals itself there, and the type is left off all the
    /// same.
    const UNMATCHED_SAMPLES: &[(&str, &str, &[Engine])] = &[
        ("float", "0.1", &[Engine::MySql, Engine::MariaDb]),
        ("json", "'{\"a\": [1,   2]}'", &[Engine::MySql]),
        ("bit(8)", "b'101'", &[Engine::MySql, Engine::MariaDb]),
        ("binary(4)", "0x6162", &[Engine::MySql, Engine::MariaDb]),
        (
            "varbinary(8)",
            "0xdeadbeef",
            &[Engine::MySql, Engine::MariaDb],
        ),
        ("tinyblob", "0x00ff", &[Engine::MySql, Engine::MariaDb]),
        ("blob", "0x00ff", &[Engine::MySql, Engine::MariaDb]),
        ("mediumblob", "0x00ff", &[Engine::MySql, Engine::MariaDb]),
        ("longblob", "0x00ff", &[Engine::MySql, Engine::MariaDb]),
    ];

    /// Types left off the list that nothing was matched with: the grid is
    /// read-only and says which column is why.
    const UNLISTED_SAMPLES: &[(&str, &str)] = &[("geometry", "ST_GeomFromText('POINT(1 2)')")];

    fn live_every_listed_type_matches_its_row_by_its_rendered_text(engine: Engine) {
        let connection = live(engine);
        let scratch = Scratch(
            &connection,
            &[
                "dbdelve_keyless_types",
                "dbdelve_keyless_probe",
                "dbdelve_keyless_view",
            ],
        );
        scratch.drop_all();
        let run = |sql: &str| connection.query(sql, Fetch::default());
        // A `timestamp` is matched by its value only under a fixed-offset zone.
        run("SET SESSION time_zone = '+00:00'").expect("the session zone is set");
        let columns: Vec<String> = TYPE_SAMPLES
            .iter()
            .enumerate()
            .map(|(index, (declared, _))| format!("c{index} {declared}"))
            .collect();
        let values: Vec<&str> = TYPE_SAMPLES.iter().map(|(_, value)| *value).collect();
        run(&format!(
            "CREATE TABLE dbdelve_keyless_types ({})",
            columns.join(", ")
        ))
        .expect("the scratch table is built");
        run(&format!(
            "INSERT INTO dbdelve_keyless_types VALUES ({})",
            values.join(", ")
        ))
        .expect("the scratch row is inserted");

        let read = run("SELECT * FROM dbdelve_keyless_types").expect("the row reads");
        let edit = read.edit.clone().unwrap_or_else(|| {
            panic!(
                "every column is of a listed type: {:?}",
                read.read_only_reason
            )
        });
        assert_eq!(
            edit.row_match,
            crate::db::RowMatch::EveryColumn { fixed: vec![] }
        );
        assert_eq!(edit.keys.len(), TYPE_SAMPLES.len());
        let count = |column: &str, literal: &str| {
            run(&format!(
                "SELECT COUNT(*) FROM dbdelve_keyless_types WHERE {} = {literal}",
                engine.quote_identifier(column)
            ))
            .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string())
            .map_err(|error| error.message)
        };
        for (index, (declared, value)) in TYPE_SAMPLES.iter().enumerate() {
            let column = &read.columns[index];
            let rendered = read.rows[0].get(index).expect("a value");
            // The literal the keyless WHERE writes for it.
            let literal = engine.quote_value(rendered, column.data_type.as_deref());
            assert_eq!(
                count(&column.name, &literal).as_deref(),
                Ok("1"),
                "{declared}: {value} -> {rendered}"
            );
        }

        for (declared, value, finds_nothing) in UNMATCHED_SAMPLES {
            let scratch = Scratch(&connection, &["dbdelve_keyless_probe"]);
            scratch.drop_all();
            run(&format!(
                "CREATE TABLE dbdelve_keyless_probe (c {declared})"
            ))
            .expect("the scratch table is built");
            run(&format!(
                "INSERT INTO dbdelve_keyless_probe VALUES ({value})"
            ))
            .expect("the scratch row is inserted");
            let read = run("SELECT * FROM dbdelve_keyless_probe").expect("the row reads");
            assert!(read.edit.is_none(), "{declared}");
            let kind = declared.split('(').next().unwrap_or(declared);
            assert!(
                read.read_only_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains(&format!("c ({kind})"))),
                "{declared}: {:?}",
                read.read_only_reason
            );
            if finds_nothing.contains(&engine) {
                let rendered = read.rows[0].get(0).expect("a value");
                let counted = run(&format!(
                    "SELECT COUNT(*) FROM dbdelve_keyless_probe WHERE c = {}",
                    engine.quote_literal(rendered)
                ))
                .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string())
                .map_err(|error| error.message);
                assert_ne!(counted.as_deref(), Ok("1"), "{declared}: {rendered}");
            }
        }

        for (declared, value) in UNLISTED_SAMPLES {
            let scratch = Scratch(&connection, &["dbdelve_keyless_probe"]);
            scratch.drop_all();
            run(&format!(
                "CREATE TABLE dbdelve_keyless_probe (c {declared})"
            ))
            .expect("the scratch table is built");
            run(&format!(
                "INSERT INTO dbdelve_keyless_probe VALUES ({value})"
            ))
            .expect("the scratch row is inserted");
            let read = run("SELECT * FROM dbdelve_keyless_probe").expect("the row reads");
            assert!(read.edit.is_none(), "{declared}");
            let kind = declared.split('(').next().unwrap_or(declared);
            assert!(
                read.read_only_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains(&format!("c ({kind})"))),
                "{declared}: {:?}",
                read.read_only_reason
            );
        }

        // A column the server computes is matched and never set; a default it
        // computes is an ordinary column. A unique index is no primary key.
        scratch.drop_all();
        run("CREATE TABLE dbdelve_keyless_probe (
                a int NOT NULL UNIQUE,
                g int AS (a + 1) STORED,
                v int AS (a + 2) VIRTUAL,
                d datetime DEFAULT CURRENT_TIMESTAMP,
                x int DEFAULT (3)
            )")
        .expect("the table is built");
        run("INSERT INTO dbdelve_keyless_probe (a, x) VALUES (1, 4)").expect("a row");
        let computed = run("SELECT * FROM dbdelve_keyless_probe").expect("the row reads");
        assert_eq!(
            computed
                .edit
                .expect("a unique index alone is no key")
                .row_match,
            crate::db::RowMatch::EveryColumn { fixed: vec![1, 2] },
            "{:?}",
            computed.read_only_reason
        );
        scratch.drop_all();

        // A view over a table with no primary key names no row of its own.
        run("CREATE TABLE dbdelve_keyless_probe (c int)").expect("the table is built");
        run("CREATE VIEW dbdelve_keyless_view AS SELECT c FROM dbdelve_keyless_probe")
            .expect("the view is built");
        let viewed = run("SELECT * FROM dbdelve_keyless_view").expect("the view reads");
        assert!(viewed.edit.is_none());
        assert_eq!(viewed.read_only_reason, None);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MYSQL_URL"]
    fn live_every_listed_type_matches_its_row_by_its_rendered_text_on_mysql() {
        live_every_listed_type_matches_its_row_by_its_rendered_text(Engine::MySql);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MARIADB_URL"]
    fn live_every_listed_type_matches_its_row_by_its_rendered_text_on_mariadb() {
        live_every_listed_type_matches_its_row_by_its_rendered_text(Engine::MariaDb);
    }

    fn conformance_subject(engine: Engine) -> crate::db::conformance::Subject {
        use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
        Subject {
            connection: live_profile(engine),
            target: crate::db::Target::built_in(engine),
            schema: "dbdelve_dev",
            relation: "conformance",
            key: "id",
            columns: &COLUMNS,
            read: sql_read(engine, "dbdelve_dev"),
            endless_rows: None,
            endless: LIVE_ENDLESS_SELECT,
            runaway: LIVE_SLOW_SELECT,
            read_only_refusal: "READ ONLY",
            fixture: Some(Fixture {
                types: &[
                    "int",
                    "varchar",
                    "bigint",
                    "decimal",
                    "double",
                    "tinyint",
                    "date",
                    "datetime",
                    "varbinary",
                ],
                renders: &[],
                find: Box::new(move |key| sql_find(engine, "dbdelve_dev", key)),
            }),
            _guard: None,
        }
    }

    fn conformance_on_mysql() -> crate::db::conformance::Subject {
        conformance_subject(Engine::MySql)
    }

    fn conformance_on_mariadb() -> crate::db::conformance::Subject {
        conformance_subject(Engine::MariaDb)
    }

    crate::db::conformance::suite!(
        live_conformance_on_mysql,
        "requires a local MySQL server configured through dbdelve_MYSQL_URL",
        conformance_on_mysql:
        connects,
        query_round_trip,
        catalog_round_trip,
        structure_round_trip,
        types_render_as_expected,
        cancel_stops_a_long_query,
        row_limit_stops_an_eligible_read,
        row_limit_drains_an_ineligible_read,
        capped_read_keeps_the_users_transaction,
        read_only_session_refuses_a_write,
        denied_functions_agree_with_the_server,
        session_settings_agree_with_the_server,
        executable_comments_agree_with_the_server,
        comment_forms_agree_with_the_server,
        generated_writes_round_trip,
        generated_draft_round_trip,
        verified_draft_round_trip,
        verified_keyless_round_trip,
    );

    crate::db::conformance::suite!(
        live_conformance_on_mariadb,
        "requires a local MariaDB server configured through dbdelve_MARIADB_URL",
        conformance_on_mariadb:
        connects,
        query_round_trip,
        catalog_round_trip,
        structure_round_trip,
        types_render_as_expected,
        cancel_stops_a_long_query,
        row_limit_stops_an_eligible_read,
        row_limit_drains_an_ineligible_read,
        capped_read_keeps_the_users_transaction,
        read_only_session_refuses_a_write,
        denied_functions_agree_with_the_server,
        session_settings_agree_with_the_server,
        executable_comments_agree_with_the_server,
        comment_forms_agree_with_the_server,
        generated_writes_round_trip,
        generated_draft_round_trip,
        verified_draft_round_trip,
        verified_keyless_round_trip,
    );

    #[test]
    #[ignore = "requires a local MySQL server configured through dbdelve_MYSQL_URL"]
    fn live_binary_edits_round_trip_on_mysql() {
        crate::db::conformance::binary_edits_round_trip(
            &live_profile(Engine::MySql),
            crate::db::Target::built_in(Engine::MySql),
            "dbdelve_dev",
            "varbinary(16)",
        );
    }

    #[test]
    #[ignore = "requires a local MariaDB server configured through dbdelve_MARIADB_URL"]
    fn live_binary_edits_round_trip_on_mariadb() {
        crate::db::conformance::binary_edits_round_trip(
            &live_profile(Engine::MariaDb),
            crate::db::Target::built_in(Engine::MariaDb),
            "dbdelve_dev",
            "blob",
        );
    }

    on_both_servers!(
        live_an_apply_with_autocommit_off_is_refused_and_leaves_the_users_write_open,
        live_a_password_command_signs_in_the_session_and_its_cancel,
        live_reads_run_at_once_take_the_time_of_one,
        live_a_cancel_stops_every_read_run_at_once,
        live_a_row_limit_keeps_the_first_rows_and_counts_the_rest,
        live_a_fed_query_hands_its_typed_rows_to_the_feed,
        live_a_call_keeps_each_result_set_and_caps_its_rows_separately,
        live_a_call_caps_its_result_sets_and_finishes_the_procedure,
        live_a_read_past_the_limit_is_stopped_rather_than_drained,
        live_a_read_inside_the_users_transaction_is_stopped_and_the_transaction_kept,
        live_a_killed_session_is_lost_and_a_failed_statement_is_not,
        live_a_procedure_the_server_cannot_parse_leaves_the_transaction_open,
        live_a_ddl_statement_failing_after_its_implicit_commit_ends_the_transaction,
        live_a_cancel_stops_a_running_statement_without_closing_the_session,
        live_a_statement_timeout_bounds_a_select_and_a_write_only_on_mariadb,
        live_only_the_modes_that_tolerate_an_unchecked_certificate_connect,
        live_the_development_database_is_fully_seeded,
        live_the_databases_list_flags_the_one_connected_to,
        live_a_blank_database_connects_to_none,
        live_a_database_copy_preserves_an_auto_increment_zero_or_stops,
        live_query_round_trip,
        live_a_write_reports_the_rows_it_affected,
        live_an_approved_write_session_carries_the_lock_wait,
        live_a_statements_warnings_arrive_as_messages,
        live_a_multi_statement_submission_counts_the_warnings_it_cannot_list,
        live_a_multi_statement_selection_keeps_one_result_shape,
        live_a_column_is_tagged_with_the_type_the_server_would_name,
        live_catalog_round_trip,
        live_the_editor_runs_while_the_initial_catalog_holds_its_session,
        live_the_selected_database_is_listed_even_when_the_server_owns_it,
        live_an_empty_database_is_listed,
        live_table_copy_preserves_values_over_generated_looking_defaults,
        live_structure_round_trip,
        live_a_column_comment_reads_back_and_an_uncommented_column_has_none,
        live_an_enum_columns_values_read_back_and_a_set_offers_none,
        live_a_single_table_select_is_editable_by_its_primary_key,
        live_an_aliased_or_computed_column_reports_what_the_table_calls_it,
        live_a_join_an_aggregate_or_a_missing_key_is_not_editable,
        live_a_table_without_transactions_is_not_editable,
        live_an_apply_to_a_table_moved_off_innodb_is_refused_and_closed,
        live_a_keyless_edit_after_a_write_a_trigger_follows_is_refused,
        live_the_foreign_key_fixtures_are_seeded,
        live_a_composite_foreign_key_arrives_as_one_key_per_column_in_key_order,
        live_a_foreign_key_across_databases_names_the_database_it_references,
        live_a_table_referencing_nothing_reports_no_foreign_keys,
        live_the_rendered_foreign_key_ddl_survives_beside_the_structured_form,
        live_the_ddl_of_a_table_and_a_view_is_the_servers_own,
        live_the_ddl_of_a_routine_is_the_whole_statement,
        live_a_schema_graph_reads_the_seeds_keys_back,
        live_a_unique_index_on_a_prefix_makes_its_column_unique,
        live_a_cancel_on_its_own_connection_stops_a_catalog_statement,
        live_a_cancel_before_a_schema_graph_read_drops_it_unsent,
    );
}
