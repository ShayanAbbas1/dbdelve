use std::collections::HashSet;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::task::Poll;
use std::time::{Duration, Instant};

use futures_util::{Stream, StreamExt, stream};
use geozero::{CoordDimensions, ToWkt, wkb::Ewkb};
use tokio::runtime::Runtime;
use tokio_postgres::{
    AsyncMessage, CancelToken, NoTls, SimpleQueryMessage, SimpleQueryStream, config::Host,
    error::SqlState,
};

use crate::tls;

use super::ssh::{self, Bridged, SocketBridge};
use super::tunnel::{Tunnel, tunnelled};
use super::{
    ApplyOutcome, ApplyStage, Catalog, Column, DbError, EditTarget, Engine, ExportDdl, Feed, Fetch,
    GraphCancel, IncomingKey, Properties, QueryResult, RelationKind, Row, RowBuilder, RowMatch,
    SchemaGraph, Sending, Sequences, ServerConfig, Sizes, Stopped, Structure, VerifiedStep,
    assemble_catalog, assemble_databases, assemble_foreign_keys, assemble_references,
    assemble_schema_graph, assemble_sequences, assemble_sizes, assemble_structure, create_table,
    hex_cell, non_utf8_error, optional_cell, plain_error, required_cell, schema_literals,
    split_foreign_keys, terminated, time_zone_statement,
};

mod pgpass;
mod service;

/// The port the server listens on when the profile does not say.
pub(super) const DEFAULT_PORT: u16 = 5432;

const DATABASES_SQL: &str = "
SELECT datname AS name, datname = current_database() AS is_current
FROM pg_database
WHERE datallowconn AND NOT datistemplate
ORDER BY datname";

const RELATIONS_SQL: &str = "
SELECT
    namespace.nspname AS schema_name,
    class.relname AS relation_name,
    CASE class.relkind
        WHEN 'r' THEN 'table'
        WHEN 'p' THEN 'partitioned_table'
        WHEN 'v' THEN 'view'
        WHEN 'm' THEN 'materialized_view'
        WHEN 'f' THEN 'foreign_table'
    END AS relation_kind,
    -- A subquery rather than a join: `pg_inherits` holds legacy inheritance
    -- too, and a table with two ordinary parents would come back as two
    -- relations. A partition has exactly one parent, so this stays scalar.
    -- Restricted to the child's own schema because the sidebar nests by name
    -- within a schema, and a parent elsewhere would nest the child under
    -- whatever happened to share its name.
    (
        SELECT parent.relname
        FROM pg_catalog.pg_inherits AS inheritance
        JOIN pg_catalog.pg_class AS parent
            ON parent.oid = inheritance.inhparent
        WHERE inheritance.inhrelid = class.oid
            AND parent.relkind = 'p'
            AND parent.relnamespace = class.relnamespace
    ) AS partition_of,
    -- As the bytes stored, decoded here: any conversion on the server fails on
    -- a byte it has no character for (0x9D in a WIN1252 database), and one such
    -- comment would cost the whole sidebar.
    pg_catalog.encode(pg_catalog.convert_to(
        description.description,
        pg_catalog.getdatabaseencoding()
    ), 'hex') AS relation_comment_hex,
    pg_catalog.getdatabaseencoding() AS relation_comment_encoding
FROM pg_catalog.pg_class AS class
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
LEFT JOIN pg_catalog.pg_description AS description
    ON description.objoid = class.oid
    AND description.classoid = 'pg_catalog.pg_class'::pg_catalog.regclass
    AND description.objsubid = 0
WHERE class.relkind IN ('r', 'p', 'v', 'm', 'f')
    AND namespace.nspname <> 'information_schema'
    AND namespace.nspname NOT LIKE 'pg\\_%' ESCAPE '\\'
ORDER BY namespace.nspname, class.relname
";

// Apart from `RELATIONS_SQL` because `pg_total_relation_size` takes a lock on
// each relation it measures, and a table behind an `ACCESS EXCLUSIVE` lock would
// hold the sidebar, and every query queued behind it, until that lock is let go.
const SIZES_SQL: &str = "
WITH sized AS (
    SELECT
        class.oid,
        class.relkind,
        namespace.nspname,
        class.relname,
        -- Pages as of the last VACUUM or ANALYZE, not `pg_total_relation_size`:
        -- that stats every file of every relation, and databases with thousands
        -- of partitions would pay for all of them on every catalog load.
        -- Zero pages is a table never analyzed (`reltuples < 0` from PG14,
        -- `reltuples = 0` before it) or an empty one, and would claim 0 B for
        -- the first. Those are measured instead: autovacuum only analyzes once
        -- ~50 rows changed, so they are nearly always the few small tables it
        -- never reached, and their files are cheap to stat.
        CASE
        WHEN class.relkind = 'p' THEN NULL
        WHEN class.reltuples < 0 OR class.relpages = 0 THEN
            pg_catalog.pg_total_relation_size(class.oid)
        ELSE
            (
                class.relpages::bigint
                + COALESCE((
                    SELECT toast.relpages
                    FROM pg_catalog.pg_class AS toast
                    WHERE toast.oid = class.reltoastrelid
                ), 0)
                + COALESCE((
                    SELECT sum(idx.relpages)
                    FROM pg_catalog.pg_index AS i
                    JOIN pg_catalog.pg_class AS idx ON idx.oid = i.indexrelid
                    WHERE i.indrelid = class.oid
                ), 0)
            )::bigint * current_setting('block_size')::bigint
        END AS size_bytes,
        -- The planner's estimate, as of the same VACUUM or ANALYZE. Below zero
        -- is the never-analyzed mark from PG14; before it that mark is a zero,
        -- which the status bar never shows as an estimate.
        CASE
        WHEN class.relkind = 'p' OR class.reltuples < 0 THEN NULL
        ELSE class.reltuples::bigint
        END AS row_estimate
    FROM pg_catalog.pg_class AS class
    JOIN pg_catalog.pg_namespace AS namespace
        ON namespace.oid = class.relnamespace
    WHERE class.relkind IN ('r', 'm', 'p')
        AND namespace.nspname <> 'information_schema'
        AND namespace.nspname NOT LIKE 'pg\\_%' ESCAPE '\\'
)
SELECT
    parent.nspname AS schema_name,
    parent.relname AS relation_name,
    -- A partitioned table stores nothing itself, so it is the sum of every
    -- partition under it, at any depth and in any schema. `pg_partition_tree`
    -- is PG12+; on older servers this query fails and sizes are not shown.
    CASE
    WHEN parent.relkind = 'p' THEN
        COALESCE((
            SELECT sum(leaf.size_bytes)
            FROM pg_catalog.pg_partition_tree(parent.oid) AS tree
            JOIN sized AS leaf ON leaf.oid = tree.relid
        ), 0)::bigint
    ELSE parent.size_bytes
    END AS size_bytes,
    -- Only when every leaf has one: a partition never analyzed, or one this
    -- does not measure (a foreign table), would make the sum an undercount.
    CASE
    WHEN parent.relkind = 'p' THEN (
        SELECT CASE WHEN bool_and(leaf.row_estimate IS NOT NULL) THEN sum(leaf.row_estimate) END
        FROM pg_catalog.pg_partition_tree(parent.oid) AS tree
        LEFT JOIN sized AS leaf ON leaf.oid = tree.relid
        WHERE tree.isleaf
    )::bigint
    ELSE parent.row_estimate
    END AS row_estimate
FROM sized AS parent
";

// The names alone: a sequence's current value is null without USAGE or SELECT
// on it, and a listing has no use for it.
const SEQUENCES_SQL: &str = "
SELECT schemaname AS schema_name,
       sequencename AS sequence_name
FROM pg_catalog.pg_sequences
WHERE schemaname <> 'information_schema'
    AND schemaname NOT LIKE 'pg\\_%' ESCAPE '\\'
ORDER BY 1, 2
";

// The definition and not the sequence's position: `last_value` is not read.
const SEQUENCE_PARTS_SQL: &str = "
SELECT data_type::text AS data_type,
       increment_by::text AS increment_by,
       min_value::text AS min_value,
       max_value::text AS max_value,
       start_value::text AS start_value,
       cache_size::text AS cache_size,
       cycle::text AS cycle
FROM pg_catalog.pg_sequences
WHERE schemaname = {schema} AND sequencename = {relation}
";

const ROUTINES_SQL: &str = "
SELECT
    namespace.nspname AS schema_name,
    procedure.proname AS routine_name,
    CASE procedure.prokind
        WHEN 'f' THEN 'function'
        WHEN 'p' THEN 'procedure'
    END AS routine_kind,
    pg_catalog.pg_get_function_identity_arguments(procedure.oid) AS identity_arguments,
    COALESCE(pg_catalog.pg_get_function_result(procedure.oid), '') AS result_type,
    language.lanname AS language,
    pg_catalog.pg_get_functiondef(procedure.oid) AS definition
-- Extension-owned routines are excluded. PostGIS alone installs some 750 of
-- them into `public`, and fetching every body at connect buries the handful of
-- routines the user actually wrote.
FROM pg_catalog.pg_proc AS procedure
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = procedure.pronamespace
JOIN pg_catalog.pg_language AS language
    ON language.oid = procedure.prolang
WHERE procedure.prokind IN ('f', 'p')
    AND namespace.nspname <> 'information_schema'
    AND namespace.nspname NOT LIKE 'pg\\_%' ESCAPE '\\'
    AND NOT EXISTS (
        SELECT 1
        FROM pg_catalog.pg_depend AS dependency
        WHERE dependency.objid = procedure.oid
            AND dependency.classid = 'pg_catalog.pg_proc'::regclass
            AND dependency.deptype = 'e'
    )
ORDER BY namespace.nspname, procedure.proname, identity_arguments
";

// The four structure queries name one relation, so they carry `{schema}` and
// `{relation}` placeholders substituted by `structure_sql`.
const STRUCTURE_COLUMNS_SQL: &str = "
SELECT
    attribute.attname AS column_name,
    pg_catalog.format_type(attribute.atttypid, attribute.atttypmod) AS data_type,
    CASE WHEN attribute.attnotnull THEN 'no' ELSE 'yes' END AS nullable,
    -- An identity column has no pg_attrdef row, so reading only the default
    -- would report that the user must supply a value the server generates.
    CASE
        WHEN attribute.attidentity = 'a' THEN 'GENERATED ALWAYS AS IDENTITY'
        WHEN attribute.attidentity = 'd' THEN 'GENERATED BY DEFAULT AS IDENTITY'
        -- A generated column's expression lives where a default's does.
        -- `attgenerated` is new in 12, so it is read through the row as JSON,
        -- where an older server has no such key rather than no such column.
        WHEN to_jsonb(attribute) ->> 'attgenerated' IN ('s', 'v') THEN CONCAT(
            'GENERATED ALWAYS AS (',
            pg_catalog.pg_get_expr(attribute_default.adbin, attribute_default.adrelid),
            CASE to_jsonb(attribute) ->> 'attgenerated' WHEN 's' THEN ') STORED' ELSE ') VIRTUAL' END
        )
        ELSE COALESCE(
            pg_catalog.pg_get_expr(attribute_default.adbin, attribute_default.adrelid),
            ''
        )
    END AS column_default,
    -- As bytes, because a SQL_ASCII database keeps whatever bytes it was given
    -- and a comment is free text: one that is not UTF-8 would fail the whole
    -- row, and the tab with it. There the conversion is to its own encoding,
    -- which hands the bytes over as stored where UTF8 would refuse them.
    COALESCE(pg_catalog.encode(pg_catalog.convert_to(
        pg_catalog.col_description(attribute.attrelid, attribute.attnum),
        CASE pg_catalog.getdatabaseencoding() WHEN 'SQL_ASCII' THEN 'SQL_ASCII' ELSE 'UTF8' END
    ), 'hex'), '') AS column_comment_hex,
    -- An enum's labels as a JSON array, through every domain a column's type
    -- is built on: a domain names its own base, which may be another domain.
    -- An array of enums has a type of its own and lists nothing. As bytes,
    -- for the reason the comment is.
    COALESCE(pg_catalog.encode(pg_catalog.convert_to(
        (
            SELECT pg_catalog.json_agg(enum_entry.enumlabel ORDER BY enum_entry.enumsortorder)::text
            FROM pg_catalog.pg_enum AS enum_entry
            WHERE enum_entry.enumtypid IN (
                WITH RECURSIVE base (type_oid) AS (
                    SELECT attribute.atttypid
                    UNION ALL
                    SELECT domain_type.typbasetype
                    FROM pg_catalog.pg_type AS domain_type
                    JOIN base ON domain_type.oid = base.type_oid
                    WHERE domain_type.typtype = 'd'
                )
                SELECT type_oid FROM base
            )
        ),
        CASE pg_catalog.getdatabaseencoding() WHEN 'SQL_ASCII' THEN 'SQL_ASCII' ELSE 'UTF8' END
    ), 'hex'), '') AS column_choices_hex
FROM pg_catalog.pg_attribute AS attribute
JOIN pg_catalog.pg_class AS class
    ON class.oid = attribute.attrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
LEFT JOIN pg_catalog.pg_attrdef AS attribute_default
    ON attribute_default.adrelid = class.oid
    AND attribute_default.adnum = attribute.attnum
WHERE namespace.nspname = {schema}
    AND class.relname = {relation}
    AND attribute.attnum > 0
    AND NOT attribute.attisdropped
ORDER BY attribute.attnum
";

// A key column's own rendering leaves out its order, which `indoption` holds:
// bit 1 for DESC, bit 2 for NULLS FIRST, each spelled only where it is not the
// default for the direction. Columns past `indnkeyatts` are INCLUDE columns.
const STRUCTURE_INDEXES_SQL: &str = "
SELECT
    index_class.relname AS object_name,
    CASE
        WHEN index_entry.indisprimary THEN 'primary'
        WHEN index_entry.indisunique THEN 'unique'
        ELSE 'plain'
    END AS index_kind,
    (
        SELECT string_agg(
            pg_catalog.pg_get_indexdef(index_entry.indexrelid, key, true)
                || CASE index_entry.indoption[key - 1] & 3
                    WHEN 1 THEN ' DESC NULLS LAST'
                    WHEN 2 THEN ' NULLS FIRST'
                    WHEN 3 THEN ' DESC'
                    ELSE ''
                END,
            chr(31) ORDER BY key
        )
        FROM generate_series(1, index_entry.indnkeyatts) AS key
    ) AS index_columns,
    pg_catalog.pg_get_expr(index_entry.indpred, index_entry.indrelid, true) AS index_predicate,
    pg_catalog.pg_get_indexdef(index_entry.indexrelid) AS definition
FROM pg_catalog.pg_index AS index_entry
JOIN pg_catalog.pg_class AS index_class
    ON index_class.oid = index_entry.indexrelid
JOIN pg_catalog.pg_class AS class
    ON class.oid = index_entry.indrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
WHERE namespace.nspname = {schema}
    AND class.relname = {relation}
ORDER BY index_class.relname
";

const STRUCTURE_CONSTRAINTS_SQL: &str = "
SELECT
    table_constraint.conname AS object_name,
    pg_catalog.pg_get_constraintdef(table_constraint.oid) AS definition
FROM pg_catalog.pg_constraint AS table_constraint
JOIN pg_catalog.pg_class AS class
    ON class.oid = table_constraint.conrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
WHERE namespace.nspname = {schema}
    AND class.relname = {relation}
ORDER BY table_constraint.conname
";

// What a table's `CREATE` says after its column list: a partitioned table's
// key, or a foreign table's server, one row per option.
const TABLE_STORAGE_SQL: &str = "
SELECT
    pg_catalog.pg_get_partkeydef(class.oid) AS partition_key,
    server.srvname AS foreign_server,
    foreign_option.option_name,
    foreign_option.option_value
FROM pg_catalog.pg_class AS class
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
LEFT JOIN pg_catalog.pg_foreign_table AS foreign_table
    ON foreign_table.ftrelid = class.oid
LEFT JOIN pg_catalog.pg_foreign_server AS server
    ON server.oid = foreign_table.ftserver
LEFT JOIN LATERAL pg_catalog.pg_options_to_table(foreign_table.ftoptions) AS foreign_option
    ON true
WHERE namespace.nspname = {schema}
    AND class.relname = {relation}
";

// The structured half of a foreign key, beside the rendered DDL
// `STRUCTURE_CONSTRAINTS_SQL` keeps.
//
// `unnest(conkey, confkey) WITH ORDINALITY` pairs the two arrays here, in the
// server, because they are parallel by definition and nothing outside this
// query knows that. Carrying two `smallint[]` up and zipping them in Rust would
// put an attribute number across the `src/db/` boundary, which is the
// driver-shaped thing hard rule 4 forbids. The ordinality is what keeps a
// composite key's columns in key order.
const STRUCTURE_FOREIGN_KEYS_SQL: &str = "
SELECT
    source_attribute.attname AS column_name,
    referenced_namespace.nspname AS referenced_schema,
    referenced_class.relname AS referenced_table,
    referenced_attribute.attname AS referenced_column
FROM pg_catalog.pg_constraint AS table_constraint
JOIN pg_catalog.pg_class AS class
    ON class.oid = table_constraint.conrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
JOIN pg_catalog.pg_class AS referenced_class
    ON referenced_class.oid = table_constraint.confrelid
JOIN pg_catalog.pg_namespace AS referenced_namespace
    ON referenced_namespace.oid = referenced_class.relnamespace
CROSS JOIN LATERAL unnest(table_constraint.conkey, table_constraint.confkey)
    WITH ORDINALITY AS key(source_attnum, referenced_attnum, key_position)
JOIN pg_catalog.pg_attribute AS source_attribute
    ON source_attribute.attrelid = table_constraint.conrelid
    AND source_attribute.attnum = key.source_attnum
JOIN pg_catalog.pg_attribute AS referenced_attribute
    ON referenced_attribute.attrelid = table_constraint.confrelid
    AND referenced_attribute.attnum = key.referenced_attnum
WHERE namespace.nspname = {schema}
    AND class.relname = {relation}
    AND table_constraint.contype = 'f'
ORDER BY table_constraint.conname, key.key_position
";

// The same catalog read from the referenced side: who points at this relation.
// `conparentid = 0` keeps a key declared on a partitioned table to the one row
// it was declared as: from PG 12 the server clones it onto every partition, and
// each clone would otherwise be listed as a relation of its own.
const REFERENCES_SQL: &str = "
SELECT
    namespace.nspname AS source_schema,
    class.relname AS source_table,
    source_attribute.attname AS column_name,
    referenced_attribute.attname AS referenced_column,
    table_constraint.conname AS constraint_name
FROM pg_catalog.pg_constraint AS table_constraint
JOIN pg_catalog.pg_class AS class
    ON class.oid = table_constraint.conrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
JOIN pg_catalog.pg_class AS referenced_class
    ON referenced_class.oid = table_constraint.confrelid
JOIN pg_catalog.pg_namespace AS referenced_namespace
    ON referenced_namespace.oid = referenced_class.relnamespace
CROSS JOIN LATERAL unnest(table_constraint.conkey, table_constraint.confkey)
    WITH ORDINALITY AS key(source_attnum, referenced_attnum, key_position)
JOIN pg_catalog.pg_attribute AS source_attribute
    ON source_attribute.attrelid = table_constraint.conrelid
    AND source_attribute.attnum = key.source_attnum
JOIN pg_catalog.pg_attribute AS referenced_attribute
    ON referenced_attribute.attrelid = table_constraint.confrelid
    AND referenced_attribute.attnum = key.referenced_attnum
WHERE referenced_namespace.nspname = {schema}
    AND referenced_class.relname = {relation}
    AND table_constraint.contype = 'f'
    AND table_constraint.conparentid = 0
ORDER BY namespace.nspname, class.relname, table_constraint.conname, key.key_position
";

// The ER diagram's three reads, each over whole schemas. A diagram draws base
// tables, so partitions (`relispartition`) are left out wherever a table is
// named: they are folded into the parent the diagram draws instead. A table
// with no columns still comes back, as one row of NULLs, so it is drawn.
const GRAPH_COLUMNS_SQL: &str = "
SELECT
    namespace.nspname AS table_schema,
    class.relname AS table_name,
    attribute.attname AS column_name,
    pg_catalog.format_type(attribute.atttypid, attribute.atttypmod) AS data_type,
    CASE WHEN attribute.attnotnull THEN 'no' ELSE 'yes' END AS nullable
FROM pg_catalog.pg_class AS class
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
LEFT JOIN pg_catalog.pg_attribute AS attribute
    ON attribute.attrelid = class.oid
    AND attribute.attnum > 0
    AND NOT attribute.attisdropped
WHERE namespace.nspname IN ({schemas})
    AND class.relkind IN ('r', 'p')
    AND NOT class.relispartition
ORDER BY namespace.nspname, class.relname, attribute.attnum
";

// From the indexes rather than the constraints, because a unique index makes a
// column as unique as a constraint does. A partial index or one over an
// expression does not, nor does an index still being built; columns past
// `indnkeyatts` are `INCLUDE`d, not key.
const GRAPH_UNIQUE_KEYS_SQL: &str = "
SELECT
    namespace.nspname AS table_schema,
    class.relname AS table_name,
    index_class.relname AS constraint_name,
    attribute.attname AS column_name,
    CASE WHEN index_entry.indisprimary THEN 'primary' ELSE 'unique' END AS key_kind
FROM pg_catalog.pg_index AS index_entry
JOIN pg_catalog.pg_class AS index_class
    ON index_class.oid = index_entry.indexrelid
JOIN pg_catalog.pg_class AS class
    ON class.oid = index_entry.indrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
CROSS JOIN LATERAL generate_series(0, index_entry.indnkeyatts - 1) AS key(position)
JOIN pg_catalog.pg_attribute AS attribute
    ON attribute.attrelid = class.oid
    AND attribute.attnum = index_entry.indkey[key.position]
WHERE namespace.nspname IN ({schemas})
    AND class.relkind IN ('r', 'p')
    AND NOT class.relispartition
    AND index_entry.indisunique
    AND index_entry.indisvalid
    AND index_entry.indpred IS NULL
    AND index_entry.indexprs IS NULL
ORDER BY namespace.nspname, class.relname, index_class.relname, key.position
";

// `conparentid = 0` keeps a key declared on a partitioned table to the one row
// it was declared as, as `REFERENCES_SQL` does; the server's clones of it onto
// each partition, at either end, are not keys anyone wrote.
//
// ponytail: a key declared on one partition alone, or into one, is dropped
// with the partition rather than drawn on its parent, which holds it for only
// some of its rows. Drawing it there, marked as partial, is the upgrade.
const GRAPH_FOREIGN_KEYS_SQL: &str = "
SELECT
    namespace.nspname AS table_schema,
    class.relname AS table_name,
    table_constraint.conname AS constraint_name,
    source_attribute.attname AS column_name,
    referenced_namespace.nspname AS referenced_schema,
    referenced_class.relname AS referenced_table,
    referenced_attribute.attname AS referenced_column
FROM pg_catalog.pg_constraint AS table_constraint
JOIN pg_catalog.pg_class AS class
    ON class.oid = table_constraint.conrelid
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
JOIN pg_catalog.pg_class AS referenced_class
    ON referenced_class.oid = table_constraint.confrelid
JOIN pg_catalog.pg_namespace AS referenced_namespace
    ON referenced_namespace.oid = referenced_class.relnamespace
CROSS JOIN LATERAL unnest(table_constraint.conkey, table_constraint.confkey)
    WITH ORDINALITY AS key(source_attnum, referenced_attnum, key_position)
JOIN pg_catalog.pg_attribute AS source_attribute
    ON source_attribute.attrelid = table_constraint.conrelid
    AND source_attribute.attnum = key.source_attnum
JOIN pg_catalog.pg_attribute AS referenced_attribute
    ON referenced_attribute.attrelid = table_constraint.confrelid
    AND referenced_attribute.attnum = key.referenced_attnum
WHERE namespace.nspname IN ({schemas})
    AND table_constraint.contype = 'f'
    AND table_constraint.conparentid = 0
    AND NOT class.relispartition
    AND NOT referenced_class.relispartition
ORDER BY namespace.nspname, class.relname, table_constraint.conname, key.key_position
";

// Keyed by oid rather than by name: two schemas can hold a table of the same
// name, and the row description says exactly which one the server read.
//
// A table with no primary key answers too, every `in_primary_key` 'no', so that
// it can be named by every column; a view, a foreign table and the rest have
// nothing to write back to and answer nothing. The type is the bare name for
// a built-in and schema-qualified for any other, so a user's `int4` is not
// taken for the built-in one.
const EDIT_COLUMNS_SQL: &str = "
SELECT
    namespace.nspname AS schema_name,
    class.relname AS table_name,
    attribute.attnum AS attribute_number,
    attribute.attname AS column_name,
    CASE WHEN attribute.attnum = ANY (index_entry.indkey) THEN 'yes' ELSE 'no' END
        AS in_primary_key,
    CASE WHEN type_namespace.nspname = 'pg_catalog' THEN type.typname::text
         ELSE type_namespace.nspname || '.' || type.typname END AS type_name,
    -- `attgenerated` is new in 12, so it is read through the row as JSON, where
    -- an older server has no such key rather than no such column: NULL makes
    -- this say 'no', which is right there. 'v' is PostgreSQL 18's virtual column.
    CASE WHEN to_jsonb(attribute) ->> 'attgenerated' IN ('s', 'v') THEN 'yes' ELSE 'no' END
        AS is_generated,
    -- What decides whether a float renders with every digit it needs to read
    -- back as itself (`floats_round_trip`).
    current_setting('extra_float_digits') AS extra_float_digits,
    current_setting('server_version_num') AS server_version_num
FROM pg_catalog.pg_class AS class
JOIN pg_catalog.pg_namespace AS namespace
    ON namespace.oid = class.relnamespace
JOIN pg_catalog.pg_attribute AS attribute
    ON attribute.attrelid = class.oid
JOIN pg_catalog.pg_type AS type
    ON type.oid = attribute.atttypid
JOIN pg_catalog.pg_namespace AS type_namespace
    ON type_namespace.oid = type.typnamespace
LEFT JOIN pg_catalog.pg_index AS index_entry
    ON index_entry.indrelid = class.oid
    AND index_entry.indisprimary
WHERE class.oid = {oid}
    AND (index_entry.indrelid IS NOT NULL OR class.relkind = 'r')
    AND attribute.attnum > 0
    AND NOT attribute.attisdropped
ORDER BY attribute.attnum
";

const CONNECT_TIMEOUT_SECONDS: u64 = 10;
/// The side session's statement timeout, and how long a stop at the row
/// limit waits for the side session before draining instead. A describe
/// there waits on the same locks the user's statement took, and the user's
/// own open transaction can hold them for as long as it likes.
const SIDE_TIMEOUT_SECONDS: u32 = 2;
/// How long a streamed run's first rows wait for the describe beside it
/// before they are shown untyped, to be restyled once it answers.
const TYPES_PATIENCE: Duration = Duration::from_secs(1);

/// What a Postgres profile connects with: a server engine's fields plus the
/// connection service that fills in what they leave blank.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostgresConfig {
    /// `host` may be blank beside a `service`, which answers for it. `user` may
    /// be blank anywhere: the service answers, else the system login.
    pub server: ServerConfig,
    /// libpq's `service`: a section of a connection service file.
    pub service: Option<String>,
}

impl PostgresConfig {
    pub fn endpoint(&self) -> String {
        match &self.service {
            Some(service) if self.server.host.is_empty() => match self.server.port {
                Some(port) => format!("service {service}:{port}"),
                None => format!("service {service}"),
            },
            _ => self.server.endpoint(),
        }
    }

    /// The server to reach, read as a connection opens: before the tunnel, TLS
    /// and the password file, which all use what a service can supply.
    pub fn resolved(&self) -> Result<ServerConfig, DbError> {
        let mut server = service::resolved(self).map_err(plain_error)?;
        // libpq's last word on a user nothing else names: the system login, as
        // psql signs in. Filled here rather than left to the driver so
        // `.pgpass` and a password command look up the name the server is sent.
        if server.user.is_empty() {
            server.user = whoami::username().map_err(|error| {
                plain_error(format!(
                    "No username was given, and the system login name could not be read: {error}"
                ))
            })?;
        }
        Ok(server)
    }
}

pub fn config_from_url(url: &str) -> Result<PostgresConfig, String> {
    let url_parts =
        url::Url::parse(url).map_err(|error| format!("Connection URL is invalid: {error}"))?;
    let has_explicit_port = url_parts.port().is_some()
        || url_parts
            .query_pairs()
            .any(|(key, _)| key.as_ref() == "port");
    // The keys dbdelve owns come out of the URL before the driver sees it.
    // Its parser has a fixed key list and refuses anything outside it, so
    // `sslrootcert` would die as "invalid connection string" and so would
    // `sslmode=verify-full` — naming neither the option nor the reason.
    // dbdelve carries them itself and re-emits an `sslmode` the driver does
    // know.
    let mut sslmode = tls::SslMode::default();
    let mut root_certificate = None;
    let mut client_certificate = None;
    let mut client_key = None;
    let mut service = None;
    let mut passed_through = Vec::new();
    for (key, value) in url_parts.query_pairs() {
        match key.as_ref() {
            "sslmode" => sslmode = tls::SslMode::parse(value.as_ref())?,
            // The driver has no such key, and what a service sets is read on
            // connect: see `service`.
            "service" => service = Some(value.trim().to_string()).filter(|s| !s.is_empty()),
            "sslrootcert" => {
                root_certificate = Some(value.trim().to_string()).filter(|p| !p.is_empty());
            }
            "sslcert" => {
                client_certificate = Some(value.trim().to_string()).filter(|p| !p.is_empty());
            }
            "sslkey" => client_key = Some(value.trim().to_string()).filter(|p| !p.is_empty()),
            _ => passed_through.push((key.into_owned(), value.into_owned())),
        }
    }
    let mut for_driver = url_parts.clone();
    for_driver.set_query(None);
    {
        let mut query = for_driver.query_pairs_mut();
        for (key, value) in &passed_through {
            query.append_pair(key, value);
        }
    }
    let parsed: tokio_postgres::Config = for_driver
        .as_str()
        .parse()
        .map_err(|error| format!("Connection URL is invalid: {error}"))?;
    // Rule 6: a profile has no way to hold "not said", so `prefer`, the default,
    // reads as that beside a service and the service's own mode would replace it.
    if service.is_some()
        && sslmode == tls::SslMode::Prefer
        && url_parts.query_pairs().any(|(key, _)| key == "sslmode")
    {
        return Err(
            "sslmode=prefer cannot be stated beside a service: leave it out, or name another mode."
                .into(),
        );
    }
    let host = match parsed.get_hosts() {
        [Host::Tcp(host)] => host.clone(),
        [] if service.is_some() => String::new(),
        [] => return Err("Connection URL does not contain a host.".into()),
        #[cfg(unix)]
        [Host::Unix(_)] => return Err("Connection URL contains a Unix socket host.".into()),
        _ => return Err("Connection URL contains more than one host.".into()),
    };
    let database = parsed.get_dbname().unwrap_or_default().to_string();
    let user = parsed.get_user().unwrap_or_default().to_string();
    let password = parsed
        .get_password()
        .map(|password| {
            std::str::from_utf8(password)
                .map(str::to_string)
                .map_err(|_| "Connection URL password is not valid UTF-8.".to_string())
        })
        .transpose()?
        .unwrap_or_default();

    Ok(PostgresConfig {
        server: ServerConfig {
            host,
            // Last wins, as in libpq: the driver's URL parser takes a port
            // from the host section first -- 5432 when there is none -- and
            // then pushes any `?port=` value after it.
            port: has_explicit_port
                .then(|| parsed.get_ports().last().copied())
                .flatten(),
            database,
            user,
            password,
            password_command: None,
            sslmode,
            root_certificate,
            client_certificate,
            client_key,
            // A URL has nowhere to say it; the form is where it is set.
            statement_timeout: 0,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            ssh: None,
            schema: None,
            time_zone: None,
            properties: Properties::default(),
            read_only: false,
        },
        service,
    })
}

/// libpq key/value connection string.
///
/// Values are single-quoted and escaped rather than interpolated bare, so
/// that a username containing `@` or a password containing a space is
/// passed through intact instead of truncating the string.
fn connection_string(server: &ServerConfig) -> String {
    let mut parts = vec![
        format!("host={}", quote(&server.host)),
        format!("dbname={}", quote(dbname(server))),
        format!("user={}", quote(&server.user)),
    ];
    if let Some(port) = server.port {
        parts.push(format!("port={port}"));
    }
    if !server.password.is_empty() {
        parts.push(format!("password={}", quote(&server.password)));
    }
    // The driver's three rungs, not dbdelve's five. Verification above
    // `require` belongs to the connector `tls::connector` builds, and
    // handing the driver a word it does not know fails the whole parse.
    parts.push(format!("sslmode={}", server.sslmode.driver_mode()));
    // Without this the driver waits out the OS SYN retry budget, so a host
    // that resolves but drops packets pins the UI in "Connecting…" for
    // minutes with no cancel.
    // The profile's own number replaces it, never adds a second key.
    parts.push(format!(
        "connect_timeout={}",
        server
            .properties
            .connect_timeout
            .map_or(CONNECT_TIMEOUT_SECONDS, u64::from)
    ));
    // Shown in `pg_stat_activity` for the session. Never in `options`, which
    // carries the statement timeout.
    if let Some(name) = &server.properties.application_name {
        parts.push(format!("application_name={}", quote(name)));
    }
    // A session default set once, here, rather than a `SET` prepended to the
    // user's submission -- see `ServerConfig::statement_timeout`. It rides in
    // as a startup option because `options` is the only channel libpq has for
    // one, and nothing collides with it: dbdelve's URL parser has no `options`
    // field, so a user-supplied one never reaches here. `statement_timeout`
    // counts milliseconds when given a bare number. The read-only hold shares
    // the one `options` parameter, so an agent's sessions add no startup
    // parameter beyond what the timeout already sends a pooler.
    let mut options = Vec::new();
    if server.statement_timeout > 0 {
        options.push(format!(
            "-c statement_timeout={}",
            u64::from(server.statement_timeout) * 1_000
        ));
    }
    if server.read_only {
        options.push("-c default_transaction_read_only=on".to_string());
    }
    if !options.is_empty() {
        parts.push(format!("options={}", quote(&options.join(" "))));
    }
    parts.join(" ")
}

/// What the session reports for the two settings [`connection_string`] sends
/// as startup options, the timeout in milliseconds.
const STARTUP_SETTINGS: &str = "SELECT pg_catalog.current_setting('default_transaction_read_only'), \
     (SELECT setting FROM pg_catalog.pg_settings WHERE name = 'statement_timeout')";

/// Said when a session does not carry the read-only hold or the statement
/// timeout it was opened with. Something between DBDelve and the server, such
/// as a connection pooler, can drop the startup options without an error.
const STARTUP_OPTIONS_DROPPED: &str = "The server did not apply the read-only setting or the \
     statement timeout this connection asked for, so it was not used. A connection pooler \
     between DBDelve and the server may be dropping startup options.";

/// Whether a session reporting `read_only` and `timeout_ms` for
/// [`STARTUP_SETTINGS`] carries what `server` asked for. Only what was asked is
/// compared: a profile with no timeout sends none, and the server's own stands.
fn startup_options_held(
    server: &ServerConfig,
    read_only: Option<&str>,
    timeout_ms: Option<&str>,
) -> bool {
    let held = !server.read_only || read_only == Some("on");
    let timed = server.statement_timeout == 0
        || timeout_ms.and_then(|ms| ms.trim().parse::<u64>().ok())
            == Some(u64::from(server.statement_timeout) * 1_000);
    held && timed
}

/// Read back the startup options a session was opened with and refuse the
/// session when they did not take, so neither the hold nor the timeout is
/// assumed. Every session of a connection, the side one included, is opened
/// through here.
fn verify_startup_options(client: &mut Client, server: &ServerConfig) -> Result<(), DbError> {
    if !server.read_only && server.statement_timeout == 0 {
        return Ok(());
    }
    let Client { client, driver, .. } = client;
    let messages = driver
        .block_on(client.simple_query(STARTUP_SETTINGS))
        .and_then(|done| done)
        .map_err(|error| query_error(&error, STARTUP_SETTINGS))?;
    let row = messages.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => Some(row),
        _ => None,
    });
    let cell = |at: usize| row.and_then(|row| row.get(at));
    match startup_options_held(server, cell(0), cell(1)) {
        true => Ok(()),
        false => Err(plain_error(STARTUP_OPTIONS_DROPPED.into())),
    }
}

/// `schema` ahead of the session's default `search_path`, as the role,
/// database or server set it, so `"$user"` and extension schemas stay on it;
/// that default alone where there is no `schema`, as `RESET` would put back.
/// `reset_val` is that default however many switches came before. Sets nothing
/// inside a transaction block, where the block's first statement has already
/// moved `statement_timestamp` past its start: a ROLLBACK would undo the set.
/// There it answers only when the path is already the one it would set, so a
/// bound tab goes on inside the transaction its own statement opened, and a
/// tab bound to another schema is still refused.
fn set_search_path_sql(schema: Option<&str>) -> String {
    // An `E''` literal reads the same whatever `standard_conforming_strings` is.
    // `concat_ws` skips the NULL that stands for no schema.
    let first = schema.map_or_else(
        || "NULL".to_string(),
        |schema| {
            let quoted = Engine::Postgres
                .quote_identifier(schema)
                .replace('\\', r"\\")
                .replace('\'', "''");
            format!("E'{quoted}'")
        },
    );
    format!(
        "SELECT CASE WHEN outside THEN pg_catalog.set_config('search_path', path, false) END \
         FROM (SELECT pg_catalog.concat_ws(', ', {first}, NULLIF(reset_val, '')) AS path, \
         pg_catalog.transaction_timestamp() = pg_catalog.statement_timestamp() AS outside \
         FROM pg_catalog.pg_settings WHERE name = 'search_path') AS wanted \
         WHERE outside OR pg_catalog.current_setting('search_path') = path"
    )
}

/// The profile's startup statements on `client`, in the order written, rows
/// discarded. The first error stops the rest.
fn replay(client: &mut Client, startup: &[String]) -> Result<(), DbError> {
    let Client { client, driver, .. } = client;
    startup.iter().try_for_each(|statement| {
        driver
            .block_on(client.simple_query(statement))
            .and_then(|done| done)
            .map(|_| ())
            .map_err(|error| query_error(&error, statement))
    })
}

/// A `SET` after connecting rather than a startup option: PgBouncer and other
/// poolers refuse a connection that sends `options` at all.
fn set_search_path(client: &mut Client, schema: Option<&str>) -> Result<(), DbError> {
    apply_search_path(client, &set_search_path_sql(schema))
}

/// Sends `set`, a guarded `set_config` of the `search_path`, and refuses when
/// the guard answered no row: a transaction is open and the path is another.
fn apply_search_path(client: &mut Client, set: &str) -> Result<(), DbError> {
    let Client { client, driver, .. } = client;
    let messages = driver
        .block_on(client.simple_query(set))
        .and_then(|done| done)
        .map_err(|error| query_error(&error, set))?;
    match messages
        .iter()
        .any(|message| matches!(message, SimpleQueryMessage::Row(_)))
    {
        true => Ok(()),
        false => Err(plain_error(
            "A transaction is open on this connection, so the schema was not switched.".into(),
        )),
    }
}

/// What puts a session back on the `search_path` a bound run with no schema
/// expects: the one it held once its startup script ran. The captured text is
/// the server's own stored value, which it already accepted, so it is set back
/// verbatim. Guarded as [`set_search_path_sql`] is: inside a transaction block
/// it sets nothing and answers only when the path is already the one it would
/// set.
fn put_back_search_path_sql(path: &str) -> String {
    let path = path.replace('\\', r"\\").replace('\'', "''");
    format!(
        "SELECT CASE WHEN outside THEN pg_catalog.set_config('search_path', path, false) END \
         FROM (SELECT E'{path}' AS path, \
         pg_catalog.transaction_timestamp() = pg_catalog.statement_timestamp() AS outside) \
         AS wanted WHERE outside OR pg_catalog.current_setting('search_path') = path"
    )
}

/// The session back on the `search_path` a bound run with no schema expects:
/// the one it held after its startup script ran, or its own default where it
/// ran none.
fn put_back_search_path(client: &mut Client, after_startup: Option<&str>) -> Result<(), DbError> {
    match after_startup {
        None => set_search_path(client, None),
        Some(path) => apply_search_path(client, &put_back_search_path_sql(path)),
    }
}

/// The `search_path` `client` holds now, for putting a session back on what a
/// startup script left. A failed read fails the open like the script's own
/// error: a connect never promises a `search_path` it cannot put back.
fn read_search_path(client: &mut Client) -> Result<Option<String>, DbError> {
    let read = "SELECT pg_catalog.current_setting('search_path')";
    let Client { client, driver, .. } = client;
    let messages = driver
        .block_on(client.simple_query(read))
        .and_then(|done| done)
        .map_err(|error| query_error(&error, read))?;
    Ok(messages.into_iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
        _ => None,
    }))
}
/// The server's own name, which TLS verifies, dialled at the tunnel's address
/// through `hostaddr`, which the certificate check never sees.
/// An empty `dbname` would have the server pick the user's name, often a
/// database that does not exist; `postgres` is what createdb connects to.
fn dbname(server: &ServerConfig) -> &str {
    if server.database.is_empty() {
        "postgres"
    } else {
        &server.database
    }
}

/// The profile's own host and port, not the tunnel's local end: those are
/// what a `.pgpass` line written for the server names. Never consulted for a
/// password command, whose output is the password even when it is stale.
fn password_file(server: &ServerConfig) -> Option<pgpass::Lookup> {
    (server.password.is_empty() && server.password_command.is_none()).then(|| {
        pgpass::lookup(
            &server.host,
            server.port.unwrap_or(DEFAULT_PORT),
            dbname(server),
            &server.user,
        )
    })
}

fn tunnelled_string(server: &ServerConfig, dial: SocketAddr) -> String {
    let dialled = ServerConfig {
        port: Some(dial.port()),
        ..server.clone()
    };
    format!("{} hostaddr={}", connection_string(&dialled), dial.ip())
}

/// Where a Host naming a directory finds the server's socket, as libpq looks
/// for it.
fn socket_path(server: &ServerConfig) -> String {
    format!(
        "{}/.s.PGSQL.{}",
        server.host.trim_end_matches('/'),
        server.port.unwrap_or(DEFAULT_PORT)
    )
}

/// Why `server` cannot be reached over SSH as it says, if it cannot, or a
/// socket through a proxy, which only SSH can bridge. Asked as a connection
/// opens, so a profile edited by hand meets it too.
///
/// A Host starting with `/` is the socket directory on the SSH host, libpq's
/// convention. Postgres offers TLS only over TCP, so a socket cannot honour a
/// mode that insists on it (AGENTS.md, hard rule 6); SSH is what encrypts
/// the way there.
pub fn ssh_socket_error(server: &ServerConfig) -> Option<String> {
    if server.proxy.is_some() && server.host.starts_with('/') {
        return Some(
            "A Unix socket (a Host starting with /) is reached over SSH only, never through a \
             proxy."
                .into(),
        );
    }
    if server.cloud_sql.is_some() && server.host.starts_with('/') {
        return Some(
            "A Unix socket (a Host starting with /) is reached over SSH only, never through the \
             Cloud SQL proxy."
                .into(),
        );
    }
    if server.kubernetes.is_some() && server.host.starts_with('/') {
        return Some(
            "A Unix socket (a Host starting with /) is reached over SSH only, never through a \
             Kubernetes port forward."
                .into(),
        );
    }
    let ssh_tunnel = server.ssh.as_ref()?;
    if !server.host.starts_with('/') {
        return ssh::run_as_needs_a_socket(ssh_tunnel);
    }
    if matches!(
        server.sslmode,
        tls::SslMode::Require | tls::SslMode::VerifyCa | tls::SslMode::VerifyFull
    ) {
        return Some(format!(
            "sslmode={} cannot be honoured through a Unix socket: Postgres offers TLS only \
             over TCP. SSH encrypts the connection to the SSH host; choose disable or prefer.",
            server.sslmode.as_str()
        ));
    }
    ssh::socket_bridge_error(ssh_tunnel, &socket_path(server))
}

fn quote(value: &str) -> String {
    let escaped = value.replace('\\', r"\\").replace('\'', r"\'");
    format!("'{escaped}'")
}

type Error = tokio_postgres::Error;

/// Two branches rather than a boxed connector: `Client::connect` is generic
/// over it, and `NoTls` is a distinct type whose entire purpose is to refuse.
/// Building one at all is what `disable` means.
fn over_tcp(
    runtime: &Runtime,
    string: &str,
    connector: Option<&tls::MakeRustlsConnect>,
) -> Result<(tokio_postgres::Client, Socket), Error> {
    match connector {
        None => runtime
            .block_on(tokio_postgres::connect(string, NoTls))
            .map(|(client, mut connection)| {
                let socket = stream::poll_fn(move |cx| connection.poll_message(cx));
                (client, Box::pin(socket) as Socket)
            }),
        Some(connector) => runtime
            .block_on(tokio_postgres::connect(string, connector.clone()))
            .map(|(client, mut connection)| {
                let socket = stream::poll_fn(move |cx| connection.poll_message(cx));
                (client, Box::pin(socket) as Socket)
            }),
    }
}

/// The driver over a bridge's stream, with `NoTls`: `ssh_socket_error` has
/// refused every mode that needs TLS, and `prefer` with a connector that
/// cannot do it sends no SSLRequest at all, as libpq does on a socket.
/// `connect_raw` applies no `connect_timeout`, so the handshake is bounded
/// here; ssh has already logged in by now.
fn through_bridge(
    runtime: &Runtime,
    string: &str,
    stream: std::net::TcpStream,
    failed: impl Fn(Error) -> DbError,
) -> Result<(tokio_postgres::Client, Socket), DbError> {
    let config: tokio_postgres::Config = string.parse().map_err(&failed)?;
    let stream = {
        let _entered = runtime.enter();
        tokio_stream(stream)
            .map_err(|error| plain_error(format!("Could not start the connection: {error}")))?
    };
    // Built inside the runtime: a timer outside one has no clock to read.
    let handshake = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(CONNECT_TIMEOUT_SECONDS),
            config.connect_raw(stream, NoTls),
        )
        .await
    });
    match handshake {
        Ok(Ok((client, mut connection))) => {
            let socket = stream::poll_fn(move |cx| connection.poll_message(cx));
            Ok((client, Box::pin(socket) as Socket))
        }
        Ok(Err(error)) => Err(failed(error)),
        Err(_) => Err(plain_error(format!(
            "The server did not answer through the SSH bridge within \
             {CONNECT_TIMEOUT_SECONDS} seconds."
        ))),
    }
}

/// Called inside the runtime that will drive it: that is where it registers.
fn tokio_stream(stream: std::net::TcpStream) -> std::io::Result<tokio::net::TcpStream> {
    stream.set_nonblocking(true)?;
    tokio::net::TcpStream::from_std(stream)
}
/// The driver's half of a connection, whose type differs with the TLS stream.
/// Read as a stream of its messages rather than awaited as a future: awaiting
/// it logs each notice and drops it.
type Socket = Pin<Box<dyn Stream<Item = Result<AsyncMessage, Error>> + Send>>;

/// tokio-postgres on a current-thread runtime of its own, driven only while a
/// call blocks on it: what the `postgres` crate does, which offers no way to
/// read a simple query's rows as they arrive rather than all at once.
struct Client {
    // Declared before `driver` so it drops first. A dropped client is what
    // tells the connection to send `Terminate`, and `Driver::drop` is what
    // polls it long enough to.
    client: tokio_postgres::Client,
    driver: Driver,
    /// After `driver`, so ssh outlives the stream it carries.
    _bridged: Option<Bridged>,
}

struct Driver {
    runtime: Runtime,
    /// `None` once the connection has ended, cleanly or with an error.
    connection: Option<Socket>,
    /// The server's notices, as psql prints them, in the order they came.
    notices: Vec<String>,
    /// Each notice's SQLSTATE, beside `notices`: what the apply reads to
    /// learn its `BEGIN` was inside a transaction already open.
    codes: Vec<String>,
}

impl Driver {
    /// `future`, with the connection polled beside it so the socket is read
    /// while the request waits. A connection that fails ends the call with its
    /// own error. For a backend killed mid-statement that is "connection
    /// closed", not the server's FATAL, as it was under the `postgres` crate.
    fn block_on<T>(&mut self, future: impl Future<Output = T>) -> Result<T, Error> {
        let mut future = pin!(future);
        let Self {
            runtime,
            connection,
            notices,
            codes,
        } = self;
        runtime.block_on(poll_fn(|cx| {
            while let Some(socket) = connection {
                match socket.poll_next_unpin(cx) {
                    Poll::Pending => break,
                    Poll::Ready(Some(Ok(AsyncMessage::Notice(notice)))) => {
                        notices.push(notice_text(&notice));
                        codes.push(notice.code().code().to_string());
                    }
                    Poll::Ready(Some(Ok(_))) => {}
                    Poll::Ready(Some(Err(error))) => {
                        *connection = None;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Ready(None) => *connection = None,
                }
            }
            future.as_mut().poll(cx).map(Ok)
        }))
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // An ended connection is pending forever, so waiting on one would sit
        // out the whole grace period.
        let Some(connection) = &mut self.connection else {
            return;
        };
        let ended = async { while let Some(Ok(_)) = connection.next().await {} };
        // Built inside the runtime: a timer outside one has no clock to read.
        let _ = self
            .runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(1), ended).await });
    }
}

/// psql's layout: the severity, then any `DETAIL` and `HINT` on lines of their
/// own.
fn notice_text(notice: &tokio_postgres::error::DbError) -> String {
    let mut text = format!("{}:  {}", notice.severity(), notice.message());
    if let Some(detail) = notice.detail() {
        text.push_str(&format!("\nDETAIL:  {detail}"));
    }
    if let Some(hint) = notice.hint() {
        text.push_str(&format!("\nHINT:  {hint}"));
    }
    text
}

/// A live connection. Cloneable so a background task can take one without
/// borrowing the view.
///
/// ponytail: one mutex per connection, so queries on a profile serialise. A
/// profile runs one query at a time by design; revisit only if concurrent
/// statements per connection become a feature.
#[derive(Clone)]
pub struct Connection {
    client: Arc<Mutex<Client>>,
    /// Taken in `open`, off the client, before it goes behind the mutex -- see
    /// [`super::Connection::cancel`]. It is plain data (address, backend PID,
    /// secret key), so it holds no connection open and needs no password: the
    /// cancel opens its own throwaway socket.
    cancel: CancelToken,
    /// The same connector the client was built with, because cancelling opens a
    /// second socket to the same server and an `sslmode` is never quietly
    /// weakened for it either (AGENTS.md, hard rule 6).
    connector: Option<tls::MakeRustlsConnect>,
    /// The server process behind the client, for asking after the statement
    /// it is running from another connection. `None` if it would not say.
    pid: Option<i32>,
    /// The schema the server's own `search_path` put the session in, read
    /// before a picked one is set. None if it would not say, or names none.
    current_schema: Option<String>,
    /// The server's `server_version_num`, read when the session opened. None
    /// if it would not say.
    server_version: Option<u32>,
    /// The database this session is on, which a service may have named where
    /// the profile left it blank. A session stays on the one it opened.
    current_database: String,
    /// A second session to the same server, for what has to be asked while
    /// this one is busy with a statement's rows: its column types, and
    /// whether it can be stopped at the row limit. Opened the first time it
    /// is needed and kept, so a run does not pay for a connect. Never in a
    /// transaction of the user's, which is what makes it safe to describe on.
    side: Arc<Mutex<Option<Connection>>>,
    /// How every session and cancel of this profile reaches the server.
    route: Route,
    /// What [`Self::sizes`] opens its own connection with. Kept for the reason
    /// MySQL keeps its copy: the password is already held by the live client,
    /// and nothing above `src/db/` may learn which engines want a second one
    /// (AGENTS.md, hard rule 4). Shared between clones, so a schema set on one
    /// reaches the sessions any of them opens later.
    server: Arc<Mutex<ServerConfig>>,
    /// A Cancel for this session's schema graph read ([`Self::schema_graph`]).
    graph: GraphCancel,
    /// The statements the profile's gated startup script came to, replayed in
    /// [`Self::connect`] on every session opened for the user. Empty until
    /// [`Self::with_startup`] sets it.
    startup: Arc<[String]>,
    /// The `search_path` this session held once its startup script ran on it.
    /// A bound run that picks no schema puts the session back on it. `None`
    /// where no script ran, and `RESET` does the job there.
    after_startup_search_path: Option<String>,
    /// Whether the profile holds this connection to reads
    /// ([`super::Connection::set_read_only`]): every session opened for it
    /// from here on takes the hold before the startup script replays, so the
    /// script never runs unheld. Shared with the sessions opened beside it.
    held: Arc<AtomicBool>,
    /// Whether the server keeps an inherit option per membership (Postgres 16
    /// on). Fixed for the server's life, so the role reads probe it once; the
    /// password probe is not kept, as `SET ROLE` changes what the session may read.
    per_membership: Arc<OnceLock<bool>>,
    /// Cancel token of a side session currently running [`Self::sizes`], so
    /// [`Self::cancel`] stops it too when an agent call's deadline passes.
    sizes_cancel: Arc<Mutex<Option<CancelToken>>>,
    /// Whether the session's role was found to have superuser privileges.
    elevated: Arc<AtomicBool>,
}

/// What `cell` holds, or what `probe` learns and `cell` then keeps. A failed
/// probe keeps nothing, so the next read asks again.
fn cached_once(
    cell: &OnceLock<bool>,
    probe: impl FnOnce() -> Result<bool, DbError>,
) -> Result<bool, DbError> {
    if let Some(known) = cell.get() {
        return Ok(*known);
    }
    let learned = probe()?;
    Ok(*cell.get_or_init(|| learned))
}

#[derive(Clone)]
enum Route {
    Direct,
    /// Held so ssh runs as long as any clone does. The cancel token dials the
    /// address the client connected to, so a cancel goes through it too.
    Tunnel(Arc<Tunnel>),
    /// A new ssh for every session and every cancel, each to the socket.
    Socket(Arc<SocketBridge>),
}

impl Connection {
    pub fn open(server: &ServerConfig) -> Result<Self, DbError> {
        if let Some(error) = ssh_socket_error(server) {
            return Err(plain_error(error));
        }
        match &server.ssh {
            Some(ssh) if server.host.starts_with('/') => {
                let bridge = SocketBridge::new(ssh, &socket_path(server))?;
                Self::connect(server, Route::Socket(Arc::new(bridge)), &[], false)
            }
            _ => tunnelled(server, DEFAULT_PORT, |tunnel| {
                Self::connect(
                    server,
                    tunnel.map_or(Route::Direct, Route::Tunnel),
                    &[],
                    false,
                )
            }),
        }
    }

    pub fn current_database(&self) -> &str {
        &self.current_database
    }

    /// Open the side session now, so the first run's types and stop do not
    /// wait out its connect.
    pub fn warm(&self) {
        let this = self.clone();
        std::thread::spawn(move || this.aside(Duration::ZERO, |_| Some(())));
    }

    /// A session at `server`, `held` to reads before `startup` replays.
    fn connect(
        server: &ServerConfig,
        route: Route,
        startup: &[String],
        held: bool,
    ) -> Result<Self, DbError> {
        server.forgetting_on_failure(
            Engine::Postgres,
            Self::sign_in(server, route, startup, held),
        )
    }

    /// What [`super::Connection::set_read_only`] just set on this session,
    /// for the sessions opened from here on to take too.
    pub(super) fn remember_hold(&self, read_only: bool) {
        self.held.store(read_only, Ordering::SeqCst);
    }

    fn held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    fn sign_in(
        server: &ServerConfig,
        route: Route,
        startup: &[String],
        held: bool,
    ) -> Result<Self, DbError> {
        let connector = tls::connector(
            server.sslmode,
            server.root_certificate.as_deref(),
            server.client_certificate.as_deref(),
            server.client_key.as_deref(),
        )
        .map_err(|message| DbError {
            message,
            position: None,
        })?;
        let password_file = password_file(server);
        // Only for this connect: the profile keeps its blank password, so the
        // file is read again by the next one and never reaches the Keychain.
        let signing_in = match &password_file {
            Some(pgpass::Lookup::Found { password, .. }) => &ServerConfig {
                password: password.clone(),
                ..server.clone()
            },
            _ if server.password_command.is_some() => &ServerConfig {
                password: server.login_password(Engine::Postgres)?.into_owned(),
                ..server.clone()
            },
            _ => server,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| plain_error(format!("Could not start the connection: {error}")))?;
        let failed = |error: Error| {
            let mut failure = connect_error(&error, server);
            if let Some(note) = password_file
                .as_ref()
                .and_then(|lookup| lookup.note(&error))
            {
                failure.message.push('\n');
                failure.message.push_str(&note);
            }
            failure
        };
        let (client, connection, bridged) = match &route {
            Route::Socket(bridge) => {
                let (stream, bridged) = bridge.connect()?;
                match through_bridge(&runtime, &connection_string(signing_in), stream, failed) {
                    Ok((client, connection)) => (client, connection, Some(bridged)),
                    Err(error) => return Err(bridged.explain(error)),
                }
            }
            Route::Tunnel(tunnel) => {
                let string = tunnelled_string(signing_in, tunnel.dial()?);
                let (client, connection) =
                    over_tcp(&runtime, &string, connector.as_ref()).map_err(failed)?;
                (client, connection, None)
            }
            Route::Direct => {
                let string = connection_string(signing_in);
                let (client, connection) =
                    over_tcp(&runtime, &string, connector.as_ref()).map_err(failed)?;
                (client, connection, None)
            }
        };
        let mut client = Client {
            client,
            driver: Driver {
                runtime,
                connection: Some(connection),
                notices: Vec::new(),
                codes: Vec::new(),
            },
            _bridged: bridged,
        };
        let row = client
            .driver
            .block_on(client.client.simple_query(
                "SELECT pg_catalog.pg_backend_pid(), pg_catalog.current_schema(), \
                     pg_catalog.current_setting('server_version_num')",
            ))
            .ok()
            .and_then(Result::ok)
            .and_then(|messages| {
                messages.into_iter().find_map(|message| match message {
                    SimpleQueryMessage::Row(row) => Some(row),
                    _ => None,
                })
            });
        let pid = row.as_ref().and_then(|row| row.get(0)?.parse().ok());
        let current_schema = row.as_ref().and_then(|row| row.get(1).map(str::to_string));
        let server_version = row.and_then(|row| row.get(2)?.parse().ok());
        verify_startup_options(&mut client, server)?;
        // Before the pick and the script, so a zone the script sets wins. A
        // `SET` after connecting, not a startup option, as the pick is.
        if let Some(statement) = server
            .time_zone
            .as_deref()
            .and_then(|zone| time_zone_statement(Engine::Postgres, zone))
        {
            replay(&mut client, &[statement])?;
        }
        if let Some(schema) = &server.schema {
            set_search_path(&mut client, Some(schema))?;
        }
        // Before the script: a function call the gate reads as a read is one
        // only because the hold stops its writes.
        if held && let Some(hold) = super::read_only_statement(Engine::Postgres, true) {
            replay(&mut client, &[hold.to_string()])?;
        }
        // After the schema pick, so a `search_path` the script sets wins.
        replay(&mut client, startup)?;
        let after_startup_search_path = match startup.is_empty() {
            true => None,
            false => read_search_path(&mut client)?,
        };

        Ok(Self {
            cancel: client.client.cancel_token(),
            pid,
            current_schema,
            server_version,
            current_database: dbname(server).to_string(),
            side: Arc::default(),
            connector,
            client: Arc::new(Mutex::new(client)),
            route,
            server: Arc::new(Mutex::new(server.clone())),
            graph: GraphCancel::default(),
            startup: startup.into(),
            after_startup_search_path,
            held: Arc::new(AtomicBool::new(held)),
            per_membership: Arc::default(),
            sizes_cancel: Arc::default(),
            elevated: Arc::default(),
        })
    }

    /// Runs `statements` now on this session and keeps them for every session
    /// this connection opens from here on. The first error stops the rest.
    pub fn with_startup(mut self, statements: Vec<String>) -> Result<Self, DbError> {
        let mut client = self.client.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        replay(&mut client, &statements)?;
        let after_startup = match statements.is_empty() {
            true => None,
            false => read_search_path(&mut client)?,
        };
        drop(client);
        self.after_startup_search_path = after_startup;
        self.startup = statements.into();
        // One opened before the script was known has not run it.
        if let Ok(mut side) = self.side.lock() {
            *side = None;
        }
        Ok(self)
    }

    fn server(&self) -> ServerConfig {
        self.server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// For every session opened from here on; [`Self::apply_schema`] moves
    /// the two already open.
    pub fn set_schema(&self, schema: Option<&str>) {
        self.server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .schema = schema.map(str::to_string);
    }

    pub fn current_schema(&self) -> Option<&str> {
        self.current_schema.as_deref()
    }

    /// The server's `server_version_num`, as it said when the session opened.
    pub fn server_version(&self) -> Option<u32> {
        self.server_version
    }

    /// `SET` on this session, then on the side session, which is never in a
    /// transaction of the user's. This one waits for a statement running on
    /// it to finish, and a `SET` inside a transaction the user then rolls back
    /// is undone with it, as one they typed would be.
    pub fn apply_schema(&self) -> Result<(), DbError> {
        let mut client = self.client.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        // Read only once the session is held: two switches whose threads take
        // it out of order both apply the later one, not each their own.
        let Some(schema) = self.server().schema else {
            return Ok(());
        };
        set_search_path(&mut client, Some(&schema))?;
        if let Ok(mut side) = self.side.lock()
            && side.as_ref().is_some_and(|side| {
                side.client.lock().map_or(true, |mut side| {
                    set_search_path(&mut side, Some(&schema)).is_err()
                })
            })
        {
            // Reopened from the recorded schema the next time it is needed.
            *side = None;
        }
        Ok(())
    }

    /// A second session, for a statement to run on beside this one's; see
    /// [`super::Connection::query_alongside`]. It shares the side session, so
    /// a run of several costs one connection per statement and not two.
    pub fn alongside(&self) -> Result<Self, DbError> {
        Ok(Self {
            side: self.side.clone(),
            server: self.server.clone(),
            held: self.held.clone(),
            ..Self::connect(
                &self.server(),
                self.route.clone(),
                &self.startup,
                self.held(),
            )?
        })
    }

    /// [`Self::alongside`] with an empty `search_path`, for reading text meant
    /// to run on another session. The catalog's functions (`format_type`,
    /// `pg_get_expr`, `pg_get_constraintdef`, `pg_get_indexdef`) name a schema
    /// only where the path does not reach it, and the path here would start
    /// with the profile's schema; empty, every name they write is qualified,
    /// as pg_dump reads them.
    pub fn alongside_unpathed(&self) -> Result<Self, DbError> {
        let own = self.alongside()?;
        own.internal_query("SELECT pg_catalog.set_config('search_path', '', false)")?;
        Ok(own)
    }

    /// A session on `database`, for the (connection, database) pair: a new
    /// connection from this one's live server config -- its resolved password
    /// and its route -- with the database replaced and no schema picked, which
    /// that database may not have. It is not [`Self::alongside`], which shares
    /// `server` and `side`: a schema picked here would move the first's, and
    /// a size read would run on the first's side session. It is not warmed, so
    /// the side session opens only when a sizes read asks for it. It carries
    /// no read-only hold of its own; the caller applies it.
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        Self::connect(
            &ServerConfig {
                database: database.to_string(),
                schema: None,
                ..self.server()
            },
            self.route.clone(),
            &self.startup,
            self.held(),
        )
    }

    /// This side session with its bound back after the startup script ran on
    /// it: the script is the user's text and may `SET statement_timeout` away
    /// the 2 seconds the connection string gave it, which bounds every
    /// describe and size read on it. In the same milliseconds the startup
    /// option sends.
    fn with_side_bound(self) -> Result<Self, DbError> {
        if !self.startup.is_empty() {
            let bound = format!(
                "SET statement_timeout = {}",
                u64::from(SIDE_TIMEOUT_SECONDS) * 1_000
            );
            let mut client = self.client.lock().map_err(|_| DbError {
                message: "The connection is unavailable after an earlier internal failure.".into(),
                position: None,
            })?;
            replay(&mut client, &[bound])?;
        }
        Ok(self)
    }

    /// A poisoned mutex counts: every later statement would fail on it too.
    pub fn is_lost(&self) -> bool {
        self.client
            .lock()
            .map_or(true, |client| client.client.is_closed())
    }

    pub fn probe_elevated_privileges(&self) {
        let is_super = self
            .internal_query("SELECT rolsuper FROM pg_roles WHERE rolname = current_user")
            .ok()
            .and_then(|result| {
                result
                    .rows
                    .first()
                    .and_then(|row| row.get(0))
                    .map(str::to_string)
            })
            .is_some_and(|value| value == "t" || value.eq_ignore_ascii_case("true"));
        self.elevated.store(is_super, Ordering::SeqCst);
    }

    pub fn elevated_privileges(&self) -> bool {
        self.elevated.load(Ordering::SeqCst)
    }

    /// One `SELECT 1` on the session. A statement holding the client is the
    /// session in use, so the ping is skipped, never queued behind it; a
    /// poisoned lock is a session every later statement would fail on, as
    /// [`Connection::is_lost`] counts it. `idle` is asked once the session is
    /// held, and a `false` skips it too: a `BEGIN` that landed since the
    /// round was set has a transaction open, whose snapshot a ping would take.
    /// One with no answer within [`super::PING_WITHIN`] closes the
    /// connection before letting go of it, so the next statement finds it
    /// lost rather than waiting behind the ping on a socket gone quiet.
    pub fn ping(&self, idle: &dyn Fn() -> bool) -> Result<(), DbError> {
        let mut client = match self.client.try_lock() {
            Ok(client) => client,
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Poisoned(_)) => {
                return Err(plain_error("The connection is closed.".into()));
            }
        };
        if !idle() {
            return Ok(());
        }
        let ping = "SELECT 1";
        let Client { client, driver, .. } = &mut *client;
        // The timer is made inside the runtime, which has the clock it reads.
        let answered = driver.block_on(async {
            tokio::time::timeout(super::PING_WITHIN, client.simple_query(ping)).await
        });
        match answered {
            Ok(Ok(done)) => done.map(|_| ()).map_err(|error| query_error(&error, ping)),
            Ok(Err(_)) => {
                // Dropping the connection closes the client with it.
                driver.connection = None;
                Err(plain_error(format!(
                    "The server did not answer a keep-alive within {} seconds, so the \
                     connection was closed.",
                    super::PING_WITHIN.as_secs()
                )))
            }
            Err(error) => Err(query_error(&error, ping)),
        }
    }

    /// Cancellation is advisory and racy by the driver's own admission: the
    /// server reports nothing about whether the request landed, and it may
    /// arrive after the statement has already finished. So `Ok` here means the
    /// request was delivered, never that anything stopped -- what the query
    /// eventually returned is the only account dbdelve gives of that.
    pub fn cancel(&self) -> Result<(), DbError> {
        self.graph.ask();
        let side = self.sizes_cancel.lock().ok().and_then(|slot| slot.clone());
        let main = self.send_cancel(&self.cancel);
        if let Some(side) = side {
            let _ = self.send_cancel(&side);
        }
        main
    }

    fn send_cancel(&self, token: &CancelToken) -> Result<(), DbError> {
        if let Route::Tunnel(tunnel) = &self.route {
            tunnel.dial()?;
        }
        // Its own runtime: the connection's is blocked on the very statement
        // this is here to stop.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| plain_error(format!("Could not ask the server to cancel: {error}")))?;
        match (&self.route, &self.connector) {
            // Dropped once sent, which lets ssh deliver it before it exits.
            (Route::Socket(bridge), _) => {
                let (stream, _bridged) = bridge.connect()?;
                let stream = {
                    let _entered = runtime.enter();
                    tokio_stream(stream).map_err(|error| {
                        plain_error(format!("Could not ask the server to cancel: {error}"))
                    })?
                };
                runtime.block_on(token.cancel_query_raw(stream, NoTls))
            }
            (_, None) => runtime.block_on(token.cancel_query(NoTls)),
            (_, Some(connector)) => runtime.block_on(token.cancel_query(connector.clone())),
        }
        .map_err(|error| DbError {
            message: format!("Could not ask the server to cancel: {error}"),
            position: None,
        })
    }

    /// Run one statement verbatim, keeping at most `limit` rows of its result.
    ///
    /// The SQL is never rewritten — no limit injected, no reformatting. The
    /// server sends every row and the ones past the limit are read and
    /// dropped, so the statement runs to completion exactly as typed. Kept
    /// rows go to `feed` when there is one; see [`super::Connection::query`].
    pub fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.query_as(sql, fetch, None)
    }

    /// [`Self::query`] for a tab bound to this session's database: `schema`
    /// goes first on the `search_path`, or the session is put back on the one
    /// it held after its startup script ran (its own default where it ran
    /// none) where the tab binds none, before the statement and under the lock
    /// that runs it. A statement of another tab, or one of the user's own,
    /// may have moved it since, and two tabs bound to different schemas of one
    /// database share this session, so applying and running as two
    /// acquisitions would let one run in the other's schema.
    ///
    /// Inside a transaction block the `search_path` cannot be moved
    /// ([`set_search_path`]): a statement whose schema it is already on goes
    /// on, and any other is not sent.
    pub fn query_bound(
        &self,
        schema: Option<&str>,
        sql: &str,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.query_as(sql, fetch, Some(schema))
    }

    fn query_as(
        &self,
        sql: &str,
        fetch: Fetch,
        bound: Option<Option<&str>>,
    ) -> Result<QueryResult, DbError> {
        let result = self.run(sql, true, fetch, bound);
        if let Some(feed) = fetch.feed {
            feed.release();
        }
        result
    }

    /// dbdelve's own SQL. Its column types are never shown, so it does not pay
    /// for the extra round trip that learns them.
    fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        self.run(sql, false, Fetch::default(), None)
    }

    /// Sends `sql` on the session `client` holds and reads what comes back, with
    /// the number of commands the submission held. The lock-free core of
    /// [`Connection::run`], which is also what a verified apply sends every
    /// statement of its sequence through under the one lock it holds. It does
    /// no describe of its own: a refused `Parse` aborts an open transaction.
    ///
    /// `bound` is [`Connection::run`]'s, already applied by the caller: it only
    /// says whether streamed rows may be typed on the side session.
    fn ran(
        &self,
        client: &mut Client,
        sql: &str,
        typed: bool,
        fetch: Fetch,
        bound: Option<Option<&str>>,
    ) -> Result<(QueryResult, usize), DbError> {
        // Timed from here, not from the call: one client serialises a profile's
        // queries, and time spent waiting behind the catalog load is not time
        // the server spent on this statement.
        let started = Instant::now();
        let Client {
            client: inner,
            driver,
            ..
        } = client;
        let failed = |error: Error| query_error(&error, sql);
        driver.notices.clear();
        driver.codes.clear();
        let mut messages = Box::pin(
            driver
                .block_on(inner.simple_query_raw(sql))
                .map_err(failed)?
                .map_err(failed)?,
        );
        // Not for a run in a schema of a tab's: the side session lacks that
        // `search_path` and would type streamed rows from another table of
        // the same name. They are typed once the statement is done instead.
        if typed
            && !matches!(bound, Some(Some(_)))
            && let Some(feed) = fetch.feed
        {
            self.describe_aside(sql, feed);
        }
        let mut assembly = Assembly::new(sql, fetch, started);
        let stoppable = fetch.reads_only && fetch.limit.is_some();
        // Split at the first row past the limit, because whether to stop there
        // is asked on another connection, and that cannot be done from inside
        // this one's `block_on`.
        if driver
            .block_on(assembly.read(&mut messages, stoppable))
            .map_err(failed)??
        {
            assembly.stopping = self.stop_at_limit(sql);
            driver
                .block_on(assembly.read(&mut messages, false))
                .map_err(failed)??;
        }
        drop(messages);
        let notices = std::mem::take(&mut driver.notices);
        let (mut result, commands) = assembly.finish();
        if typed {
            result.messages = notices;
        }
        Ok((result, commands))
    }

    /// Applies `steps` as one verified sequence on this session, under one
    /// acquisition of its lock, so no other tab's statement runs between the
    /// re-reads and the writes: see [`super::run_verified`]. Every statement
    /// goes through [`Self::ran`] untyped, so no describe runs inside the
    /// transaction. A count is the command tag's, the
    /// rows the statement matched, so a write a `BEFORE` row trigger or a rule
    /// skipped counts none. `proceed` says no once a Cancel has come.
    pub fn apply_verified(
        &self,
        steps: &[VerifiedStep],
        proceed: &dyn Fn() -> bool,
    ) -> ApplyOutcome {
        let failed = |error| ApplyOutcome::Failed {
            stage: ApplyStage::Begin,
            error,
        };
        let mut client = match self.client.lock() {
            Ok(client) => client,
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
        // Read off the held client after each statement and handed to the
        // lost test, which cannot take the lock `send` holds: only an error at
        // `COMMIT` with the socket gone is an outcome nobody can know.
        let closed = std::cell::Cell::new(false);
        // The grid shows a spatial cell as the WKT it rendered after the
        // fetch, and an untyped read returns the server's EWKB, so each read
        // renders those columns, named by the cells as fetched, the same way:
        // a change confined to one is a change like any other.
        let spatial: HashSet<&str> = steps
            .iter()
            .flat_map(|step| &step.before)
            .filter(|cell| {
                cell.column_type
                    .as_deref()
                    .is_some_and(super::is_spatial_type)
            })
            .map(|cell| cell.column.as_str())
            .collect();
        let mut send = |sql: &str, sending: Sending| {
            if sending == Sending::Open {
                // A plain `BEGIN` first: inside the user's own transaction
                // Postgres runs it as nothing but a warning, 25001, where
                // `BEGIN ISOLATION LEVEL` would fail once that transaction had
                // read anything, and abort it with its pending work.
                let begun = self.ran(&mut client, "BEGIN", false, Fetch::default(), None);
                closed.set(client.client.is_closed());
                begun?;
                // Refused with nothing more sent: the `BEGIN` changed nothing,
                // and the transaction is the user's to end.
                if client.driver.codes.iter().any(|code| code == "25001") {
                    return Err(super::in_a_transaction());
                }
                // Under `REPEATABLE READ` every read of the apply sees the one
                // snapshot its first re-read took, and a write to a row
                // another transaction changed after it fails with 40001 rather
                // than overwriting that change. The transaction is the
                // apply's own now, so a failure here ends it.
                let set = "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ";
                return match self.ran(&mut client, set, false, Fetch::default(), None) {
                    Ok((result, _)) => Ok(result),
                    Err(error) => {
                        if !client.client.is_closed() {
                            let _ =
                                self.ran(&mut client, "ROLLBACK", false, Fetch::default(), None);
                        }
                        closed.set(client.client.is_closed());
                        Err(error)
                    }
                };
            }
            let sql = match sending {
                // A closed connection took its transaction with it.
                Sending::Abandon if client.client.is_closed() => return Ok(QueryResult::default()),
                _ => sql,
            };
            let result = self
                .ran(&mut client, sql, false, Fetch::default(), None)
                .map(|(mut result, _)| {
                    if sending == Sending::Read && !spatial.is_empty() {
                        let columns: Vec<bool> = result
                            .columns
                            .iter()
                            .map(|column| spatial.contains(column.name.as_str()))
                            .collect();
                        for row in &mut result.rows {
                            format_spatial_row(row, &columns);
                        }
                    }
                    result
                });
            closed.set(client.client.is_closed());
            result
        };
        super::run_verified(
            Engine::Postgres,
            steps,
            &mut send,
            proceed,
            &|_| false,
            &|_| closed.get(),
        )
    }

    /// `bound` is the schema to put the session back on first, itself `None`
    /// for its own default, when the run is a bound tab's.
    fn run(
        &self,
        sql: &str,
        typed: bool,
        fetch: Fetch,
        bound: Option<Option<&str>>,
    ) -> Result<QueryResult, DbError> {
        let mut client = self.client.lock().map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        let held = fetch.hold()?;
        match bound {
            Some(Some(schema)) => {
                set_search_path(&mut client, Some(schema)).map_err(super::unplaced)?
            }
            Some(None) => {
                put_back_search_path(&mut client, self.after_startup_search_path.as_deref())
                    .map_err(super::unplaced)?
            }
            None => {}
        }
        let (mut result, commands) = self.ran(&mut client, sql, typed, fetch, bound)?;

        // Types are learned after the statement ran, and only from a single
        // statement that returned columns. A refused `Parse` is an error
        // inside the session's open transaction and aborts it, so describing
        // first meant dbdelve's own probe ended the user's transaction and every
        // later failure reported "current transaction is aborted" instead of
        // its cause. Postgres refuses to prepare more than one statement at a
        // time, which is exactly the case that used to do the damage.
        //
        // A single statement `simple_query` accepts but `prepare` refuses --
        // some utility statements -- can still abort an open transaction. That
        // is the whole of the remaining hole, and the driver exposes no
        // transaction state to guard it with.
        // A statement stopped at the limit never completed, so it counts no
        // command; it is still the one statement that returned these columns.
        let single = commands == 1 || (commands == 0 && result.stopped.is_some());
        let mut probed = if typed && !result.columns.is_empty() && single {
            describe_columns(&mut client, sql)
        } else {
            Vec::new()
        };
        // Everything read from the description is positional, and it arrived on
        // its own round trip. If the two disagree on how many columns there
        // are, nothing it says can be trusted -- not a type, and not a column's
        // identity, which would point an edit at the wrong column.
        if probed.len() != result.columns.len() {
            probed.clear();
        }
        apply_types(&mut result.columns, &probed);
        format_spatial_cells(&mut result);

        // The client mutex is not reentrant and `edit_target` runs its catalog
        // query through it, so the lock has to go before the question is asked.
        drop(held);
        drop(client);
        if !fetch.skip_edit_target {
            (result.edit, result.read_only_reason) = self.edit_target(sql, &probed);
        }

        Ok(result)
    }

    /// Which table these columns can be written back to, if any.
    ///
    /// Every step is allowed to answer "no": an unprepared statement, a join, a
    /// computed column, a table without a primary key, a key the select omitted.
    /// A failure answers "no" too — this runs after the user's statement
    /// already succeeded, and a catalog query refused inside a transaction the
    /// user has aborted must not turn that success into an error.
    fn edit_target(
        &self,
        sql: &str,
        probed: &[ProbedColumn],
    ) -> (Option<EditTarget>, Option<String>) {
        let Some(table) = sole_table(probed) else {
            return (None, None);
        };
        let Ok(catalog) =
            self.internal_query(&EDIT_COLUMNS_SQL.replace("{oid}", &table.to_string()))
        else {
            return (None, None);
        };
        // ponytail: one catalog round trip per result set, no cache. A map from
        // oid to key held on the connection is the upgrade path if the trip
        // shows up in query timings.
        let Some(table) = keyed_table(&catalog) else {
            return (None, None);
        };
        // Provenance names a column's table, never which instance of it: the
        // two sides of a self-join each read `t`, and every-column matching
        // would then name a row that is neither. Only a plain read of one
        // table is edited by its values.
        if table.key.is_empty()
            && let Err(why) = crate::sql::table_read_or_why(Engine::Postgres, sql)
        {
            return (None, Some(why.reason().into()));
        }
        edit_outcome(probed, &table)
    }

    /// `ask` on the side session, opened if there is none or the last one
    /// was lost. `None` when it could not be opened, `ask` had no answer, or
    /// the session was still busy after `wait` -- never blocked on, so no
    /// caller queues behind a describe stuck on a lock.
    fn aside<T>(&self, wait: Duration, ask: impl FnOnce(&Connection) -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + wait;
        let mut side = loop {
            match self.side.try_lock() {
                Ok(side) => break side,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        };
        if side.as_ref().is_none_or(Connection::is_lost) {
            let server = ServerConfig {
                statement_timeout: SIDE_TIMEOUT_SECONDS,
                ..self.server()
            };
            *side = Self::connect(&server, self.route.clone(), &self.startup, self.held())
                .and_then(|side| side.with_side_bound())
                .ok();
        }
        ask(side.as_ref()?)
    }

    /// Learn the statement's column types while it runs, so its rows can be
    /// shown by type -- numbers aligned, geometry as text -- as they stream in
    /// rather than once it is done. On the side session: a describe this
    /// session's server refuses aborts the transaction it is in (see
    /// [`Self::run`]), and the side session has none of the user's to abort.
    /// One that cannot see what this session sees -- a temporary table, a
    /// `SET search_path` -- learns nothing, and the rows are rendered at the
    /// end as before. So does one that times out on a lock, or waits out
    /// another statement's describe or stop on the side session.
    ///
    /// The first rows are held for it ([`Feed::await_types`]). Sent beside
    /// the statement, it usually answers before them; the wait is felt while
    /// the side session is first opened, or queued behind the describes of
    /// statements run at once.
    fn describe_aside(&self, sql: &str, feed: &Feed) {
        feed.await_types(Instant::now() + TYPES_PATIENCE);
        let (this, sql, feed) = (self.clone(), sql.to_string(), feed.clone());
        std::thread::spawn(move || {
            let wait = Duration::from_secs(SIDE_TIMEOUT_SECONDS.into());
            let types = this.aside(wait, |side| {
                let mut client = side.client.lock().ok()?;
                Some(describe_columns(&mut client, &sql))
            });
            feed.describe(
                types
                    .unwrap_or_default()
                    .into_iter()
                    .map(|column| column.type_name)
                    .collect(),
            );
        });
    }

    /// Stop the statement in flight now that it has passed the row limit, if
    /// that undoes nothing: `true` when it was signalled.
    ///
    /// Only a statement that has written nothing, outside any transaction the
    /// user opened. A cancel aborts the transaction it lands in, so stopping
    /// one inside `BEGIN` would throw the user's open work away, and stopping
    /// a write would leave it half done. In the implicit transaction of a
    /// lone statement, `xact_start` is `query_start` to the microsecond.
    ///
    /// Checked and signalled in one statement on the side session, so the
    /// check cannot go stale before the cancel, and no new socket is opened
    /// for it -- a cancel request is a connection of its own, which through a
    /// proxy to a remote server costs a full handshake. The wait for the side
    /// session is bounded, because this session's lock is held through it and
    /// a describe there can be stuck behind a lock the user's own transaction
    /// holds, which only this session can release; still busy, the rows past
    /// the limit are drained.
    ///
    /// The process is the one this session was given at connect. Behind a
    /// transaction pooler -- PgBouncer, Supavisor -- that process serves other
    /// clients between this one's transactions, and a lone read of theirs
    /// passes every check above, so it must also be running this statement's
    /// exact text. `query` is cut at `track_activity_query_size` (1 kB by
    /// default), so a longer statement never matches and is drained. Another
    /// client running byte-for-byte the same lone read on that process at
    /// that moment would still be stopped (known limitation).
    fn stop_at_limit(&self, sql: &str) -> bool {
        let Some(pid) = self.pid else {
            return false;
        };
        // `E''`, so it reads the same whatever `standard_conforming_strings` is.
        let text = format!("E'{}'", sql.replace('\\', r"\\").replace('\'', "''"));
        let wait = Duration::from_secs(SIDE_TIMEOUT_SECONDS.into());
        let signalled = self.aside(wait, |side| {
            let result = side
                .internal_query(&format!(
                    "SELECT pg_catalog.pg_cancel_backend(pid)
                     FROM pg_catalog.pg_stat_activity
                     WHERE pid = {pid} AND state = 'active' AND query = {text}
                       AND xact_start = query_start AND backend_xid IS NULL"
                ))
                .ok()?;
            Some(result.rows.first()?.get(0) == Some("t"))
        });
        signalled == Some(true)
    }

    pub fn databases(&self) -> Result<super::Databases, DbError> {
        CatalogReader::Native(self).databases()
    }

    pub fn catalog(&self) -> Result<Catalog, DbError> {
        CatalogReader::Native(self).catalog()
    }

    pub fn routines(&self) -> Result<Catalog, DbError> {
        CatalogReader::Native(self).routines()
    }

    pub fn sequences(&self) -> Result<Catalog, DbError> {
        CatalogReader::Native(self).sequences()
    }

    pub fn sequence_ddl(&self, schema: &str, name: &str) -> Result<String, DbError> {
        CatalogReader::Native(self).sequence_ddl(schema, name)
    }

    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        CatalogReader::Native(self).references(schema, relation)
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        CatalogReader::Native(self).structure(schema, relation)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &super::CancelToken,
    ) -> Result<Structure, DbError> {
        CatalogReader::Native(self).structure_cancellable(schema, relation, cancel)
    }

    pub fn roles(&self) -> Result<super::roles::Roles, DbError> {
        CatalogReader::Native(self).roles()
    }

    pub fn object_grants(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<super::roles::ObjectGrants, DbError> {
        CatalogReader::Native(self).object_grants(schema, name)
    }

    pub fn role_reach(&self, name: &str) -> Result<super::roles::Reach, DbError> {
        CatalogReader::Native(self).role_reach(name)
    }

    pub fn role_grants(&self, name: &str) -> Result<super::roles::RoleGrants, DbError> {
        CatalogReader::Native(self).role_grants(name)
    }

    pub fn role_access(&self, name: &str) -> Result<super::roles::RoleAccess, DbError> {
        CatalogReader::Native(self).role_access(name)
    }

    pub fn role_reports(
        &self,
        roles: &super::roles::Roles,
    ) -> Result<super::roles::Reports, DbError> {
        CatalogReader::Native(self).role_reports(roles)
    }

    pub fn ddl(&self, schema: &str, relation: &str, kind: RelationKind) -> Result<String, DbError> {
        CatalogReader::Native(self).ddl(schema, relation, kind)
    }

    pub fn export_ddl(&self, schema: &str, relation: &str) -> Result<ExportDdl, DbError> {
        CatalogReader::Native(self).export_ddl(schema, relation)
    }

    pub fn export_sequences(&self, schema: &str, tables: &[String]) -> Result<Sequences, DbError> {
        CatalogReader::Native(self).export_sequences(schema, tables)
    }

    /// On a connection of its own, opened exactly as this one was, so a size
    /// waiting on a relation's lock never holds the mutex a user's query waits
    /// on. The side connection is dropped on return.
    pub fn sizes(&self) -> Result<Sizes, DbError> {
        let side = self.side_session()?;
        if let Ok(mut slot) = self.sizes_cancel.lock() {
            *slot = Some(side.cancel.clone());
        }
        let result = assemble_sizes(side.internal_query(SIZES_SQL)?);
        if let Ok(mut slot) = self.sizes_cancel.lock() {
            *slot = None;
        }
        result
    }

    /// A session of its own, built from this connection's config, so it
    /// carries whatever that config holds -- the read-only hold of an agent's
    /// connection included -- from its first statement.
    fn side_session(&self) -> Result<Self, DbError> {
        Self::connect(
            &self.server(),
            self.route.clone(),
            &self.startup,
            self.held(),
        )
    }

    /// A Cancel stops it before any of its statements as well as during one:
    /// one that reaches the session while it is idle between them is dropped
    /// by the server, and would let the rest run.
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        self.graph.read(|held| {
            let query = |template: &str| {
                let held = Fetch {
                    held: Some(held),
                    ..Fetch::default()
                };
                let sql = template.replace(
                    "{schemas}",
                    &schema_literals(super::Engine::Postgres, schemas),
                );
                self.run(&sql, false, held, None)
            };
            let columns = query(GRAPH_COLUMNS_SQL)?;
            let unique_keys = query(GRAPH_UNIQUE_KEYS_SQL)?;
            let foreign_keys = query(GRAPH_FOREIGN_KEYS_SQL)?;
            assemble_schema_graph(schemas, &columns, &unique_keys, &foreign_keys)
        })
    }
}

/// PostgreSQL's catalog is the same over both transports. Keeping these
/// queries together also gives exported definitions identical quoting and
/// dependency handling. Catalog reads never ask the grid for an edit target.
pub(super) enum CatalogReader<'a> {
    Native(&'a Connection),
    Odbc(&'a super::external::Connection),
}

impl CatalogReader<'_> {
    fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        match self {
            Self::Native(connection) => connection.internal_query(sql),
            Self::Odbc(connection) => connection.internal_query(sql),
        }
    }

    fn membership_cache(&self) -> &OnceLock<bool> {
        match self {
            Self::Native(connection) => &connection.per_membership,
            Self::Odbc(connection) => &connection.per_membership,
        }
    }

    pub(super) fn sizes(&self) -> Result<Sizes, DbError> {
        assemble_sizes(self.internal_query(SIZES_SQL)?)
    }

    pub fn databases(&self) -> Result<super::Databases, DbError> {
        assemble_databases(&self.internal_query(DATABASES_SQL)?)
    }

    pub fn catalog(&self) -> Result<Catalog, DbError> {
        assemble_catalog(self.internal_query(RELATIONS_SQL)?, QueryResult::default())
    }

    pub fn routines(&self) -> Result<Catalog, DbError> {
        assemble_catalog(QueryResult::default(), self.internal_query(ROUTINES_SQL)?)
    }

    pub fn sequences(&self) -> Result<Catalog, DbError> {
        assemble_sequences(self.internal_query(SEQUENCES_SQL)?)
    }

    /// `CREATE SEQUENCE` for `schema.name`, composed from `pg_sequences`.
    pub fn sequence_ddl(&self, schema: &str, name: &str) -> Result<String, DbError> {
        let parts = self.internal_query(&structure_sql(SEQUENCE_PARTS_SQL, schema, name))?;
        let row = parts
            .rows
            .first()
            .ok_or_else(|| plain_error(format!("{schema} has no sequence {name}.")))?;
        let cell = |column| required_cell(&parts, row, column);
        Ok(compose_sequence(
            schema,
            name,
            &SequenceParts {
                data_type: cell("data_type")?,
                increment: cell("increment_by")?,
                minimum: cell("min_value")?,
                maximum: cell("max_value")?,
                start: cell("start_value")?,
                cache: cell("cache_size")?,
                cycle: cell("cycle")? == "true",
            },
        ))
    }

    pub fn references(&self, schema: &str, relation: &str) -> Result<Vec<IncomingKey>, DbError> {
        assemble_references(&self.internal_query(&structure_sql(
            REFERENCES_SQL,
            schema,
            relation,
        ))?)
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.structure_with(schema, relation, None)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &super::CancelToken,
    ) -> Result<Structure, DbError> {
        self.structure_with(schema, relation, Some(cancel))
    }

    fn structure_with(
        &self,
        schema: &str,
        relation: &str,
        cancel: Option<&super::CancelToken>,
    ) -> Result<Structure, DbError> {
        let run = |template| {
            if cancel.is_some_and(super::CancelToken::is_asked) {
                return Err(plain_error(super::CANCELLED_UNSENT.into()));
            }
            self.internal_query(&structure_sql(template, schema, relation))
        };
        let columns = run(STRUCTURE_COLUMNS_SQL)?;
        let comments = comments(&columns);
        let choices = choices(&columns);
        let indexes = run(STRUCTURE_INDEXES_SQL)?;
        let constraints = run(STRUCTURE_CONSTRAINTS_SQL)?;
        let keys = run(STRUCTURE_FOREIGN_KEYS_SQL)?;
        let mut structure = assemble_structure(columns, indexes, constraints)?;
        for ((column, comment), choices) in structure.columns.iter_mut().zip(comments).zip(choices)
        {
            column.comment = comment;
            column.choices = choices;
        }
        structure.foreign_keys = assemble_foreign_keys(&keys)?;
        Ok(structure)
    }

    /// Whether the connection may read passwords (`pg_authid`), and whether
    /// the server keeps an inherit option per membership (Postgres 16 on).
    fn role_catalog(&self) -> Result<(bool, bool), DbError> {
        let probe = self.internal_query(
            "SELECT CASE WHEN pg_catalog.has_table_privilege('pg_catalog.pg_authid', 'SELECT')
                 THEN 'y' ELSE 'n' END AS passwords,
                 CASE WHEN pg_catalog.current_setting('server_version_num')::int >= 160000
                 THEN 'y' ELSE 'n' END AS per_membership",
        )?;
        let row = probe.rows.first().cloned().unwrap_or_default();
        let per_membership = required_cell(&probe, &row, "per_membership")? == "y";
        _ = self.membership_cache().set(per_membership);
        Ok((
            required_cell(&probe, &row, "passwords")? == "y",
            per_membership,
        ))
    }

    /// [`Self::role_catalog`]'s second answer, asked of the server once.
    fn per_membership(&self) -> Result<bool, DbError> {
        cached_once(self.membership_cache(), || Ok(self.role_catalog()?.1))
    }

    pub fn roles(&self) -> Result<super::roles::Roles, DbError> {
        use super::roles::{assemble_roles, memberships_sql, roles_sql};
        let (passwords, per_membership) = self.role_catalog()?;
        let roles = self.internal_query(&roles_sql(passwords))?;
        let memberships = self.internal_query(&memberships_sql(per_membership))?;
        assemble_roles(&roles, &memberships)
    }

    pub fn object_grants(
        &self,
        schema: &str,
        name: &str,
    ) -> Result<super::roles::ObjectGrants, DbError> {
        use super::roles::{RELATION_GRANTS_SQL, assemble_grants};
        let grants = self.internal_query(&structure_sql(RELATION_GRANTS_SQL, schema, name))?;
        assemble_grants(&grants, self.roles()?)
    }

    pub fn role_reach(&self, name: &str) -> Result<super::roles::Reach, DbError> {
        use super::roles::{assemble_reach, owns_sql, reach_sql};
        let per_membership = self.per_membership()?;
        let reach = self.internal_query(&reach_sql(name, per_membership))?;
        let owns = self.internal_query(&owns_sql(name, per_membership))?;
        assemble_reach(&reach, &owns)
    }

    pub fn role_grants(&self, name: &str) -> Result<super::roles::RoleGrants, DbError> {
        use super::roles::{assemble_role_grants, owns_sql, role_grants_sql, schema_access_sql};
        let per_membership = self.per_membership()?;
        let held = self.internal_query(&role_grants_sql(name, per_membership))?;
        let schemas = self.internal_query(&schema_access_sql(name, per_membership))?;
        let owns = self.internal_query(&owns_sql(name, per_membership))?;
        assemble_role_grants(&held, &schemas, &owns)
    }

    /// What the role `name` holds on every database of the server.
    pub fn role_access(&self, name: &str) -> Result<super::roles::RoleAccess, DbError> {
        use super::roles::{assemble_role_access, database_access_sql};
        let per_membership = self.per_membership()?;
        assemble_role_access(&self.internal_query(&database_access_sql(name, per_membership))?)
    }

    pub fn role_reports(
        &self,
        roles: &super::roles::Roles,
    ) -> Result<super::roles::Reports, DbError> {
        use super::roles::{PUBLIC_GRANTS_SQL, SESSIONS_SQL, UNUSED_ROLES_SQL, assemble_reports};
        let public = self.internal_query(PUBLIC_GRANTS_SQL)?;
        let unused = self.internal_query(UNUSED_ROLES_SQL)?;
        let sessions = self.internal_query(SESSIONS_SQL)?;
        assemble_reports(roles, &public, &unused, &sessions)
    }

    /// A view's options are its `WITH (…)`, its check option among them.
    ///
    /// ponytail: a partition is written as a table of its own, without its
    /// `PARTITION OF … FOR VALUES`; a foreign table's per-column options are
    /// left out; a `serial` column's `nextval('…_seq'::regclass)` default names
    /// a sequence nothing here creates; a materialized view is written as
    /// populated. `relpartbound`, `attfdwoptions`, `pg_get_serial_sequence`
    /// and `relispopulated` are where each is.
    pub fn ddl(&self, schema: &str, relation: &str, kind: RelationKind) -> Result<String, DbError> {
        Ok(self.render_ddl(schema, relation, kind, false)?.create)
    }

    /// A table's DDL with its foreign keys left to statements of their own.
    ///
    /// A table in an inheritance is refused: its DDL writes no `INHERITS` or
    /// `PARTITION OF`, so a child would come back on its own, and a parent's
    /// rows are read without `ONLY`, so they hold every child's too, which a
    /// file holding the children as well writes twice. The partitions of a
    /// partitioned table in the schema never reach here; a partition whose
    /// parent is in another schema, and old-style inheritance, do.
    ///
    /// ponytail: refused rather than written. The upgrade is `INHERITS` (or
    /// `PARTITION OF … FOR VALUES` from `relpartbound`) in the DDL and `ONLY`
    /// on a parent's rows.
    pub fn export_ddl(&self, schema: &str, relation: &str) -> Result<ExportDdl, DbError> {
        let name = Engine::Postgres.qualified(schema, relation);
        let family = self.internal_query(&format!(
            "SELECT
                 (SELECT pg_catalog.string_agg(
                      parent_namespace.nspname || '.' || parent.relname, ', '
                      ORDER BY parent_namespace.nspname, parent.relname)
                  FROM pg_catalog.pg_inherits AS inheritance
                  JOIN pg_catalog.pg_class AS parent ON parent.oid = inheritance.inhparent
                  JOIN pg_catalog.pg_namespace AS parent_namespace
                      ON parent_namespace.oid = parent.relnamespace
                  WHERE inheritance.inhrelid = {0}::regclass) AS parents,
                 (SELECT pg_catalog.string_agg(
                      child_namespace.nspname || '.' || child.relname, ', '
                      ORDER BY child_namespace.nspname, child.relname)
                  FROM pg_catalog.pg_inherits AS inheritance
                  JOIN pg_catalog.pg_class AS child ON child.oid = inheritance.inhrelid
                  JOIN pg_catalog.pg_namespace AS child_namespace
                      ON child_namespace.oid = child.relnamespace
                  WHERE inheritance.inhparent = {0}::regclass) AS children",
            Engine::Postgres.quote_literal(&name)
        ))?;
        let row = family.rows.first().cloned().unwrap_or_default();
        if let Some(parents) = optional_cell(&family, &row, "parents") {
            return Err(plain_error(format!(
                "it inherits from {parents}, which an export does not write yet."
            )));
        }
        if let Some(children) = optional_cell(&family, &row, "children") {
            return Err(plain_error(format!(
                "{children} inherit from it, which an export does not write yet."
            )));
        }
        self.render_ddl(schema, relation, RelationKind::Table, true)
    }

    /// The sequences columns of `tables` own, as the statements that bring
    /// them back: created before the tables whose defaults name them, set
    /// where they stood after the rows are in.
    ///
    /// A sequence of the schema their defaults name that none of them owns
    /// (one shared, or one an unexported table owns) is created and set too,
    /// owned by nothing: its owner is not in the file. One in another schema
    /// is that schema's to bring back.
    ///
    /// ponytail: a default naming an exported identity column's sequence is
    /// refused. The upgrade is pg_dump's: the column's identity added after
    /// the tables with `ADD GENERATED … (SEQUENCE NAME …)`, ahead of the
    /// tables whose defaults name it.
    pub fn export_sequences(&self, schema: &str, tables: &[String]) -> Result<Sequences, DbError> {
        let mut sequences = Sequences::default();
        if tables.is_empty() {
            return Ok(sequences);
        }
        let names: Vec<String> = tables
            .iter()
            .map(|table| Engine::Postgres.quote_literal(table))
            .collect();
        // Not `pg_sequences`, which reads where every sequence in the database
        // stands, so one dropped by another session meanwhile fails the read.
        // `owned` is each sequence a column of `tables` owns, as `serial` or
        // as an identity; `named` is each other sequence of the schema their
        // defaults name.
        let tables_sql = format!(
            "table_namespace.nspname = {} AND table_class.relname IN ({})",
            Engine::Postgres.quote_literal(schema),
            names.join(", ")
        );
        // An identity column's sequence is created by its table's `CREATE`,
        // under a name of the server's choosing and only once that table is,
        // so a default naming it would replay against no such sequence.
        let borrowed = self.internal_query(&format!(
            "SELECT table_class.relname || '.' || attribute.attname AS borrower,
                 sequence_class.relname AS sequence_name,
                 owner_class.relname || '.' || owner_attribute.attname AS owner
             FROM pg_catalog.pg_depend AS dependency
             JOIN pg_catalog.pg_attrdef AS attribute_default
                 ON attribute_default.oid = dependency.objid
             JOIN pg_catalog.pg_class AS table_class
                 ON table_class.oid = attribute_default.adrelid
             JOIN pg_catalog.pg_namespace AS table_namespace
                 ON table_namespace.oid = table_class.relnamespace
             JOIN pg_catalog.pg_attribute AS attribute
                 ON attribute.attrelid = table_class.oid
                 AND attribute.attnum = attribute_default.adnum
             JOIN pg_catalog.pg_class AS sequence_class
                 ON sequence_class.oid = dependency.refobjid AND sequence_class.relkind = 'S'
             JOIN pg_catalog.pg_depend AS identity
                 ON identity.objid = sequence_class.oid AND identity.deptype = 'i'
                 AND identity.classid = 'pg_catalog.pg_class'::regclass
                 AND identity.refclassid = 'pg_catalog.pg_class'::regclass
             JOIN pg_catalog.pg_class AS owner_class ON owner_class.oid = identity.refobjid
             JOIN pg_catalog.pg_attribute AS owner_attribute
                 ON owner_attribute.attrelid = owner_class.oid
                 AND owner_attribute.attnum = identity.refobjsubid
             WHERE dependency.classid = 'pg_catalog.pg_attrdef'::regclass
                 AND dependency.refclassid = 'pg_catalog.pg_class'::regclass
                 AND {tables_sql}
                 AND owner_class.relnamespace = table_namespace.oid
                 AND owner_class.relname IN ({})
             ORDER BY 1",
            names.join(", ")
        ))?;
        if let Some(row) = borrowed.rows.first() {
            let cell = |name: &str| required_cell(&borrowed, row, name);
            return Err(plain_error(format!(
                "the default of {} takes its values from {}, the sequence of the identity \
                 column {}, which the file cannot name: its table's CREATE makes it under a \
                 name of its own. Export one of the two tables without the other.",
                cell("borrower")?,
                cell("sequence_name")?,
                cell("owner")?
            )));
        }
        let result = self.internal_query(&format!(
            "WITH owned AS (
                 SELECT dependency.objid AS sequence_oid,
                     table_class.relname AS table_name,
                     attribute.attname AS column_name,
                     attribute.attnum AS position,
                     dependency.deptype::text AS owner_kind
                 FROM pg_catalog.pg_depend AS dependency
                 JOIN pg_catalog.pg_class AS table_class
                     ON table_class.oid = dependency.refobjid
                 JOIN pg_catalog.pg_namespace AS table_namespace
                     ON table_namespace.oid = table_class.relnamespace
                 JOIN pg_catalog.pg_attribute AS attribute
                     ON attribute.attrelid = table_class.oid
                     AND attribute.attnum = dependency.refobjsubid
                 WHERE dependency.classid = 'pg_catalog.pg_class'::regclass
                     AND dependency.refclassid = 'pg_catalog.pg_class'::regclass
                     AND dependency.deptype IN ('a', 'i')
                     AND {tables_sql}
             ), named AS (
                 SELECT DISTINCT dependency.refobjid AS sequence_oid,
                     NULL::name AS table_name,
                     NULL::name AS column_name,
                     NULL::int2 AS position,
                     'n' AS owner_kind
                 FROM pg_catalog.pg_depend AS dependency
                 JOIN pg_catalog.pg_attrdef AS attribute_default
                     ON attribute_default.oid = dependency.objid
                 JOIN pg_catalog.pg_class AS table_class
                     ON table_class.oid = attribute_default.adrelid
                 JOIN pg_catalog.pg_namespace AS table_namespace
                     ON table_namespace.oid = table_class.relnamespace
                 WHERE dependency.classid = 'pg_catalog.pg_attrdef'::regclass
                     AND dependency.refclassid = 'pg_catalog.pg_class'::regclass
                     AND {tables_sql}
                     AND dependency.refobjid NOT IN (SELECT sequence_oid FROM owned)
                     AND dependency.refobjid IN (
                         SELECT oid FROM pg_catalog.pg_class
                         WHERE relnamespace = table_namespace.oid
                     )
             )
             SELECT sequence_namespace.nspname AS sequence_schema,
                 sequence_class.relname AS sequence_name,
                 wanted.table_name,
                 wanted.column_name,
                 wanted.owner_kind,
                 pg_catalog.format_type(sequence.seqtypid, NULL) AS data_type,
                 sequence.seqstart::text AS start_value,
                 sequence.seqmin::text AS min_value,
                 sequence.seqmax::text AS max_value,
                 sequence.seqincrement::text AS increment_by,
                 sequence.seqcycle::text AS cycle,
                 sequence.seqcache::text AS cache_size,
                 CASE WHEN access.readable
                     THEN pg_catalog.pg_sequence_last_value(sequence_class.oid)::text
                 END AS last_value,
                 access.readable::text AS readable,
                 pg_catalog.has_sequence_privilege(sequence_class.oid, 'SELECT')::text
                     AS selectable
             FROM (SELECT * FROM owned UNION ALL SELECT * FROM named) AS wanted
             JOIN pg_catalog.pg_class AS sequence_class
                 ON sequence_class.oid = wanted.sequence_oid AND sequence_class.relkind = 'S'
             JOIN pg_catalog.pg_namespace AS sequence_namespace
                 ON sequence_namespace.oid = sequence_class.relnamespace
             JOIN pg_catalog.pg_sequence AS sequence ON sequence.seqrelid = sequence_class.oid
             CROSS JOIN LATERAL (
                 SELECT pg_catalog.has_sequence_privilege(sequence_class.oid, 'SELECT, USAGE')
                     AS readable
             ) AS access
             ORDER BY wanted.table_name NULLS LAST, wanted.position,
                 sequence_namespace.nspname, sequence_class.relname"
        ))?;
        for row in &result.rows {
            let cell = |name: &str| required_cell(&result, row, name);
            let sequence =
                Engine::Postgres.qualified(cell("sequence_schema")?, cell("sequence_name")?);
            let kind = cell("owner_kind")?;
            // `last_value` is NULL for a role that may not read the sequence,
            // and for one whose next value is not yet taken: never used, or
            // set by `setval(…, false)`. Only the sequence itself says where
            // the second stands.
            let set = match optional_cell(&result, row, "last_value") {
                Some(last) => Some((last.to_string(), "true".to_string())),
                None if cell("selectable")? == "true" => {
                    let state = self.internal_query(&format!(
                        "SELECT last_value::text AS last_value, is_called::text AS is_called \
                         FROM {sequence}"
                    ))?;
                    let row = state
                        .rows
                        .first()
                        .ok_or_else(|| plain_error(format!("{sequence} has no state to read.")))?;
                    Some((
                        required_cell(&state, row, "last_value")?.to_string(),
                        required_cell(&state, row, "is_called")?.to_string(),
                    ))
                }
                None => {
                    sequences.unreadable.push(sequence.clone());
                    None
                }
            };
            // The definition and the value are read apart, the value from the
            // sequence as it stands now: an `ALTER SEQUENCE` and a `setval`
            // committed in between pair the old bounds with a value only the
            // new ones allow, which a replay refuses.
            if let Some((last, _)) = &set
                && outside_bounds(last, cell("min_value")?, cell("max_value")?)
            {
                return Err(plain_error(format!(
                    "{sequence} was changed while it was read: it stands at {last}, \
                     outside the bounds read with it. Export it again."
                )));
            }
            let set = set.map(|(last, called)| format!("{last}, {called}"));
            // A sequence an identity column owns is created by its table, and
            // a `named` one by no table at all.
            let column_of = || -> Result<(String, String), DbError> {
                Ok((
                    Engine::Postgres.qualified(schema, cell("table_name")?),
                    Engine::Postgres.quote_identifier(cell("column_name")?),
                ))
            };
            if kind != "i" {
                sequences.before_tables.push(format!(
                    "CREATE SEQUENCE {sequence} AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} \
                     START WITH {} CACHE {} {};",
                    cell("data_type")?,
                    cell("increment_by")?,
                    cell("min_value")?,
                    cell("max_value")?,
                    cell("start_value")?,
                    cell("cache_size")?,
                    if cell("cycle")? == "true" {
                        "CYCLE"
                    } else {
                        "NO CYCLE"
                    },
                ));
                if kind == "a" {
                    let (table, column) = column_of()?;
                    sequences.owned_by.push(format!(
                        "ALTER SEQUENCE {sequence} OWNED BY {table}.{column};"
                    ));
                }
                if let Some(set) = set {
                    sequences.values.push(format!(
                        "SELECT pg_catalog.setval({}, {set});",
                        Engine::Postgres.quote_literal(&sequence)
                    ));
                }
            } else {
                let (table, column) = column_of()?;
                let start = cell("start_value")?;
                // The table's `GENERATED … AS IDENTITY` names none of its
                // sequence's options, so the column is given them as they were.
                // The new sequence stands at the default start, which a
                // descending one's bounds refuse, so it restarts in the same
                // statement.
                sequences.identity.push(format!(
                    "ALTER TABLE {table} ALTER COLUMN {column} SET INCREMENT BY {} \
                     SET MINVALUE {} SET MAXVALUE {} SET START WITH {start} RESTART WITH {start} \
                     SET CACHE {} SET {};",
                    cell("increment_by")?,
                    cell("min_value")?,
                    cell("max_value")?,
                    cell("cache_size")?,
                    if cell("cycle")? == "true" {
                        "CYCLE"
                    } else {
                        "NO CYCLE"
                    },
                ));
                if let Some(set) = set {
                    sequences.values.push(format!(
                        "SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence({}, {}), {set});",
                        Engine::Postgres.quote_literal(&table),
                        Engine::Postgres.quote_literal(cell("column_name")?),
                    ));
                }
            }
        }
        Ok(sequences)
    }

    fn render_ddl(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
        keys_apart: bool,
    ) -> Result<ExportDdl, DbError> {
        let name = Engine::Postgres.qualified(schema, relation);
        let view = match kind {
            RelationKind::View => Some("VIEW"),
            RelationKind::MaterializedView => Some("MATERIALIZED VIEW"),
            RelationKind::Table
            | RelationKind::PartitionedTable
            | RelationKind::ForeignTable
            | RelationKind::Dictionary => None,
        };
        if let Some(view) = view {
            let result = self.internal_query(&format!(
                "SELECT pg_catalog.pg_get_viewdef(class.oid, true) AS definition,
                     pg_catalog.array_to_string(class.reloptions, ', ') AS options
                 FROM pg_catalog.pg_class AS class
                 WHERE class.oid = {}::regclass",
                Engine::Postgres.quote_literal(&name)
            ))?;
            let row = result.rows.first().cloned().unwrap_or_default();
            let definition = required_cell(&result, &row, "definition")?;
            let options = match optional_cell(&result, &row, "options") {
                Some(options) if !options.is_empty() => format!(" WITH ({options})"),
                _ => String::new(),
            };
            let mut statements = vec![terminated(&format!(
                "CREATE {view} {name}{options} AS\n{definition}"
            ))];
            if kind == RelationKind::MaterializedView {
                let indexes =
                    self.internal_query(&structure_sql(STRUCTURE_INDEXES_SQL, schema, relation))?;
                for row in &indexes.rows {
                    statements.push(terminated(required_cell(&indexes, row, "definition")?));
                }
            }
            return Ok(ExportDdl {
                create: statements.join("\n"),
                foreign_keys: Vec::new(),
            });
        }

        let structure = self.structure(schema, relation)?;
        let (structure, foreign_keys) = match keys_apart {
            true => split_foreign_keys(Engine::Postgres, schema, relation, &structure),
            false => (structure, Vec::new()),
        };
        let storage = self.internal_query(&structure_sql(TABLE_STORAGE_SQL, schema, relation))?;
        if storage.rows.is_empty() {
            return Err(plain_error(format!("{schema} has no relation {relation}.")));
        }
        let first = &storage.rows.first().cloned().unwrap_or_default();
        let (head, tail) = match (
            optional_cell(&storage, first, "partition_key"),
            optional_cell(&storage, first, "foreign_server"),
        ) {
            (_, Some(server)) => {
                let options: Vec<String> = storage
                    .rows
                    .iter()
                    .filter_map(|row| {
                        Some(format!(
                            "{} {}",
                            Engine::Postgres.quote_identifier(optional_cell(
                                &storage,
                                row,
                                "option_name"
                            )?),
                            Engine::Postgres.quote_literal(optional_cell(
                                &storage,
                                row,
                                "option_value"
                            )?),
                        ))
                    })
                    .collect();
                let server = Engine::Postgres.quote_identifier(server);
                let tail = match options.is_empty() {
                    true => format!(" SERVER {server}"),
                    false => format!(" SERVER {server} OPTIONS ({})", options.join(", ")),
                };
                ("FOREIGN TABLE", tail)
            }
            (Some(key), None) => ("TABLE", format!(" PARTITION BY {key}")),
            (None, None) => ("TABLE", String::new()),
        };
        let create = create_table(
            Engine::Postgres,
            &format!("CREATE {head} {name}"),
            &structure,
            &tail,
            |index| index.definition.clone(),
        );
        Ok(ExportDdl {
            create,
            foreign_keys,
        })
    }
}

/// One column as the server describes it: its type, and where it came from.
///
/// The provenance is plumbing between the probe and [`resolve_edit_target`].
/// Neither the table oid nor the attribute number leaves this module.
struct ProbedColumn {
    type_name: String,
    /// The oid of the table the value was read from, absent for a computed
    /// column. The driver already reports the wire protocol's zero as absent.
    table: Option<u32>,
    /// Postgres's own identity for the column within that table.
    attribute: Option<i16>,
}

/// What each column a statement would return is, in order.
///
/// The simple query protocol hands back every value as text and describes none
/// of it, so the only way to know that a column of digits is an `int8` and not
/// a `numeric` — or that it is `accounts.id` rather than an expression — is to
/// ask separately. Preparing the statement asks: the server parses and plans it
/// and answers with the row description, and it never executes anything —
/// Postgres refuses to prepare the utility statements that would have an
/// effect, and refuses more than one statement at a time. Both refusals arrive
/// here as "nothing known" -- honest, but not free: see [`Connection::run`] for
/// why the ask has to come after the statement ran.
fn describe_columns(client: &mut Client, sql: &str) -> Vec<ProbedColumn> {
    client
        .driver
        .block_on(client.client.prepare(sql))
        .ok()
        .and_then(Result::ok)
        .map(|statement| {
            statement
                .columns()
                .iter()
                .map(|column| ProbedColumn {
                    type_name: result_type_name(column.type_().schema(), column.type_().name()),
                    table: column.table_oid(),
                    attribute: column.column_id(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A type's name as a result carries it. A type of the user's own that is
/// named as the built-in boolean is, such as an enum `"Boolean"`, is quoted, or
/// the grid would read it as that boolean and write `f` for `false`. Not told
/// apart by its schema: `blob_store.bool` would read as a binary type.
fn result_type_name(schema: &str, name: &str) -> String {
    if schema != "pg_catalog" && super::Engine::Postgres.boolean_values(name).is_some() {
        format!("\"{name}\"")
    } else {
        name.to_string()
    }
}

/// The one table every column that came from a table came from.
///
/// A result set spanning two of them is a join, and a row of it is not a row of
/// either table, so there is nothing to write back to. A result set spanning
/// none is entirely computed.
fn sole_table(probed: &[ProbedColumn]) -> Option<u32> {
    let mut tables = probed.iter().filter_map(|column| column.table);
    let first = tables.next()?;
    tables.all(|table| table == first).then_some(first)
}

/// One table as the catalog describes it, keyed by Postgres's own column
/// identity so the probe's provenance can be matched to a name.
struct KeyedTable {
    schema: String,
    table: String,
    columns: Vec<TableColumn>,
    key: Vec<i16>,
    /// The session renders a float with every digit it needs to read back as
    /// itself ([`floats_round_trip`]), so its text names its value.
    floats_round_trip: bool,
}

struct TableColumn {
    attribute: i16,
    name: String,
    /// [`EDIT_COLUMNS_SQL`]'s `type_name`.
    type_name: String,
    /// A generated column: matched, never set.
    generated: bool,
}

/// Whether a session renders every float with the digits it needs to read
/// back as itself. From 12 any `extra_float_digits` above 0 picks the shortest
/// exact form. Before, it only adds digits, and below 3 a `float4` or a
/// `float8` can still print the same text as a value beside it.
fn floats_round_trip(extra_float_digits: i32, server_version_num: i32) -> bool {
    match server_version_num >= 120_000 {
        true => extra_float_digits > 0,
        false => extra_float_digits >= 3,
    }
}

fn keyed_table(result: &QueryResult) -> Option<KeyedTable> {
    let first = result.rows.first()?;
    let mut keyed = KeyedTable {
        schema: required_cell(result, first, "schema_name")
            .ok()?
            .to_string(),
        table: required_cell(result, first, "table_name").ok()?.to_string(),
        columns: Vec::new(),
        key: Vec::new(),
        floats_round_trip: floats_round_trip(
            required_cell(result, first, "extra_float_digits")
                .ok()?
                .parse()
                .ok()?,
            required_cell(result, first, "server_version_num")
                .ok()?
                .parse()
                .ok()?,
        ),
    };

    for row in &result.rows {
        let attribute: i16 = required_cell(result, row, "attribute_number")
            .ok()?
            .parse()
            .ok()?;
        keyed.columns.push(TableColumn {
            attribute,
            name: required_cell(result, row, "column_name").ok()?.to_string(),
            type_name: required_cell(result, row, "type_name").ok()?.to_string(),
            generated: required_cell(result, row, "is_generated").ok()? == "yes",
        });
        if required_cell(result, row, "in_primary_key").ok()? == "yes" {
            keyed.key.push(attribute);
        }
    }

    Some(keyed)
}

/// What a result over `table` can be written back to, and when the answer is
/// no for a reason the user can act on, that reason: a table with a primary
/// key is named by it, one without by every column.
fn edit_outcome(
    probed: &[ProbedColumn],
    table: &KeyedTable,
) -> (Option<EditTarget>, Option<String>) {
    if !table.key.is_empty() {
        return (resolve_edit_target(probed, table), None);
    }
    resolve_keyless_target(probed, table)
}

/// Whether `=` against a column's value rendered as text finds it, for the
/// type [`EDIT_COLUMNS_SQL`] names. Fail closed: only types the compose server
/// was seen to match are listed.
///
/// ponytail: a type is added when
/// `tests::live_every_listed_type_matches_its_row_by_its_rendered_text`
/// exercises it. Left off: `json`, `xml`, `point` and `polygon` (no `=` of their
/// own), `box`, `circle` and `path` (an `=` that compares size, so a row would
/// match others it is not), `line` and `lseg` with them (never exercised), the
/// PostGIS types (a rendering that loses the SRID), `bytea` (rendered as
/// `\x…` and quoted as that text, which reads as those bytes only while
/// `standard_conforming_strings` is on), and arrays, ranges, enums and domains.
fn is_matchable(type_name: &str) -> bool {
    matches!(
        type_name,
        "bpchar"
            | "varchar"
            | "text"
            | "int2"
            | "int4"
            | "int8"
            | "numeric"
            | "float4"
            | "float8"
            | "bool"
            | "jsonb"
            | "money"
            | "interval"
            | "uuid"
            | "date"
            | "time"
            | "timetz"
            | "timestamp"
            | "timestamptz"
    )
}

/// The target of a result set over a table with no primary key: every column
/// of the table names the row, a NULL as `IS NULL`, the generated columns
/// matched but never set. Or the reason it cannot be, when the user can do
/// something about it.
///
/// Never a unique index, and never some of the columns: a column left out of
/// the `WHERE` matches rows the user is not looking at, so a column that cannot
/// be matched by its value, or that the result omits, makes the whole result
/// read-only.
fn resolve_keyless_target(
    probed: &[ProbedColumn],
    table: &KeyedTable,
) -> (Option<EditTarget>, Option<String>) {
    let attribute_of = |column: &ProbedColumn| column.table.and(column.attribute);
    // As for a key: two result columns reading one table column are the two
    // sides of a self-join, and a column computed beside the real ones is no
    // table's row.
    let mut origins = HashSet::new();
    if !probed
        .iter()
        .map(attribute_of)
        .all(|attribute| attribute.is_some_and(|attribute| origins.insert(attribute)))
    {
        return (None, None);
    }
    let refusal = |what: String| {
        Some(format!(
            "A table without a primary key is edited by matching every column, and {what}."
        ))
    };
    if let Some(column) = table
        .columns
        .iter()
        .find(|column| !is_matchable(&column.type_name))
    {
        return (
            None,
            refusal(format!(
                "{} ({}) cannot be matched by its value",
                column.name, column.type_name
            )),
        );
    }
    // At too low an `extra_float_digits` a float renders rounded, so its text
    // misses its row or names another holding the rounded value.
    if !table.floats_round_trip
        && let Some(column) = table
            .columns
            .iter()
            .find(|column| matches!(column.type_name.as_str(), "float4" | "float8"))
    {
        return (
            None,
            refusal(format!(
                "{} ({}) cannot be matched by its value while extra_float_digits is too \
                 low to print it exactly",
                column.name, column.type_name
            )),
        );
    }
    let mut keys = Vec::new();
    let mut fixed = Vec::new();
    for column in &table.columns {
        let Some(at) = probed
            .iter()
            .position(|probed| attribute_of(probed) == Some(column.attribute))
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
    let columns = probed
        .iter()
        .map(|probed| {
            let attribute = attribute_of(probed)?;
            table
                .columns
                .iter()
                .find(|column| column.attribute == attribute)
                .map(|column| column.name.clone())
        })
        .collect();
    let target = EditTarget {
        schema: table.schema.clone(),
        table: table.table.clone(),
        columns,
        keys,
        row_match: RowMatch::EveryColumn { fixed },
        ..Default::default()
    };
    (Some(target), None)
}

/// The probe's provenance decided against one table's catalog entry.
///
/// Refuses unless *every* primary key column is present in the result set: a
/// partial key matches more rows than the one the user is looking at, and an
/// empty one matches all of them.
fn resolve_edit_target(probed: &[ProbedColumn], table: &KeyedTable) -> Option<EditTarget> {
    // The caller has already established that the columns carrying a table all
    // carry the same one, so carrying a table at all means carrying this one.
    let attribute_of = |column: &ProbedColumn| column.table.and(column.attribute);
    // Two result columns reading the same table column are the two sides of a
    // self-join, and no driver reports the alias that tells them apart. The key
    // below is located by position, so it would resolve to whichever side came
    // first and write the edit at the other row's key; the same shape also
    // generates one SET clause per side for the same column. Refusing the whole
    // result set is one answer to both.
    let mut origins = HashSet::new();
    if !probed
        .iter()
        .filter_map(attribute_of)
        .all(|attribute| origins.insert(attribute))
    {
        return None;
    }
    let keys = table
        .key
        .iter()
        .map(|attribute| {
            probed
                .iter()
                .position(|column| attribute_of(column) == Some(*attribute))
        })
        .collect::<Option<Vec<usize>>>()?;
    if keys.is_empty() {
        return None;
    }

    Some(EditTarget {
        schema: table.schema.clone(),
        table: table.table.clone(),
        columns: probed
            .iter()
            .map(|column| {
                let attribute = attribute_of(column)?;
                table
                    .columns
                    .iter()
                    .find(|column| column.attribute == attribute)
                    .map(|column| column.name.clone())
            })
            .collect(),
        keys,
        ..Default::default()
    })
}

/// A relation name is user data and can contain a quote.
/// Whether a sequence's `value` lies outside its `minimum` and `maximum`, all
/// as the server prints them. Text that does not read as a bigint is taken as
/// inside: the server's, not this check's, to refuse.
fn outside_bounds(value: &str, minimum: &str, maximum: &str) -> bool {
    match (
        value.parse::<i64>(),
        minimum.parse::<i64>(),
        maximum.parse::<i64>(),
    ) {
        (Ok(value), Ok(minimum), Ok(maximum)) => value < minimum || value > maximum,
        _ => false,
    }
}

/// Each column's comment, read from the bytes `STRUCTURE_COLUMNS_SQL` sends:
/// a byte that is not UTF-8 shows as `�` rather than failing the tab.
fn comments(columns: &QueryResult) -> Vec<Option<String>> {
    columns
        .rows
        .iter()
        .map(|row| hex_cell(columns, row, "column_comment_hex", None))
        .collect()
}

/// Each column's enum labels, empty where it has none. Unlike a comment's, a
/// label is a value to write back, so one that is not UTF-8 offers the column
/// nothing: a `�` in its place would be a value the column does not hold.
fn choices(columns: &QueryResult) -> Vec<Vec<String>> {
    columns
        .rows
        .iter()
        .map(|row| {
            optional_cell(columns, row, "column_choices_hex")
                .and_then(|hex| hex::decode(hex).ok())
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default()
        })
        .collect()
}

/// Under either `standard_conforming_strings` ([`super::postgres_literal`]).
fn structure_sql(template: &str, schema: &str, relation: &str) -> String {
    super::structure_sql_quoted(template, schema, relation, super::postgres_literal)
}

/// What `pg_sequences` says of a sequence's definition, each as text.
struct SequenceParts<'a> {
    data_type: &'a str,
    increment: &'a str,
    minimum: &'a str,
    maximum: &'a str,
    start: &'a str,
    cache: &'a str,
    cycle: bool,
}

/// Postgres has no `pg_get_*def` for a sequence, so the statement is written
/// out of what `pg_sequences` holds, every name quoted.
fn compose_sequence(schema: &str, name: &str, parts: &SequenceParts) -> String {
    format!(
        "CREATE SEQUENCE {} AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} \
         CACHE {} {};",
        Engine::Postgres.qualified(schema, name),
        parts.data_type,
        parts.increment,
        parts.minimum,
        parts.maximum,
        parts.start,
        parts.cache,
        if parts.cycle { "CYCLE" } else { "NO CYCLE" },
    )
}

/// A result read off the wire, held across the reads [`Connection::run`]
/// splits it into. Rows are taken as they arrive, so one past the limit is
/// dropped as soon as it is counted rather than held until the last one lands.
struct Assembly<'a> {
    sql: &'a str,
    fetch: Fetch<'a>,
    result: QueryResult,
    /// Statements the server completed -- one `CommandComplete` each, which is
    /// cheaper and more truthful than re-parsing the SQL to count them.
    commands: usize,
    /// The current set's rows, kept or not, and kept: a fed row is not in
    /// `result.rows` to be counted.
    returned: usize,
    kept: usize,
    /// A cancel went out for the rows past the limit, so the error the
    /// statement ends in is the limit's doing and not the statement's.
    stopping: bool,
    /// Result sets begun. The describe behind the feed's spatial columns
    /// is of the first statement, so it says nothing about any after it.
    sets: usize,
    /// Which of the first set's columns are spatial, once the feed knows.
    spatial: Option<Vec<bool>>,
    row: RowBuilder,
    started: Instant,
    /// How long the kept rows took, once there were as many as the limit.
    filled: Option<Duration>,
}

impl<'a> Assembly<'a> {
    fn new(sql: &'a str, fetch: Fetch<'a>, started: Instant) -> Self {
        Self {
            sql,
            fetch,
            result: QueryResult::default(),
            commands: 0,
            returned: 0,
            kept: 0,
            stopping: false,
            sets: 0,
            spatial: None,
            row: RowBuilder::default(),
            started,
            filled: None,
        }
    }

    fn begin(&mut self, columns: Vec<Column>) {
        self.sets += 1;
        if let Some(feed) = self.fetch.feed {
            feed.begin(columns.clone());
        }
        self.result.columns = columns;
    }

    /// Read until the statement is done or, with `pause`, until the first row
    /// past the limit, which is counted and dropped like every one after it.
    /// `true` when it paused.
    async fn read(
        &mut self,
        messages: &mut Pin<Box<SimpleQueryStream>>,
        pause: bool,
    ) -> Result<bool, DbError> {
        while let Some(message) = messages.next().await {
            let message = match message {
                Ok(message) => message,
                Err(error) if self.stopping && error.code() == Some(&SqlState::QUERY_CANCELED) => {
                    self.result.stopped = Some(Stopped::AtLimit);
                    return Ok(false);
                }
                Err(error) => return Err(query_error(&error, self.sql)),
            };
            match message {
                // One selection can carry several statements, and the grid
                // shows one result set -- so each new description starts the
                // kept set over and the last statement wins. Accumulating
                // across statements would put one statement's rows under
                // another's column names.
                SimpleQueryMessage::RowDescription(columns) => {
                    self.begin(
                        columns
                            .iter()
                            .map(|column| Column {
                                name: column.name().to_string(),
                                data_type: None,
                            })
                            .collect(),
                    );
                    self.result.rows.clear();
                    self.result.bytes = 0;
                    self.result.rows_affected = None;
                    (self.returned, self.kept) = (0, 0);
                    self.filled = None;
                }
                SimpleQueryMessage::Row(row) => {
                    self.returned += 1;
                    if self
                        .fetch
                        .full(self.kept, self.result.bytes, self.result.columns.len())
                    {
                        if pause && self.returned == self.kept + 1 {
                            return Ok(true);
                        }
                        continue;
                    }
                    self.kept += 1;
                    if self.fetch.limit == Some(self.kept) {
                        self.filled = Some(self.started.elapsed());
                        if let Some(feed) = self.fetch.feed {
                            feed.fill();
                        }
                    }
                    // A row arriving with no description before it is not a
                    // path the driver takes today; without this the grid would
                    // render headerless and drop every value it was handed.
                    if self.result.columns.is_empty() {
                        self.begin(
                            row.columns()
                                .iter()
                                .map(|column| Column {
                                    name: column.name().to_string(),
                                    data_type: None,
                                })
                                .collect(),
                        );
                    }

                    // `get` panics on a value the driver cannot decode as
                    // UTF-8, and it would panic here holding the client mutex
                    // — poisoning it and taking the process down with it. A
                    // database whose encoding is SQL_ASCII can return such
                    // bytes for ordinary text.
                    let spatial = match self.fetch.feed {
                        Some(feed) if self.sets == 1 => {
                            if self.spatial.is_none() {
                                self.spatial = feed.types().map(|types| {
                                    types
                                        .iter()
                                        .map(|name| super::is_spatial_type(name))
                                        .collect()
                                });
                            }
                            self.spatial.as_deref()
                        }
                        _ => None,
                    };
                    for index in 0..row.len() {
                        let cell = row.try_get(index).map_err(|_| {
                            non_utf8_error(&self.result.columns, index, self.returned)
                        })?;
                        self.result.bytes += cell.map_or(0, str::len);
                        let wkt = cell
                            .filter(|_| {
                                spatial.is_some_and(|spatial| spatial.get(index) == Some(&true))
                            })
                            .and_then(render_spatial);
                        self.row.push(wkt.as_deref().or(cell));
                    }
                    let cells = self.row.finish()?;
                    match self.fetch.feed {
                        Some(feed) => feed.push(cells),
                        None => self.result.rows.push(cells),
                    }
                }
                SimpleQueryMessage::CommandComplete(count) => {
                    self.result.rows_affected = Some(count);
                    self.commands += 1;
                }
                _ => {}
            }
        }
        Ok(false)
    }

    /// The result, plus the number of statements the server completed.
    ///
    /// Timed to the last kept row when rows past the limit came after it:
    /// what follows, stopping the statement or draining it, is not the wait
    /// for these rows.
    fn finish(mut self) -> (QueryResult, usize) {
        let past_limit = self.returned > self.kept || self.result.stopped.is_some();
        self.result.elapsed = match self.filled {
            Some(filled) if past_limit => filled,
            _ => self.started.elapsed(),
        };
        // A stopped statement's count is only what had arrived, not its size.
        self.result.capped_from =
            (self.result.stopped.is_none() && self.returned > self.kept).then_some(self.returned);
        (self.result, self.commands)
    }
}

/// Matched by position, and only when the two agree on how many columns there
/// are: the description came from a separate round trip, and a type put against
/// the wrong column is worse than no type at all.
fn apply_types(columns: &mut [Column], probed: &[ProbedColumn]) {
    if probed.len() != columns.len() {
        return;
    }

    for (column, described) in columns.iter_mut().zip(probed) {
        column.data_type = Some(described.type_name.clone());
    }
}

fn format_spatial_cells(result: &mut QueryResult) {
    let spatial = result
        .columns
        .iter()
        .map(|column| super::is_spatial_type(column.data_type.as_deref().unwrap_or_default()))
        .collect::<Vec<_>>();
    if !spatial.contains(&true) {
        return;
    }
    for row in &mut result.rows {
        format_spatial_row(row, &spatial);
    }
}

/// A value that is not hex EWKB is left alone, which is what lets rows already
/// rendered as they streamed in go through this a second time.
pub(super) fn format_spatial_row(row: &mut Row, spatial: &[bool]) {
    let wkt: Vec<(usize, String)> = (0..row.len())
        .filter(|&col| spatial.get(col) == Some(&true))
        .filter_map(|col| Some((col, render_spatial(row.get(col)?)?)))
        .collect();
    if !wkt.is_empty() {
        let edits: Vec<_> = wkt
            .iter()
            .map(|(col, wkt)| (*col, Some(wkt.as_str())))
            .collect();
        row.replace(&edits);
    }
}

/// Hex EWKB as WKT, or `None` for anything else -- WKT already, among others.
/// An SRID other than 4326, the one a map takes for degrees, leads it as
/// PostGIS's own `ST_AsEWKT` writes it, which Postgres reads back as the same
/// geometry: without it, an edit would write the value back with no SRID, and
/// the map would take projected numbers that happen to be small for degrees.
pub(super) fn render_spatial(value: &str) -> Option<String> {
    let bytes = hex::decode(value).ok()?;
    let (kind, srid) = ewkb_header(&bytes)?;
    let wkt = Ewkb(bytes).to_wkt_ndim(CoordDimensions::xyzm()).ok()?;
    let readable = readable_wkt(&wkt, dimension_tag(kind));
    Some(match srid.filter(|srid| ![0, 4326].contains(srid)) {
        Some(srid) => format!("SRID={srid};{readable}"),
        None => readable,
    })
}

/// An EWKB value's type word, flags and all, and its SRID if it has one.
fn ewkb_header(ewkb: &[u8]) -> Option<(u32, Option<u32>)> {
    let (&order, rest) = ewkb.split_first()?;
    let word = |at: usize| {
        let bytes: [u8; 4] = rest.get(at..at + 4)?.try_into().ok()?;
        Some(match order {
            0 => u32::from_be_bytes(bytes),
            _ => u32::from_le_bytes(bytes),
        })
    };
    let kind = word(0)?;
    let srid = match kind & 0x2000_0000 {
        0 => None,
        _ => Some(word(4)?),
    };
    Some((kind, srid))
}

/// What a value's third and fourth ordinates are, spelled as WKT and PostGIS's
/// own `ST_AsText` spell it after each type name. geozero writes the numbers
/// alone, so a Z and an M would read the same, and a WKT reader takes three
/// untagged numbers for an error.
fn dimension_tag(kind: u32) -> &'static str {
    match (kind & 0x8000_0000 != 0, kind & 0x4000_0000 != 0) {
        (true, true) => " ZM",
        (true, false) => " Z",
        (false, true) => " M",
        (false, false) => "",
    }
}

fn readable_wkt(wkt: &str, tag: &str) -> String {
    let mut readable = String::with_capacity(wkt.len() + 8);
    for character in wkt.chars() {
        if character == '('
            && readable
                .chars()
                .next_back()
                .is_some_and(char::is_alphabetic)
        {
            readable.push_str(tag);
            readable.push(' ');
        }
        readable.push(character);
        if character == ',' {
            readable.push(' ');
        }
    }
    readable
}

fn connect_error(error: &tokio_postgres::Error, server: &ServerConfig) -> DbError {
    // A refused connection is the most common failure by a wide margin, and the
    // driver's own wording buries the endpoint. Say what happened, and nothing
    // about what the user should do -- we cannot see their machine.
    if let Some(io) = io_source(error)
        && io.kind() == std::io::ErrorKind::ConnectionRefused
    {
        return DbError {
            message: format!(
                "Connection refused: nothing is listening on {}",
                server.endpoint()
            ),
            position: None,
        };
    }

    DbError {
        message: describe(error),
        position: None,
    }
}

fn query_error(error: &tokio_postgres::Error, sql: &str) -> DbError {
    // No answer from the server, only a broken connection: the statement may
    // have run.
    let transport = error.is_closed()
        || std::error::Error::source(error).is_some_and(|source| source.is::<std::io::Error>());
    if error.as_db_error().is_none() && transport {
        return super::lost_reply(&describe(error));
    }
    let position = error.as_db_error().and_then(|db| match db.position() {
        // Postgres reports a 1-based character position into the statement.
        Some(tokio_postgres::error::ErrorPosition::Original(p)) => {
            character_position_to_byte_offset(sql, *p)
        }
        _ => None,
    });

    DbError {
        message: describe(error),
        position,
    }
}

fn character_position_to_byte_offset(sql: &str, position: u32) -> Option<usize> {
    let character_index = position.checked_sub(1)? as usize;
    sql.char_indices()
        .map(|(byte_offset, _)| byte_offset)
        .chain(std::iter::once(sql.len()))
        .nth(character_index)
}

/// Prefer the server's own message. It is written for humans and already says
/// the useful part; the driver's wrapper text mostly repeats "db error".
fn describe(error: &tokio_postgres::Error) -> String {
    if let Some(db) = error.as_db_error() {
        let mut message = db.message().to_string();
        if let Some(detail) = db.detail() {
            message.push('\n');
            message.push_str(detail);
        }
        if let Some(hint) = db.hint() {
            message.push('\n');
            message.push_str(hint);
        }
        return message;
    }

    // The driver's own words for a transport failure name a category and stop:
    // "error performing TLS handshake". Which handshake problem is one link
    // further down the source chain, and without it a certificate issued for
    // another host and one signed by nobody we trust read identically.
    let message = error.to_string();
    match root_cause(error).filter(|cause| !message.contains(cause.as_str())) {
        Some(cause) => format!("{message}: {cause}"),
        None => message,
    }
}

/// The last link in an error's source chain, which is where the driver's
/// wrappers finally give way to what actually went wrong.
fn root_cause(error: &tokio_postgres::Error) -> Option<String> {
    let mut source = std::error::Error::source(error);
    let mut deepest = None;
    while let Some(current) = source {
        deepest = Some(current.to_string());
        source = current.source();
    }
    deepest
}

fn io_source(error: &tokio_postgres::Error) -> Option<&std::io::Error> {
    let mut source = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            return Some(io);
        }
        source = current.source();
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_probe_that_succeeded_is_not_asked_again_but_a_failed_one_is() {
        let cell = OnceLock::new();
        let asked = std::cell::Cell::new(0);
        let failing = || {
            asked.set(asked.get() + 1);
            Err(plain_error("down".into()))
        };
        assert!(cached_once(&cell, failing).is_err());
        let learn = || {
            asked.set(asked.get() + 1);
            Ok(true)
        };
        assert!(cached_once(&cell, learn).unwrap());
        assert!(cached_once(&cell, learn).unwrap());
        assert_eq!(asked.get(), 2);
    }

    use super::*;
    use crate::db::{
        ApplyOutcome, CancelToken, Drift, FetchedCell, ForeignKey, IndexKind, RelationKind,
        RoutineKind, SslMode, StepKind, result, rows,
    };

    fn config() -> ServerConfig {
        ServerConfig {
            host: "db.example.test".into(),
            port: Some(8432),
            database: "dbdelve_test".into(),
            user: "someone".into(),
            password: String::new(),
            password_command: None,
            sslmode: SslMode::default(),
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            statement_timeout: 0,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            ssh: None,
            schema: None,
            time_zone: None,
            properties: Properties::default(),
            read_only: false,
        }
    }

    /// `attgenerated` is new in PostgreSQL 12: named bare, a server before it
    /// refuses the query, the refusal is swallowed, and every result set there
    /// loses its edit target.
    #[test]
    fn every_catalog_query_a_result_set_or_table_open_runs_reads_attgenerated_through_the_row_as_json()
     {
        for (name, sql) in [
            ("EDIT_COLUMNS_SQL", EDIT_COLUMNS_SQL),
            ("STRUCTURE_COLUMNS_SQL", STRUCTURE_COLUMNS_SQL),
        ] {
            assert!(
                !sql.contains("attribute.attgenerated"),
                "{name} reads attgenerated on the attribute alias directly"
            );
        }
        assert!(
            EDIT_COLUMNS_SQL.contains("to_jsonb(attribute) ->> 'attgenerated'"),
            "EDIT_COLUMNS_SQL does not read attgenerated through the row as JSON"
        );
    }

    /// The server the `live_` tests talk to, from the standard `PG*` variables.
    fn live_config() -> ServerConfig {
        ServerConfig {
            host: std::env::var("PGHOST").expect("PGHOST is required"),
            port: std::env::var("PGPORT")
                .ok()
                .map(|port| port.parse().expect("PGPORT must be a number")),
            database: std::env::var("PGDATABASE").expect("PGDATABASE is required"),
            user: std::env::var("PGUSER").expect("PGUSER is required"),
            password: std::env::var("PGPASSWORD").unwrap_or_default(),
            // The compose database speaks no TLS, and these tests are the one
            // place a plaintext connection is the point.
            password_command: None,
            sslmode: SslMode::Disable,
            root_certificate: None,
            client_certificate: None,
            client_key: None,
            statement_timeout: 0,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            ssh: None,
            schema: None,
            time_zone: None,
            properties: Properties::default(),
            read_only: false,
        }
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_editor_runs_while_the_initial_catalog_holds_its_session() {
        let editor = Connection::open(&live_config()).unwrap();
        let primary = crate::db::Connection::Postgres(editor.clone());
        let crate::db::Connection::Postgres(reader) = primary.initial_catalog_reader().unwrap()
        else {
            unreachable!()
        };
        reader.catalog().unwrap();
        let _held = reader.client.lock().unwrap();
        assert!(editor.client.try_lock().is_ok());
        assert_eq!(cell(&editor, "SELECT 620").as_deref(), Some("620"));
    }

    /// A counter the script bumps, so a session that ran it twice reads 2.
    const STARTUP_COUNT: &str = "SELECT current_setting('dbdelve.n', true)";

    fn startup_script() -> Vec<String> {
        vec![
            "SELECT set_config('dbdelve.n', \
             (COALESCE(NULLIF(current_setting('dbdelve.n', true), ''), '0')::int + 1)::text, false)"
                .into(),
            "SET search_path TO pg_catalog".into(),
        ]
    }

    fn cell(connection: &Connection, sql: &str) -> Option<String> {
        let result = connection
            .query(sql, Fetch::default())
            .expect("the statement runs");
        result.rows[0].get(0).map(str::to_string)
    }

    #[test]
    fn a_bound_run_with_no_schema_puts_back_the_search_path_the_script_left() {
        assert!(put_back_search_path_sql("pg_catalog").contains("E'pg_catalog' AS path"));
        // Neither character may end the `E''` literal early.
        assert!(
            put_back_search_path_sql(r#""it's", "a\b""#).contains(r#"E'"it''s", "a\\b"' AS path"#)
        );
        // Guarded as a schema switch is: nothing is set inside a transaction
        // block, where only a path already in place answers.
        assert!(put_back_search_path_sql("x").contains("WHERE outside OR"));
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_startup_script_holds_on_every_user_session() {
        let scripted = Connection::open(&live_config())
            .and_then(|connection| connection.with_startup(startup_script()))
            .expect("the script runs");
        assert_eq!(cell(&scripted, STARTUP_COUNT).as_deref(), Some("1"));
        let beside = scripted.alongside().expect("a session beside it opens");
        assert_eq!(cell(&beside, STARTUP_COUNT).as_deref(), Some("1"));
        assert_eq!(
            cell(&beside, "SHOW search_path").as_deref(),
            Some("pg_catalog")
        );
        let database = scripted.current_database().to_string();
        let other = scripted.on_database(&database).expect("a session opens");
        assert_eq!(cell(&other, STARTUP_COUNT).as_deref(), Some("1"));
        // A bound tab that picks no schema keeps the script's `search_path`; one
        // that picks a schema overrides it, and the next no-schema run is back.
        let bound = |connection: &Connection, schema: Option<&str>| {
            let result = connection
                .query_bound(schema, "SHOW search_path", Fetch::default())
                .expect("the bound run works");
            result.rows[0].get(0).map(str::to_string)
        };
        assert_eq!(bound(&other, None).as_deref(), Some("pg_catalog"));
        assert_eq!(
            bound(&other, Some("public")).as_deref(),
            Some("\"public\", \"$user\", public")
        );
        assert_eq!(bound(&other, None).as_deref(), Some("pg_catalog"));
        assert_eq!(cell(&other, STARTUP_COUNT).as_deref(), Some("1"));
        let unscripted = Connection::open(&live_config())
            .and_then(|connection| connection.on_database(&database))
            .expect("a session opens");
        assert_eq!(
            bound(&unscripted, None).as_deref(),
            Some("\"$user\", public")
        );
        let side = scripted
            .aside(Duration::from_secs(10), |side| {
                Some(cell(side, STARTUP_COUNT))
            })
            .expect("the side session opens");
        assert_eq!(side.as_deref(), Some("1"));
        let sizes = Connection::connect(
            &scripted.server(),
            scripted.route.clone(),
            &scripted.startup,
            false,
        )
        .expect("a session opens");
        assert_eq!(cell(&sizes, STARTUP_COUNT).as_deref(), Some("1"));
        // A reused session is not replayed again.
        assert_eq!(cell(&scripted, STARTUP_COUNT).as_deref(), Some("1"));

        // The schema is picked first, so the script's own `search_path` wins.
        let picked = ServerConfig {
            schema: Some("public".into()),
            ..live_config()
        };
        let scripted = Connection::open(&picked)
            .and_then(|connection| connection.with_startup(startup_script()))
            .expect("the script runs");
        assert_eq!(
            cell(&scripted, "SHOW search_path").as_deref(),
            Some("pg_catalog")
        );
        let beside = scripted.alongside().expect("a session beside it opens");
        assert_eq!(
            cell(&beside, "SHOW search_path").as_deref(),
            Some("pg_catalog")
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_time_zone_reaches_every_session() {
        let paris = ServerConfig {
            time_zone: Some("Europe/Paris".into()),
            ..live_config()
        };
        let main = Connection::open(&paris).expect("the connection opens");
        let zone = |connection: &Connection| cell(connection, "SHOW timezone");
        assert_eq!(zone(&main).as_deref(), Some("Europe/Paris"));
        let beside = main.alongside().expect("a session beside it opens");
        assert_eq!(zone(&beside).as_deref(), Some("Europe/Paris"));
        let database = main.current_database().to_string();
        let other = main.on_database(&database).expect("a session opens");
        assert_eq!(zone(&other).as_deref(), Some("Europe/Paris"));
        let side = main
            .aside(Duration::from_secs(10), |side| Some(zone(side)))
            .expect("the side session opens");
        assert_eq!(side.as_deref(), Some("Europe/Paris"));

        // Set before the script, so the script's own zone wins.
        let scripted = Connection::open(&paris)
            .and_then(|connection| connection.with_startup(vec!["SET TIME ZONE 'UTC'".into()]))
            .expect("the script runs");
        assert_eq!(zone(&scripted).as_deref(), Some("UTC"));
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_driver_properties_reach_the_server() {
        let config = ServerConfig {
            properties: Properties {
                application_name: Some("o'brien app".to_string()),
                connect_timeout: Some(5),
            },
            ..live_config()
        };
        let main = Connection::open(&config).expect("the connection opens");
        assert_eq!(
            cell(&main, "SHOW application_name").as_deref(),
            Some("o'brien app")
        );
        let beside = main.alongside().expect("a session beside it opens");
        assert_eq!(
            cell(&beside, "SHOW application_name").as_deref(),
            Some("o'brien app")
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_keep_alive_ping_answers_and_never_waits_on_a_busy_session() {
        let connection = Connection::open(&live_config()).expect("the connection opens");
        assert!(connection.ping(&|| true).is_ok(), "an idle session answers");

        // A statement holds the client for as long as it runs; the round
        // skips that session rather than queue behind it.
        let busy = connection.client.lock().expect("nothing else holds it");
        let started = Instant::now();
        assert!(
            connection.ping(&|| true).is_ok(),
            "a busy session is skipped"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "and the skip does not wait"
        );
        drop(busy);

        let pid = cell(&connection, "SELECT pg_backend_pid()").expect("the pid is read");
        Connection::open(&live_config())
            .expect("a second connection opens")
            .query(
                &format!("SELECT pg_terminate_backend({pid})"),
                Fetch::default(),
            )
            .expect("the terminate runs");
        assert!(
            connection.ping(&|| false).is_ok(),
            "a session a transaction was opened on since is sent nothing"
        );
        assert!(
            connection.ping(&|| true).is_err(),
            "a terminated session is lost"
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_script_cannot_lift_the_side_sessions_bound() {
        let scripted = Connection::open(&live_config())
            .and_then(|connection| {
                connection.with_startup(vec!["SET statement_timeout = 0".into()])
            })
            .expect("the script runs");
        assert_eq!(
            cell(&scripted, "SHOW statement_timeout").as_deref(),
            Some("0")
        );
        let side = scripted
            .aside(Duration::from_secs(10), |side| {
                Some(cell(side, "SHOW statement_timeout"))
            })
            .expect("the side session opens");
        assert_eq!(side.as_deref(), Some("2s"));
    }

    #[test]
    fn a_composed_sequence_quotes_names_whatever_they_hold() {
        let parts = SequenceParts {
            data_type: "bigint",
            increment: "2",
            minimum: "1",
            maximum: "1000",
            start: "5",
            cache: "10",
            cycle: true,
        };
        assert_eq!(
            compose_sequence("we \"ird\"", "t\u{ef}cket no", &parts),
            "CREATE SEQUENCE \"we \"\"ird\"\"\".\"t\u{ef}cket no\" AS bigint INCREMENT BY 2 \
             MINVALUE 1 MAXVALUE 1000 START WITH 5 CACHE 10 CYCLE;"
        );
        let parts = SequenceParts {
            cycle: false,
            ..parts
        };
        assert!(compose_sequence("s", "n", &parts).ends_with(" NO CYCLE;"));
    }

    #[test]
    fn a_sequence_value_is_checked_against_the_bounds_read_with_it() {
        assert!(!outside_bounds("5", "1", "10"));
        assert!(!outside_bounds("-5", "-9223372036854775808", "-1"));
        assert!(outside_bounds("50", "1", "10"));
        assert!(outside_bounds("0", "1", "10"));
        assert!(!outside_bounds("not a number", "1", "10"));
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_composed_sequence_recreates_it() {
        const SCHEMA: &str = "dbdelve_sequence_probe";
        // A double quote, a space and letters outside ASCII.
        const NAME: &str = "t\"\u{ef}cket no";
        let quoted = Engine::Postgres.quote_identifier(NAME);
        let connection = Connection::open(&live_config()).expect("connection should open");
        let clean = |connection: &Connection| {
            connection
                .query(
                    &format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
                    Fetch::default(),
                )
                .expect("the probe schema should drop");
        };
        // The columns `compose_sequence` writes, as they stand on the server.
        let row = |connection: &Connection| {
            let result = connection
                .internal_query(&structure_sql(SEQUENCE_PARTS_SQL, SCHEMA, NAME))
                .expect("the sequence row is read");
            result.rows
        };
        clean(&connection);
        connection
            .query(
                &format!(
                    "CREATE SCHEMA {SCHEMA}; \
                     CREATE SEQUENCE {SCHEMA}.{quoted} AS integer INCREMENT 3 START 7"
                ),
                Fetch::default(),
            )
            .expect("the probe sequence should be created");
        let before = row(&connection);
        let ddl = connection
            .sequence_ddl(SCHEMA, NAME)
            .expect("the definition is read");
        connection
            .query(
                &format!("DROP SEQUENCE {SCHEMA}.{quoted}"),
                Fetch::default(),
            )
            .expect("the probe sequence should drop");
        let recreated = connection.query(&ddl, Fetch::default());
        let after = row(&connection);
        clean(&connection);
        recreated.expect(&ddl);
        assert_eq!(before.len(), 1, "the probe sequence exists");
        assert_eq!(after, before, "{ddl}");
    }

    /// The compose database as the bastion sees it, by service name and the
    /// port inside the network.
    fn live_tunnelled(alias: &str) -> ServerConfig {
        ServerConfig {
            host: "postgres".into(),
            port: Some(5432),
            ssm: None,
            ssh: crate::db::ssh::live_bastion(alias),
            ..live_config()
        }
    }

    /// The compose database's Unix socket, in the directory the bastions
    /// share with it, opened on the SSH host as `run_as`.
    fn live_socket(alias: &str, run_as: Option<&str>) -> ServerConfig {
        let mut ssh = crate::db::ssh::live_bastion(alias);
        if let Some(ssh) = &mut ssh {
            ssh.run_as = run_as.map(str::to_string);
        }
        ServerConfig {
            host: "/var/run/postgresql".into(),
            port: Some(5432),
            sslmode: SslMode::Prefer,
            ssm: None,
            ssh,
            ..live_config()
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

    #[test]
    fn only_a_users_type_named_as_the_boolean_is_quoted() {
        for (schema, name, shown) in [
            ("pg_catalog", "bool", "bool"),
            ("public", "Boolean", "\"Boolean\""),
            ("blob_store", "bool", "\"bool\""),
            ("public", "mood", "mood"),
        ] {
            let named = result_type_name(schema, name);
            assert_eq!(named, shown);
            assert!(!Engine::Postgres.is_binary_type(&named));
        }
    }

    fn probed(columns: &[(&str, Option<u32>, Option<i16>)]) -> Vec<ProbedColumn> {
        columns
            .iter()
            .map(|(type_name, table, attribute)| ProbedColumn {
                type_name: (*type_name).to_string(),
                table: *table,
                attribute: *attribute,
            })
            .collect()
    }

    fn keyed(columns: &[(i16, &str, bool)]) -> KeyedTable {
        KeyedTable {
            schema: "public".into(),
            table: "accounts".into(),
            columns: columns
                .iter()
                .map(|(attribute, name, _)| TableColumn {
                    attribute: *attribute,
                    name: (*name).to_string(),
                    type_name: "text".into(),
                    generated: false,
                })
                .collect(),
            key: columns
                .iter()
                .filter(|(_, _, in_key)| *in_key)
                .map(|(attribute, _, _)| *attribute)
                .collect(),
            floats_round_trip: true,
        }
    }

    #[test]
    fn connection_string_quotes_values() {
        let config = config();
        assert_eq!(
            connection_string(&config),
            "host='db.example.test' dbname='dbdelve_test' user='someone' port=8432 \
             sslmode=prefer connect_timeout=10"
        );
    }

    #[test]
    fn stored_driver_properties_reach_the_connection_string() {
        let config = ServerConfig {
            properties: Properties {
                application_name: Some("o'brien app".to_string()),
                connect_timeout: Some(5),
            },
            ..config()
        };
        let string = connection_string(&config);
        assert!(
            string.contains(&format!("application_name={}", quote("o'brien app"))),
            "{string}"
        );
        assert!(string.contains("connect_timeout=5"), "{string}");
        assert!(!string.contains("connect_timeout=10"), "{string}");
        assert_eq!(string.matches("connect_timeout=").count(), 1, "{string}");
        // The hold's channel is the `options` parameter, and no property rides it.
        assert!(!string.contains("options="), "{string}");
    }

    #[test]
    fn no_driver_property_leaves_the_connection_string_as_it_was() {
        let config = ServerConfig {
            properties: Properties::default(),
            ..config()
        };
        assert_eq!(
            connection_string(&config),
            "host='db.example.test' dbname='dbdelve_test' user='someone' port=8432 \
             sslmode=prefer connect_timeout=10"
        );
    }

    #[test]
    fn statement_timeout_rides_in_as_a_startup_option_in_milliseconds() {
        let config = ServerConfig {
            statement_timeout: 30,
            ..config()
        };
        assert!(
            connection_string(&config).contains("options='-c statement_timeout=30000'"),
            "{}",
            connection_string(&config)
        );
    }

    #[test]
    fn a_session_is_refused_when_its_startup_options_did_not_take() {
        let asked = |read_only, statement_timeout| ServerConfig {
            read_only,
            statement_timeout,
            ..config()
        };
        let held = asked(true, 30);
        assert!(startup_options_held(&held, Some("on"), Some("30000")));
        // Dropped on the way, the server's own defaults answer instead.
        assert!(!startup_options_held(&held, Some("off"), Some("30000")));
        assert!(!startup_options_held(&held, Some("on"), Some("0")));
        assert!(!startup_options_held(&held, None, None));
        // What was not asked for is the server's to set.
        assert!(startup_options_held(
            &asked(false, 30),
            Some("off"),
            Some("30000")
        ));
        assert!(startup_options_held(
            &asked(true, 0),
            Some("on"),
            Some("5000")
        ));
        assert!(startup_options_held(&asked(false, 0), None, None));
    }

    #[test]
    fn a_read_only_hold_rides_in_the_startup_options() {
        let held = |statement_timeout| {
            connection_string(&ServerConfig {
                statement_timeout,
                read_only: true,
                ..config()
            })
        };
        let string = held(30);
        assert!(
            string.contains(
                "options='-c statement_timeout=30000 -c default_transaction_read_only=on'"
            ),
            "{string}"
        );
        assert_eq!(string.matches("options=").count(), 1, "{string}");
        let string = held(0);
        assert!(
            string.contains("options='-c default_transaction_read_only=on'"),
            "{string}"
        );
        let string = connection_string(&ServerConfig {
            statement_timeout: 30,
            ..config()
        });
        assert!(
            !string.contains("default_transaction_read_only"),
            "{string}"
        );
        assert!(
            !connection_string(&config()).contains("default_transaction_read_only"),
            "an unheld config sends no hold"
        );
    }

    #[test]
    fn an_active_schema_is_never_a_startup_option_a_pooler_would_refuse() {
        let schema = Some("Sales".to_string());
        let string = connection_string(&ServerConfig {
            schema: schema.clone(),
            ..config()
        });
        assert!(!string.contains("options="), "{string}");
        let string = connection_string(&ServerConfig {
            schema,
            statement_timeout: 30,
            ..config()
        });
        assert!(
            string.contains(&format!("options={}", quote("-c statement_timeout=30000"))),
            "{string}"
        );
    }

    #[test]
    fn the_active_schema_is_quoted_then_escaped_into_the_literal() {
        assert!(set_search_path_sql(Some("Sales")).contains(r#"E'"Sales"'"#));
        assert!(
            set_search_path_sql(Some(r#"it's "odd" \here"#))
                .contains(r#"E'"it''s ""odd"" \\here"'"#)
        );
    }

    #[test]
    fn no_schema_puts_back_the_default_path_under_the_same_transaction_rule() {
        let sql = set_search_path_sql(None);
        assert!(
            sql.contains("concat_ws(', ', NULL, NULLIF(reset_val, ''))"),
            "{sql}"
        );
        assert!(sql.contains("WHERE outside OR"), "{sql}");
    }

    /// Run again in a child process, `PGSERVICEFILE` set before it starts, as
    /// the live service test below is. No server: the port is closed.
    #[cfg(unix)]
    #[test]
    fn a_failed_open_forgets_the_output_cached_under_its_services_username() {
        const CHILD: &str = "DBDELVE_PGSERVICE_FORGET_CHILD";
        let name = "db::postgres::tests::a_failed_open_forgets_the_output_cached_under_its_services_username";
        let Some(directory) = std::env::var_os(CHILD) else {
            let directory = std::env::temp_dir()
                .join(format!("dbdelve-pgservice-forget-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir_all(&directory).unwrap();
            let closed = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let file = directory.join("pg_service.conf");
            std::fs::write(
                &file,
                format!("[svc]\nhost=127.0.0.1\nport={closed}\nuser=svcuser\nsslmode=disable\n"),
            )
            .unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([name, "--exact", "--nocapture"])
                .env(CHILD, &directory)
                .env("PGSERVICEFILE", file);
            for variable in ["PGHOST", "PGPORT", "PGUSER", "PGDATABASE", "PGPASSWORD"] {
                child.env_remove(variable);
            }
            let status = child.status().unwrap();
            let _ = std::fs::remove_dir_all(&directory);
            assert!(status.success());
            return;
        };

        let runs = std::path::Path::new(&directory).join("runs");
        let config = crate::db::ConnectionConfig::Postgres(PostgresConfig {
            service: Some("svc".into()),
            server: ServerConfig {
                password_command: Some(crate::db::PasswordCommand {
                    command: format!("printf %s %USERNAME% >> {}; printf token", runs.display()),
                    expires: 60,
                }),
                ..ServerConfig::default()
            },
        });
        for _ in 0..2 {
            assert!(crate::db::Connection::open(config.clone()).is_err());
        }
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "svcusersvcuser");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_roles_grants_and_reach_read_what_the_server_holds() {
        let plain = Connection::open(&live_config()).expect("connection should open");
        let reset = "DROP SCHEMA IF EXISTS dbdelve_roles_probe CASCADE; \
                     DROP ROLE IF EXISTS dbdelve_probe_ana; \
                     DROP ROLE IF EXISTS dbdelve_probe_new; \
                     DROP ROLE IF EXISTS dbdelve_probe_team";
        plain
            .query(reset, Fetch::default())
            .expect("an earlier run's roles should drop");
        plain
            .query(
                "CREATE SCHEMA dbdelve_roles_probe; \
                 CREATE TABLE dbdelve_roles_probe.orders (id int); \
                 CREATE ROLE dbdelve_probe_team NOLOGIN; \
                 CREATE ROLE dbdelve_probe_ana LOGIN CONNECTION LIMIT 5 \
                     VALID UNTIL '2000-01-01' IN ROLE dbdelve_probe_team; \
                 GRANT SELECT ON dbdelve_roles_probe.orders TO dbdelve_probe_team; \
                 GRANT INSERT ON dbdelve_roles_probe.orders TO PUBLIC; \
                 GRANT USAGE ON SCHEMA dbdelve_roles_probe TO dbdelve_probe_team",
                Fetch::default(),
            )
            .expect("the probe roles should be created");

        let roles = plain.roles().expect("roles should read");
        let grants = plain
            .object_grants("dbdelve_roles_probe", "orders")
            .expect("grants should read");
        let reach = plain
            .role_reach("dbdelve_probe_ana")
            .expect("reach should read");
        let held = plain
            .role_grants("dbdelve_probe_ana")
            .expect("a role's grants should read");
        let reports = plain.role_reports(&roles).expect("reports should read");

        // What the Users and roles tab writes, as the server takes it.
        use super::super::roles::{
            NewRole, RoleEdit, create_role, edit_role, reset_password, set_login,
        };
        let created = create_role(&NewRole {
            name: "dbdelve_probe_new".into(),
            login: true,
            password: Some("first".into()),
            connection_limit: Some(2),
            password_expires: Some("2030-01-01".into()),
            member_of: vec!["dbdelve_probe_team".into()],
        });
        // Each through the gate the tab passes it through, as it would run.
        let gated = |sql: &str| {
            assert!(
                crate::sql::is_generated_role_change(Engine::Postgres, sql),
                "the gate refuses {sql}"
            );
        };
        gated(&created);
        plain
            .query(&created, Fetch::default())
            .expect("the role should be created");
        let made = plain.roles().expect("roles should read");
        let before = made
            .role("dbdelve_probe_new")
            .expect("it is listed")
            .clone();
        let edited = edit_role(
            &before,
            &RoleEdit {
                name: before.name.clone(),
                connection_limit: Some(3),
                password_expires: None,
            },
        )
        .expect("something changed");
        for statement in [
            edited,
            reset_password("dbdelve_probe_new", "second"),
            set_login("dbdelve_probe_new", false),
        ] {
            gated(&statement);
            plain
                .query(&statement, Fetch::default())
                .expect("the change should run");
        }
        let after = plain.roles().expect("roles should read");

        plain
            .query(reset, Fetch::default())
            .expect("the probe roles should drop");

        assert_eq!(before.connection_limit, Some(2));
        assert_eq!(made.member_of("dbdelve_probe_new"), ["dbdelve_probe_team"]);
        let changed = after.role("dbdelve_probe_new").expect("it is listed");
        assert_eq!(changed.connection_limit, Some(3));
        assert_eq!(changed.password_expires, None);
        assert!(
            changed.deactivated(),
            "a login turned off keeps its password"
        );

        let ana = roles.role("dbdelve_probe_ana").expect("ana is listed");
        assert!(ana.login && ana.expired);
        assert_eq!(ana.connection_limit, Some(5));
        assert_eq!(ana.password_expires.as_deref(), Some("2000-01-01"));
        assert_eq!(roles.member_of("dbdelve_probe_ana"), ["dbdelve_probe_team"]);
        assert!(!roles.roles.iter().any(|role| role.name.starts_with("pg_")));

        // Seven before Postgres 17, which adds MAINTAIN.
        assert!(grants.privileges.len() >= 7);
        let held_by = |grantee: Option<&str>| -> Vec<&str> {
            (grants.grants.iter())
                .filter(|grant| grant.grantee.as_deref() == grantee)
                .map(|grant| grant.privilege.as_str())
                .collect()
        };
        assert_eq!(held_by(Some("dbdelve_probe_team")), ["SELECT"]);
        assert_eq!(held_by(None), ["INSERT"]);
        assert!(!held_by(Some(grants.owner.as_str())).is_empty());

        // SELECT through the team; INSERT through PUBLIC, which every role
        // holds.
        let probe: Vec<_> = (reach.entries.iter())
            .filter(|entry| entry.schema == "dbdelve_roles_probe")
            .map(|entry| {
                (
                    entry.privilege.as_str(),
                    entry.relations,
                    entry.through.clone(),
                )
            })
            .collect();
        assert_eq!(
            probe,
            [
                ("INSERT", 1, vec!["PUBLIC".to_string()]),
                ("SELECT", 1, vec!["dbdelve_probe_team".to_string()]),
            ]
        );
        let held: Vec<_> = (held.held.iter())
            .filter(|grant| grant.schema == "dbdelve_roles_probe")
            .map(|grant| (grant.privilege.as_str(), grant.through.as_deref()))
            .collect();
        assert_eq!(
            held,
            [
                ("INSERT", Some("PUBLIC")),
                ("SELECT", Some("dbdelve_probe_team"))
            ]
        );

        assert!(reports.expired.contains(&"dbdelve_probe_ana".to_string()));
        assert!(
            (reports.public_grants.as_ref())
                .is_some_and(|grants| grants.contains(&"dbdelve_roles_probe.orders".to_string()))
        );
        assert_eq!(reports.idle, None, "Postgres records no logins");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_sequence_is_listed_in_its_own_kind() {
        let plain = Connection::open(&live_config()).expect("connection should open");
        plain
            .query(
                "DROP SCHEMA IF EXISTS dbdelve_sequence_probe CASCADE",
                Fetch::default(),
            )
            .expect("an earlier run's schema should drop");
        plain
            .query(
                "CREATE SCHEMA dbdelve_sequence_probe; \
                 CREATE SEQUENCE dbdelve_sequence_probe.ticket",
                Fetch::default(),
            )
            .expect("the probe sequence should be created");

        let second = super::super::Connection::Postgres(plain)
            .routines(&crate::db::Shown::everything())
            .expect("the second half should read");
        let listed: Vec<_> = second
            .schemas
            .iter()
            .filter(|schema| schema.name == "dbdelve_sequence_probe")
            .map(|schema| schema.sequences.clone())
            .collect();

        let plain = Connection::open(&live_config()).expect("connection should open");
        plain
            .query(
                "DROP SCHEMA dbdelve_sequence_probe CASCADE",
                Fetch::default(),
            )
            .expect("the probe schema should drop");
        assert_eq!(listed, vec![vec!["ticket".to_string()]]);
    }

    /// Run again in a child process, for the same reason as the password file
    /// test below: `PGSERVICEFILE` has to be set before it starts, and the file
    /// holds the live password.
    #[cfg(unix)]
    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_profile_naming_a_service_connects_where_the_file_says() {
        use std::os::unix::fs::DirBuilderExt as _;

        const CHILD: &str = "DBDELVE_PGSERVICE_CHILD";
        let name =
            "db::postgres::tests::live_a_profile_naming_a_service_connects_where_the_file_says";
        if std::env::var_os(CHILD).is_none() {
            let directory =
                std::env::temp_dir().join(format!("dbdelve-pgservice-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .expect("the private directory should create");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact", "--include-ignored", "--nocapture"])
                .env(CHILD, "1")
                .env("PGSERVICEFILE", directory.join("pg_service.conf"))
                .status()
                .expect("the child test should run");
            let _ = std::fs::remove_dir_all(&directory);
            assert!(status.success());
            return;
        }

        let config = live_config();
        let file = std::env::var_os("PGSERVICEFILE").unwrap();
        std::fs::write(
            &file,
            format!(
                "[unrelated]\nhost=nowhere.invalid\n\n[harness]\nhost={}\nport={}\n\
                 dbname={}\nuser={}\npassword={}\nsslmode={}\n",
                config.host,
                config.port.unwrap_or(DEFAULT_PORT),
                config.database,
                config.user,
                config.password,
                config.sslmode.as_str(),
            ),
        )
        .expect("the service file should write");

        let named = |service: &str| {
            crate::db::ConnectionConfig::Postgres(PostgresConfig {
                service: Some(service.into()),
                ..PostgresConfig::default()
            })
        };
        let opened = crate::db::Connection::open(named("harness"))
            .expect("the service should say where to connect");
        assert_eq!(opened.spelled_database(), Some(config.database.as_str()));
        let failure = crate::db::Connection::open(named("absent"))
            .err()
            .expect("an unknown service should fail")
            .message;
        assert!(failure.contains("absent"), "{failure}");
    }

    /// Run again in a child process, `PGPASSFILE` set before it starts: a
    /// `set_var` here would race every other test thread reading the
    /// environment. The file sits in a directory only this user can enter,
    /// since it holds the live password.
    #[cfg(unix)]
    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_blank_password_signs_in_from_the_password_file() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

        const CHILD: &str = "DBDELVE_PGPASS_CHILD";
        let name = "db::postgres::tests::live_a_blank_password_signs_in_from_the_password_file";
        if std::env::var_os(CHILD).is_none() {
            let directory =
                std::env::temp_dir().join(format!("dbdelve-pgpass-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .expect("the private directory should create");
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact", "--include-ignored", "--nocapture"])
                .env(CHILD, "1")
                .env("PGPASSFILE", directory.join("pgpass"))
                .status()
                .expect("the child test should run");
            let _ = std::fs::remove_dir_all(&directory);
            assert!(status.success());
            return;
        }

        let config = live_config();
        let file = std::path::PathBuf::from(std::env::var_os("PGPASSFILE").unwrap());
        let field = |value: &str| value.replace('\\', r"\\").replace(':', r"\:");
        let write = |password: &str, mode: u32| {
            let line = format!(
                "# rotated nightly\n{}:{}:*:{}:{}\n",
                field(&config.host),
                config.port.unwrap_or(DEFAULT_PORT),
                field(&config.user),
                field(password)
            );
            std::fs::write(&file, line).expect("the password file should write");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode))
                .expect("the password file should chmod");
        };
        let blank = ServerConfig {
            password: String::new(),
            ..config.clone()
        };
        let failure = || {
            Connection::open(&blank)
                .err()
                .expect("the connection should fail")
                .message
        };

        write(&config.password, 0o600);
        Connection::open(&blank).expect("the file's password should sign in");

        write("rotated-away", 0o600);
        let rejected = failure();
        assert!(
            rejected.ends_with(&format!("The password came from {}.", file.display())),
            "{rejected}"
        );

        write("never-read", 0o644);
        let skipped = failure();
        assert!(skipped.contains("is readable by other users"), "{skipped}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_password_command_signs_in_in_place_of_the_typed_password() {
        let config = live_config();
        let printing = |password: &str| ServerConfig {
            password: String::new(),
            password_command: Some(crate::db::PasswordCommand {
                command: format!("printf %s '{}'", password.replace('\'', r"'\''")),
                expires: 0,
            }),
            ..config.clone()
        };
        let connection = Connection::open(&printing(&config.password))
            .expect("the command's password should sign in");
        connection
            .alongside()
            .expect("a second session should sign in with it too");
        assert!(Connection::open(&printing("not-the-password")).is_err());
    }

    /// The Generic File Access functions are pinned by shape against the
    /// server's own catalog, so one a later release adds fails here by name
    /// rather than reading a file for an agent unasked.
    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_every_file_access_function_is_on_the_egress_list() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let found = connection
            .internal_query(
                "SELECT DISTINCT p.proname FROM pg_catalog.pg_proc p \
                 JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = 'pg_catalog' \
                 AND p.proname ~ '^pg_(read_file|read_binary_file|stat_file|ls_)' \
                 ORDER BY 1",
            )
            .expect("the catalog should answer");
        let listed = Engine::Postgres.spec().sql.egress_functions;
        let names: Vec<&str> = found.rows.iter().filter_map(|row| row.get(0)).collect();
        assert!(
            names.contains(&"pg_read_file"),
            "the catalog answered {names:?}"
        );
        for name in names {
            assert!(
                listed.contains(&name),
                "{name} is on the server and not on egress_functions"
            );
        }
    }

    /// Volatile names on the built-in list that change nothing, added by hand:
    /// they are volatile in `pg_proc` only because they read the clock, the
    /// random source or the sequence a session already holds, or the size of
    /// a relation. A name another run finds volatile either leaves the list or
    /// joins this one with a reason.
    const HARMLESS_VOLATILE: &[&str] = &[
        "random",
        "random_normal",
        "clock_timestamp",
        "timeofday",
        "gen_random_uuid",
        "uuidv4",
        "uuidv7",
        "currval",
        "lastval",
        "pg_database_size",
        "pg_relation_size",
        "pg_total_relation_size",
        "pg_table_size",
        "pg_indexes_size",
        "pg_tablespace_size",
        "pg_is_in_recovery",
    ];

    /// The built-in list is pinned against the server's own catalog: a listed
    /// name the server has must be no volatile function, which is how a
    /// function that writes shows itself. A name the server lacks must be
    /// grammar, or dated after this server's release on
    /// `POSTGRES_BUILTIN_SINCE`, because a user function could take it; the
    /// agent gate counts it as listed only from that release on.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_every_listed_built_in_changes_nothing() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let names = |sql: &str| -> std::collections::HashSet<String> {
            connection
                .internal_query(sql)
                .expect("the catalog should answer")
                .rows
                .iter()
                .filter_map(|row| row.get(0).map(str::to_owned))
                .collect()
        };
        let catalog = names(
            "SELECT DISTINCT proname::text FROM pg_catalog.pg_proc \
             WHERE pronamespace = 'pg_catalog'::regnamespace",
        );
        let volatile = names(
            "SELECT DISTINCT proname::text FROM pg_catalog.pg_proc \
             WHERE pronamespace = 'pg_catalog'::regnamespace AND provolatile = 'v'",
        );
        // Only the kinds no function can be called by unqualified.
        let keywords =
            names("SELECT word FROM pg_catalog.pg_get_keywords() WHERE catcode IN ('C', 'R')");
        let version: u32 = names("SELECT current_setting('server_version_num')")
            .into_iter()
            .next()
            .and_then(|number| number.parse().ok())
            .expect("the server reports its version");
        assert!(
            catalog.contains("lower"),
            "the catalog answered {} names",
            catalog.len()
        );
        for name in Engine::Postgres
            .spec()
            .sql
            .builtin_functions
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            if catalog.contains(name) {
                assert!(
                    !volatile.contains(name) || HARMLESS_VOLATILE.contains(&name),
                    "{name} is on the built-in list and has a volatile overload"
                );
            } else {
                let dated_later = crate::db::POSTGRES_BUILTIN_SINCE.lines().any(|line| {
                    line.split_once(' ').is_some_and(|(dated, since)| {
                        dated == name && since.parse::<u32>().is_ok_and(|since| since > version)
                    })
                });
                assert!(
                    dated_later
                        || keywords.contains(name)
                        || crate::db::spec::GRAMMAR_FUNCTIONS.contains(&name),
                    "{name} is on the built-in list, in no catalog of this server, \
                     and not dated after it"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_an_active_schema_leads_every_session_and_moves_the_open_ones() {
        let shown = |connection: &Connection| {
            connection
                .internal_query("SHOW search_path")
                .expect("search_path should show")
                .rows[0]
                .get(0)
                .map(|path| path.replace(", ", ","))
        };
        let connection = Connection::open(&ServerConfig {
            schema: Some(r#"odd "schema" \here"#.into()),
            ..live_config()
        })
        .expect("connection should open");
        assert_eq!(
            shown(&connection).as_deref(),
            Some(r#""odd ""schema"" \here","$user",public"#)
        );

        // Recorded out of the order they apply in: the last recorded wins.
        connection.set_schema(Some("first"));
        connection.set_schema(Some("Other"));
        connection.apply_schema().expect("the schema should set");
        connection.apply_schema().expect("the schema should set");
        assert_eq!(
            shown(&connection).as_deref(),
            Some(r#""Other","$user",public"#)
        );
        let fresh = connection
            .alongside()
            .expect("a second session should open");
        assert_eq!(shown(&fresh).as_deref(), Some(r#""Other","$user",public"#));
        connection.set_schema(Some("Third"));
        let later = fresh.alongside().expect("a third session should open");
        assert_eq!(shown(&later).as_deref(), Some(r#""Third","$user",public"#));

        connection
            .query("BEGIN", Fetch::default())
            .expect("the transaction should open");
        assert!(connection.apply_schema().is_err());
        connection
            .query("ROLLBACK", Fetch::default())
            .expect("the transaction should close");
        assert_eq!(
            shown(&connection).as_deref(),
            Some(r#""Other","$user",public"#)
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_reach_counts_columns_and_sequences_in_the_schemas_a_role_may_use() {
        let plain = Connection::open(&live_config()).expect("connection should open");
        let reset = "DROP SCHEMA IF EXISTS dbdelve_reach_probe CASCADE; \
                     DROP SCHEMA IF EXISTS dbdelve_reach_hidden CASCADE; \
                     DROP ROLE IF EXISTS dbdelve_probe_reach; \
                     DROP ROLE IF EXISTS dbdelve_probe_owner; \
                     DROP ROLE IF EXISTS dbdelve_probe_policy; \
                     DROP ROLE IF EXISTS dbdelve_probe_idle";
        plain
            .query(reset, Fetch::default())
            .expect("an earlier run's probe should drop");
        plain
            .query(
                "CREATE ROLE dbdelve_probe_reach NOLOGIN; \
                 CREATE ROLE dbdelve_probe_owner NOLOGIN; \
                 CREATE SCHEMA dbdelve_reach_probe; \
                 CREATE SCHEMA dbdelve_reach_hidden; \
                 CREATE TABLE dbdelve_reach_probe.users (id int, email text); \
                 CREATE SEQUENCE dbdelve_reach_probe.ids; \
                 CREATE TABLE dbdelve_reach_hidden.secrets (id int); \
                 ALTER TABLE dbdelve_reach_hidden.secrets OWNER TO dbdelve_probe_owner; \
                 GRANT USAGE ON SCHEMA dbdelve_reach_probe TO dbdelve_probe_reach; \
                 GRANT SELECT (email) ON dbdelve_reach_probe.users TO dbdelve_probe_reach; \
                 GRANT USAGE ON SEQUENCE dbdelve_reach_probe.ids TO dbdelve_probe_reach; \
                 GRANT SELECT ON dbdelve_reach_hidden.secrets TO dbdelve_probe_reach; \
                 CREATE ROLE dbdelve_probe_policy NOLOGIN; \
                 CREATE ROLE dbdelve_probe_idle NOLOGIN; \
                 CREATE POLICY only_policy ON dbdelve_reach_probe.users \
                     TO dbdelve_probe_policy USING (true)",
                Fetch::default(),
            )
            .expect("the probe should be created");

        let reach = plain.role_reach("dbdelve_probe_reach");
        let owner = plain.role_grants("dbdelve_probe_owner");
        let me = live_config().user;
        let mine = plain.role_grants(&me);
        let unused = plain
            .roles()
            .and_then(|roles| plain.role_reports(&roles))
            .map(|reports| reports.unused_roles);
        plain
            .query(reset, Fetch::default())
            .expect("the probe should drop");

        // A role a policy names is used, though it holds no grant.
        let unused = unused.expect("the reports should read");
        assert!(unused.contains(&"dbdelve_probe_idle".to_string()));
        assert!(!unused.contains(&"dbdelve_probe_policy".to_string()));

        let reach = reach.expect("reach should read");
        let entries: Vec<_> = (reach.entries.iter())
            .filter(|entry| entry.schema.starts_with("dbdelve_reach_"))
            .map(|entry| {
                (
                    entry.schema.as_str(),
                    entry.privilege.as_str(),
                    entry.relations,
                )
            })
            .collect();
        // The grant in a schema it may not use reaches nothing.
        assert_eq!(
            entries,
            [
                ("dbdelve_reach_probe", "SELECT (columns)", 1),
                ("dbdelve_reach_probe", "USAGE", 1),
            ]
        );
        let owner = owner.expect("an owner's grants should read");
        // Its own relation is left out of what it holds, and counted.
        assert!(
            !(owner.held.iter()).any(|held| held.schema.starts_with("dbdelve_reach_")),
            "{:?}",
            owner.held
        );
        assert_eq!(owner.beyond.owns, 1);
        assert!(!owner.beyond.superuser);
        // The compose login is the server's superuser.
        assert!(mine.expect("grants should read").beyond.superuser);
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_role_change_apart_is_not_held_by_the_users_open_transaction() {
        let connection =
            crate::db::Connection::open(crate::db::ConnectionConfig::Postgres(PostgresConfig {
                server: live_config(),
                service: None,
            }))
            .expect("connection should open");
        let drop = "DROP ROLE IF EXISTS dbdelve_probe_apart";
        connection
            .query(drop, &CancelToken::default(), Fetch::default())
            .expect("an earlier run's role should drop");
        connection
            .query("BEGIN", &CancelToken::default(), Fetch::default())
            .expect("the user's transaction opens");

        let made = connection.generated_apart(
            "CREATE ROLE dbdelve_probe_apart NOLOGIN;",
            &CancelToken::alongside(),
        );
        connection
            .query("ROLLBACK", &CancelToken::default(), Fetch::default())
            .expect("the user's transaction rolls back");
        let listed = connection
            .apart()
            .and_then(|side| side.roles())
            .map(|roles| roles.role("dbdelve_probe_apart").is_some());
        connection
            .query(drop, &CancelToken::default(), Fetch::default())
            .expect("the probe role should drop");

        made.expect("the change runs on a session of its own");
        assert_eq!(listed, Ok(true), "the user's rollback did not undo it");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_roles_access_is_read_in_every_database_with_public_roles_and_closed_schemas() {
        use super::super::roles::Source;
        let plain = Connection::open(&live_config()).expect("connection should open");
        let reset = "DROP DATABASE IF EXISTS dbdelve_probe_gdb; \
                     DROP ROLE IF EXISTS dbdelve_probe_gana; \
                     DROP ROLE IF EXISTS dbdelve_probe_gteam";
        let run = |connection: &Connection, sql: &str| {
            connection
                .query(sql, Fetch::default())
                .unwrap_or_else(|error| panic!("{sql}: {}", error.message));
        };
        // One statement each: CREATE DATABASE refuses to run with others.
        for statement in reset.split(';') {
            run(&plain, statement);
        }
        run(&plain, "CREATE ROLE dbdelve_probe_gteam NOLOGIN");
        run(
            &plain,
            "CREATE ROLE dbdelve_probe_gana LOGIN IN ROLE dbdelve_probe_gteam",
        );
        run(&plain, "CREATE DATABASE dbdelve_probe_gdb");
        // CONNECT is taken from PUBLIC there and given to the team only.
        run(
            &plain,
            "REVOKE CONNECT ON DATABASE dbdelve_probe_gdb FROM PUBLIC",
        );
        run(
            &plain,
            "GRANT CONNECT ON DATABASE dbdelve_probe_gdb TO dbdelve_probe_gteam",
        );
        let second = Connection::open(&ServerConfig {
            database: "dbdelve_probe_gdb".into(),
            ..live_config()
        })
        .expect("the second database should open");
        run(
            &second,
            "CREATE SCHEMA s_open; CREATE SCHEMA s_closed; \
             CREATE TABLE s_open.shared (id int); CREATE TABLE s_closed.hidden (id int); \
             GRANT USAGE ON SCHEMA s_open TO PUBLIC; \
             GRANT SELECT ON s_open.shared TO PUBLIC; \
             GRANT SELECT ON s_open.shared TO dbdelve_probe_gteam; \
             GRANT SELECT ON s_closed.hidden TO dbdelve_probe_gana",
        );

        let access = plain.role_access("dbdelve_probe_gana");
        let held = second.role_grants("dbdelve_probe_gana");
        drop(second);
        for statement in reset.split(';') {
            run(&plain, statement);
        }

        let access = access.expect("the access should read");
        let found = |name: &str| access.databases.iter().find(|db| db.name == name);
        let own = found(&live_config().database).expect("the connected database is listed");
        assert!(
            own.connects(),
            "PUBLIC's default CONNECT reaches every role"
        );
        assert_eq!(own.rights[0].sources, [Source::Public]);
        let gdb = found("dbdelve_probe_gdb").expect("the second database is listed");
        let connect = (gdb.rights.iter())
            .find(|right| right.privilege == "CONNECT")
            .expect("it connects through its team");
        assert_eq!(connect.sources, [Source::Via("dbdelve_probe_gteam".into())]);

        let held = held.expect("the second database's grants should read");
        assert_eq!(held.database, "dbdelve_probe_gdb");
        let schema = |name: &str| held.schemas.iter().find(|schema| schema.name == name);
        assert!(schema("s_open").is_some_and(|schema| schema.usable()));
        assert!(schema("s_closed").is_some_and(|schema| !schema.usable()));
        let grant = |relation: &str| {
            (held.held.iter())
                .filter(|grant| grant.relation == relation)
                .map(|grant| (grant.through.as_deref(), grant.usable))
                .collect::<Vec<_>>()
        };
        let mut shared = grant("shared");
        shared.sort_unstable();
        assert_eq!(
            shared,
            [(Some("PUBLIC"), true), (Some("dbdelve_probe_gteam"), true)],
            "a grant to PUBLIC and one to the team, in a schema it can use"
        );
        assert_eq!(
            grant("hidden"),
            [(None, false)],
            "a direct grant in a schema it holds no USAGE on"
        );
    }
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_name_with_a_backslash_reads_as_itself_with_standard_conforming_strings_off() {
        let plain = Connection::open(&live_config()).expect("connection should open");
        let role = r"dbdelve_probe_q\' OR pg_catalog.pg_sleep(0) IS NULL --";
        let reset = format!(
            "DROP SCHEMA IF EXISTS dbdelve_scs_probe CASCADE; DROP ROLE IF EXISTS {}",
            Engine::Postgres.quote_identifier(role)
        );
        plain
            .query(&reset, Fetch::default())
            .expect("an earlier run's probe should drop");
        plain
            .query(
                &format!(
                    "CREATE SCHEMA dbdelve_scs_probe; \
                     CREATE TABLE dbdelve_scs_probe.\"odd\\'t\" (id int); \
                     CREATE ROLE {}; \
                     SET standard_conforming_strings = off",
                    Engine::Postgres.quote_identifier(role)
                ),
                Fetch::default(),
            )
            .expect("the probe should be created");

        let reach = plain.role_reach(role);
        let held = plain.role_grants(role);
        let grants = plain.object_grants("dbdelve_scs_probe", r"odd\'t");

        plain
            .query(
                &format!("SET standard_conforming_strings = on; {reset}"),
                Fetch::default(),
            )
            .expect("the probe should drop");
        reach.expect("the name is read whole, not run");
        held.expect("the name is read whole, not run");
        let grants = grants.expect("the relation is found by its own name");
        assert!(!grants.privileges.is_empty());
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_an_active_schema_keeps_the_roles_own_search_path_after_it() {
        let admin = Connection::open(&live_config()).expect("connection should open");
        let role = format!("dbdelve_schema_tail_{}", std::process::id());
        let run = |sql: &str| {
            admin
                .query(sql, Fetch::default())
                .unwrap_or_else(|error| panic!("{sql}: {}", error.message));
        };
        run(&format!("DROP ROLE IF EXISTS {role}"));
        run(&format!("CREATE ROLE {role} LOGIN PASSWORD 'tail'"));
        run(&format!(
            r#"ALTER ROLE {role} SET search_path = "$user", public, extra"#
        ));
        let opened = Connection::open(&ServerConfig {
            user: role.clone(),
            password: "tail".into(),
            schema: Some("sales".into()),
            ..live_config()
        });
        let shown = opened.map(|connection| {
            connection.set_schema(Some("Other"));
            let first = connection
                .internal_query("SHOW search_path")
                .expect("search_path should show")
                .rows[0]
                .get(0)
                .map(str::to_string);
            connection.apply_schema().expect("the schema should set");
            let second = connection
                .internal_query("SHOW search_path")
                .expect("search_path should show")
                .rows[0]
                .get(0)
                .map(str::to_string);
            (first, second)
        });
        run(&format!("DROP ROLE {role}"));
        let (first, second) = shown.expect("the role should connect");
        assert_eq!(first.as_deref(), Some(r#""sales", "$user", public, extra"#));
        assert_eq!(
            second.as_deref(),
            Some(r#""Other", "$user", public, extra"#)
        );
    }

    #[test]
    fn no_statement_timeout_says_nothing_rather_than_saying_zero() {
        // `statement_timeout=0` is how Postgres spells "no limit", so either
        // would work -- but a profile that never asked for one should connect
        // with exactly the string it connected with before the field existed.
        assert!(!connection_string(&config()).contains("options"));
    }

    #[test]
    fn connection_string_connects_a_blank_database_to_postgres() {
        let config = ServerConfig {
            database: String::new(),
            ..config()
        };
        assert!(connection_string(&config).contains("dbname='postgres'"));
        assert!(
            tunnelled_string(&config, "127.0.0.1:1".parse().unwrap()).contains("dbname='postgres'")
        );
    }

    #[test]
    fn connection_string_omits_an_unspecified_port() {
        let config = ServerConfig {
            port: None,
            ..config()
        };
        assert!(!connection_string(&config).contains("port="));
        assert_eq!(config.endpoint(), "db.example.test");
    }

    #[test]
    fn a_tunnelled_connection_verifies_the_servers_name_and_dials_the_tunnel() {
        let string = tunnelled_string(&config(), "127.0.0.1:40000".parse().unwrap());
        let parsed: tokio_postgres::Config = string.parse().expect("the driver should parse it");

        assert_eq!(parsed.get_hosts(), [Host::Tcp("db.example.test".into())]);
        assert_eq!(
            parsed.get_hostaddrs(),
            ["127.0.0.1".parse::<std::net::IpAddr>().unwrap()]
        );
        assert_eq!(parsed.get_ports(), [40000]);
    }

    fn over_ssh(host: &str, sslmode: SslMode, run_as: Option<&str>) -> ServerConfig {
        ServerConfig {
            host: host.into(),
            port: Some(5433),
            sslmode,
            ssm: None,
            ssh: Some(crate::db::SshTunnel {
                host: "bastion".into(),
                run_as: run_as.map(str::to_string),
                ..crate::db::SshTunnel::default()
            }),
            ..config()
        }
    }

    #[test]
    fn a_socket_directory_over_ssh_refuses_what_it_cannot_honour() {
        for (host, sslmode, run_as) in [
            ("/var/run/postgresql", SslMode::Prefer, Some("postgres")),
            ("/var/run/postgresql/", SslMode::Disable, None),
            ("db.internal", SslMode::VerifyFull, None),
        ] {
            assert_eq!(
                ssh_socket_error(&over_ssh(host, sslmode, run_as)),
                None,
                "{host}"
            );
        }
        for mode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let error = ssh_socket_error(&over_ssh("/var/run/postgresql", mode, None)).unwrap();
            assert!(
                error.starts_with(&format!("sslmode={} cannot be honoured", mode.as_str())),
                "{error}"
            );
        }
        assert_eq!(
            ssh_socket_error(&over_ssh("db.internal", SslMode::Prefer, Some("postgres"))).unwrap(),
            "Run as needs Host to be the socket directory on the SSH host, such as /var/run/postgresql."
        );
        let error = ssh_socket_error(&over_ssh("/var/run/my db", SslMode::Prefer, None)).unwrap();
        assert!(
            error.starts_with("Unix socket /var/run/my db/.s.PGSQL.5433 "),
            "{error}"
        );
        let error = ssh_socket_error(&over_ssh(
            "/var/run/postgresql",
            SslMode::Prefer,
            Some("a b"),
        ))
        .unwrap();
        assert!(error.starts_with("Run as a b "), "{error}");
    }

    #[test]
    fn prefer_over_a_bridge_opens_with_the_startup_message_not_an_ssl_request() {
        use std::io::Read;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let first_bytes = std::thread::spawn(move || {
            let mut first = [0; 8];
            server.read_exact(&mut first).unwrap();
            first
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let string = connection_string(&over_ssh("/var/run/postgresql", SslMode::Prefer, None));
        let _ = through_bridge(&runtime, &string, stream, |error| {
            plain_error(error.to_string())
        });

        // Protocol 3.0's version, where an SSLRequest has its 80877103.
        assert_eq!(first_bytes.join().unwrap()[4..], [0, 3, 0, 0]);
    }

    #[test]
    fn a_socket_is_looked_for_where_libpq_looks() {
        let server = ServerConfig {
            host: "/var/run/postgresql/".into(),
            port: None,
            ..config()
        };
        assert_eq!(socket_path(&server), "/var/run/postgresql/.s.PGSQL.5432");
        assert_eq!(
            socket_path(&over_ssh("/tmp", SslMode::Prefer, None)),
            "/tmp/.s.PGSQL.5433"
        );
    }

    /// What a socket directory meant before SSH could reach one, and still does.
    #[cfg(unix)]
    #[test]
    fn without_ssh_a_socket_directory_is_a_local_socket_and_refuses_nothing() {
        let server = ServerConfig {
            host: "/var/run/postgresql".into(),
            sslmode: SslMode::VerifyFull,
            ..config()
        };
        assert_eq!(ssh_socket_error(&server), None);
        let parsed: tokio_postgres::Config = connection_string(&server).parse().unwrap();
        assert_eq!(
            parsed.get_hosts(),
            [Host::Unix("/var/run/postgresql".into())]
        );
    }

    #[test]
    fn a_socket_directory_through_a_proxy_is_refused() {
        let server = ServerConfig {
            host: "/var/run/postgresql".into(),
            proxy: Some(crate::db::proxy::Proxy {
                host: "127.0.0.1".into(),
                port: 1,
                ..Default::default()
            }),
            ..config()
        };
        let error = ssh_socket_error(&server).unwrap();
        assert!(error.contains("never through a proxy"), "{error}");

        let k8s_server = ServerConfig {
            host: "/var/run/postgresql".into(),
            kubernetes: Some(crate::db::k8s::test_tunnel()),
            ..config()
        };
        let error = ssh_socket_error(&k8s_server).unwrap();
        assert!(
            error.contains("never through a Kubernetes port forward"),
            "{error}"
        );
    }

    #[test]
    fn blank_password_is_omitted_not_sent_empty() {
        // An empty `password=''` is not the same as offering no password, and
        // IAM auth relies on the latter.
        let config = config();
        assert!(!connection_string(&config).contains("password"));
    }

    #[test]
    fn username_with_at_sign_survives() {
        // Cloud IAM usernames are email addresses. A bare interpolation would
        // still work here, but quoting is what keeps it working.
        let config = ServerConfig {
            user: "person@example.com".into(),
            ..config()
        };
        assert!(connection_string(&config).contains("user='person@example.com'"));
    }

    #[test]
    fn quotes_and_backslashes_are_escaped() {
        let config = ServerConfig {
            password: r"pa'ss\word".into(),
            ..config()
        };
        assert!(connection_string(&config).contains(r"password='pa\'ss\\word'"));
    }

    #[test]
    fn spaces_in_values_do_not_split_the_string() {
        let config = ServerConfig {
            database: "my database".into(),
            ..config()
        };
        assert!(connection_string(&config).contains("dbname='my database'"));
    }

    #[test]
    fn url_populates_fields_without_inventing_a_port() {
        let config =
            config_from_url("postgresql://person%40example.com@db.example.test/dbdelve_test")
                .unwrap();

        assert_eq!(
            config,
            PostgresConfig {
                server: ServerConfig {
                    host: "db.example.test".into(),
                    port: None,
                    database: "dbdelve_test".into(),
                    user: "person@example.com".into(),
                    password: String::new(),
                    password_command: None,
                    sslmode: SslMode::default(),
                    root_certificate: None,
                    client_certificate: None,
                    client_key: None,
                    statement_timeout: 0,
                    ssm: None,
                    proxy: None,
                    kubernetes: None,
                    cloud_sql: None,
                    ssh: None,
                    schema: None,
                    time_zone: None,
                    properties: Properties::default(),
                    read_only: false,
                },
                service: None,
            }
        );
    }

    #[test]
    fn url_preserves_an_explicit_port_and_password() {
        let config =
            config_from_url("postgres://someone:pa%20ss@db.example.test:8432/dbdelve_demo")
                .unwrap();

        assert_eq!(config.server.port, Some(8432));
        assert_eq!(config.server.password, "pa ss");
    }

    #[test]
    fn a_url_carries_its_sslmode_through_instead_of_losing_it() {
        // The whole hazard this replaced: the mode used to be dropped on the
        // way in, so the rebuilt string defaulted to `prefer`, and `prefer`
        // with a connector that cannot do TLS returns a plaintext socket
        // without even sending an SSLRequest. A demand for encryption became a
        // cleartext password and a UI that said Connected.
        for (mode, expected) in [
            ("disable", SslMode::Disable),
            ("prefer", SslMode::Prefer),
            ("require", SslMode::Require),
            ("verify-ca", SslMode::VerifyCa),
            ("verify-full", SslMode::VerifyFull),
        ] {
            let url = format!("postgresql://someone@db.example.test/dbdelve_test?sslmode={mode}");
            assert_eq!(
                config_from_url(&url).unwrap().server.sslmode,
                expected,
                "{url}"
            );
        }
    }

    #[test]
    fn the_tls_keys_dbdelve_owns_are_kept_away_from_the_drivers_parser() {
        // The driver knows none of `verify-full`, `sslrootcert`, `sslcert` and
        // `sslkey` and refuses the whole string for any, naming nothing
        // useful. They have to be taken out of the URL before it reaches that
        // parser, and everything else has to survive the round trip.
        let config = config_from_url(
            "postgresql://someone@db.example.test:5433/dbdelve_test\
             ?sslmode=verify-full&sslrootcert=/tmp/rds.pem&sslcert=/tmp/me.crt\
             &sslkey=/tmp/me.key&application_name=dbdelve",
        )
        .unwrap();

        assert_eq!(config.server.sslmode, SslMode::VerifyFull);
        assert_eq!(
            config.server.root_certificate.as_deref(),
            Some("/tmp/rds.pem")
        );
        assert_eq!(
            config.server.client_certificate.as_deref(),
            Some("/tmp/me.crt")
        );
        assert_eq!(config.server.client_key.as_deref(), Some("/tmp/me.key"));
        assert_eq!(config.server.port, Some(5433));
        assert_eq!(config.server.user, "someone");
    }

    #[test]
    fn a_url_asking_for_a_mode_dbdelve_cannot_honour_says_so() {
        assert!(
            config_from_url("postgresql://someone@db.example.test/dbdelve_test?sslmode=allow")
                .unwrap_err()
                .contains("allow")
        );
    }

    #[test]
    fn a_url_naming_no_user_signs_in_as_the_system_login() {
        let config = config_from_url("postgresql://db.example.test/orders").unwrap();
        assert_eq!(config.server.user, "", "the profile keeps its blank");
        let resolved = config.resolved().unwrap();
        assert_eq!(resolved.user, whoami::username().unwrap());
        assert!(connection_string(&resolved).contains(&format!("user={}", quote(&resolved.user))));
    }

    #[test]
    fn a_url_naming_a_service_needs_nothing_else() {
        for scheme in ["postgres", "postgresql"] {
            let config = config_from_url(&format!("{scheme}://?service=harness")).unwrap();
            assert_eq!(config.service.as_deref(), Some("harness"));
            assert_eq!(
                (config.server.host.as_str(), config.server.user.as_str()),
                ("", "")
            );
        }
    }

    #[test]
    fn a_url_naming_a_service_keeps_what_it_states_beside_it() {
        let config = config_from_url(
            "postgresql://ada@db.example.test:6432/orders?service=harness&sslmode=require",
        )
        .unwrap();
        assert_eq!(config.service.as_deref(), Some("harness"));
        assert_eq!(config.server.host, "db.example.test");
        assert_eq!(config.server.port, Some(6432));
        assert_eq!(config.server.database, "orders");
        assert_eq!(config.server.user, "ada");
        assert_eq!(config.server.sslmode, SslMode::Require);
    }

    #[test]
    fn a_url_cannot_state_the_mode_that_means_unsaid_beside_a_service() {
        assert!(
            config_from_url("postgresql://?service=harness&sslmode=prefer")
                .unwrap_err()
                .contains("prefer")
        );
    }

    #[test]
    fn a_url_with_a_blank_service_still_has_to_say_where() {
        assert!(
            config_from_url("postgresql://?service=")
                .unwrap_err()
                .contains("host")
        );
    }

    #[test]
    fn a_url_port_parameter_wins_over_the_port_in_the_host() {
        // The driver fills the port from the host section first -- 5432 when
        // there is none -- and pushes `?port=` after it, so reading the first
        // entry connected to a different server than the URL named.
        for (url, expected) in [
            ("postgresql://someone@db.example.test/dbdelve_test", None),
            (
                "postgresql://someone@db.example.test:5433/dbdelve_test",
                Some(5433),
            ),
            (
                "postgresql://someone@db.example.test/dbdelve_test?port=6000",
                Some(6000),
            ),
            (
                "postgresql://someone@db.example.test:5433/dbdelve_test?port=6000",
                Some(6000),
            ),
        ] {
            assert_eq!(config_from_url(url).unwrap().server.port, expected, "{url}");
        }
    }

    #[test]
    fn the_driver_is_only_ever_handed_a_mode_it_knows() {
        // dbdelve's five rungs collapse to the driver's three on the wire; the
        // rest is the verifier's job. A word the driver does not know fails
        // its parse and takes the whole connection with it.
        for (mode, expected) in [
            (SslMode::Disable, "sslmode=disable"),
            (SslMode::Prefer, "sslmode=prefer"),
            (SslMode::Require, "sslmode=require"),
            (SslMode::VerifyCa, "sslmode=require"),
            (SslMode::VerifyFull, "sslmode=require"),
        ] {
            let config = ServerConfig {
                sslmode: mode,
                ..config()
            };
            let string = connection_string(&config);
            assert!(string.contains(expected), "{mode:?} produced {string}");
            // And it parses: this is the check that would have caught handing
            // the driver "verify-full".
            assert!(
                string.parse::<tokio_postgres::Config>().is_ok(),
                "{mode:?} produced an unparsable string: {string}"
            );
        }
    }

    #[test]
    fn server_character_positions_become_utf8_byte_offsets() {
        let sql = "SELECT 'é', broken";
        let broken_byte_offset = sql.find("broken").unwrap();
        let broken_character_position = sql[..broken_byte_offset].chars().count() as u32 + 1;
        assert_eq!(
            character_position_to_byte_offset(sql, broken_character_position),
            Some(broken_byte_offset)
        );
    }

    #[test]
    fn invalid_server_character_positions_are_rejected() {
        assert_eq!(character_position_to_byte_offset("SELECT 1", 0), None);
        assert_eq!(character_position_to_byte_offset("SELECT 1", 100), None);
    }

    #[test]
    fn postgis_ewkb_is_rendered_as_wkt_only_for_spatial_columns() {
        let ewkb = "0103000020E610000001000000040000003B6F63B323A258C0A4AA09A2EE833D40A29BFD8172A158C0C153C8957A823D4026FDBD141EA258C045A165DD3F823D403B6F63B323A258C0A4AA09A2EE833D40";
        let mut result = QueryResult {
            columns: vec![
                Column {
                    name: "shape".into(),
                    data_type: Some("geometry".into()),
                },
                Column {
                    name: "raw".into(),
                    data_type: Some("text".into()),
                },
            ],
            rows: rows(vec![vec![Some(ewkb.into()), Some(ewkb.into())]]),
            ..Default::default()
        };

        format_spatial_cells(&mut result);

        assert_eq!(
            result.rows[0].get(0),
            Some(
                "POLYGON ((-98.533429 29.51536, -98.522614 29.509683, -98.533086 29.508787, -98.533429 29.51536))"
            )
        );
        assert_eq!(result.rows[0].get(1), Some(ewkb));
    }

    #[test]
    fn postgis_z_and_m_are_named_after_every_type_as_st_astext_names_them() {
        let z = "0107000080010000000101000080000000000000F03F00000000000000400000000000000840";
        assert_eq!(
            render_spatial(z).as_deref(),
            Some("GEOMETRYCOLLECTION Z (POINT Z (1 2 3))")
        );
        let m = "0101000040000000000000F03F00000000000000400000000000000840";
        assert_eq!(render_spatial(m).as_deref(), Some("POINT M (1 2 3)"));
    }

    #[test]
    fn a_projected_srid_leads_the_wkt_as_st_asewkt_writes_it() {
        // SRID=3857;POINT(10 20), then the same in 4326, then with no SRID.
        let mercator = "0101000020110F000000000000000024400000000000003440";
        assert_eq!(
            render_spatial(mercator).as_deref(),
            Some("SRID=3857;POINT (10 20)")
        );
        let degrees = "0101000020E610000000000000000024400000000000003440";
        assert_eq!(render_spatial(degrees).as_deref(), Some("POINT (10 20)"));
        let bare = "010100000000000000000024400000000000003440";
        assert_eq!(render_spatial(bare).as_deref(), Some("POINT (10 20)"));
        let zero = "01010000200000000000000000000024400000000000003440";
        assert_eq!(render_spatial(zero).as_deref(), Some("POINT (10 20)"));
    }

    #[test]
    fn invalid_spatial_text_is_left_visible() {
        let mut result = QueryResult {
            columns: vec![Column {
                name: "shape".into(),
                data_type: Some("geometry".into()),
            }],
            rows: rows(vec![vec![Some("not ewkb".into())]]),
            ..Default::default()
        };

        format_spatial_cells(&mut result);

        assert_eq!(result.rows[0].get(0), Some("not ewkb"));
    }

    #[test]
    fn a_placeholder_inside_a_name_is_not_replaced_again() {
        assert_eq!(
            structure_sql(
                "WHERE namespace.nspname = {schema} AND class.relname = {relation}",
                "a{relation}",
                "; DROP TABLE t; --",
            ),
            "WHERE namespace.nspname = 'a{relation}' AND class.relname = '; DROP TABLE t; --'"
        );
    }

    /// Show DDL on a sequence whose schema is named like a placeholder sends
    /// one read of the catalog and nothing a name could splice into it.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_show_ddl_of_a_sequence_in_a_schema_named_like_a_placeholder_runs_nothing_else() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let schema = "a{relation}";
        let sequence = "; CREATE TABLE public.pr267_pwned(); --";
        let clean = || {
            connection
                .query(
                    "DROP SCHEMA IF EXISTS \"a{relation}\" CASCADE; \
                     DROP TABLE IF EXISTS public.pr267_pwned",
                    Fetch::default(),
                )
                .expect("the probe objects should drop");
        };
        clean();
        connection
            .query(
                "CREATE SCHEMA \"a{relation}\"; \
                 CREATE SEQUENCE \"a{relation}\".\"; CREATE TABLE public.pr267_pwned(); --\"",
                Fetch::default(),
            )
            .expect("the probe sequence should be created");
        let ddl = connection.sequence_ddl(schema, sequence);
        let created = connection
            .query(
                "SELECT to_regclass('public.pr267_pwned') IS NOT NULL",
                Fetch::default(),
            )
            .expect("the check reads");
        clean();
        assert!(
            ddl.expect("the definition is read")
                .starts_with("CREATE SEQUENCE")
        );
        assert_eq!(created.rows[0].get(0), Some("f"), "nothing else ran");
    }

    #[test]
    fn structure_sql_quotes_a_name_containing_a_quote() {
        let sql = structure_sql(
            "WHERE namespace.nspname = {schema} AND class.relname = {relation}",
            "public",
            "odd'name",
        );

        assert_eq!(
            sql,
            "WHERE namespace.nspname = 'public' AND class.relname = 'odd''name'"
        );
    }

    #[test]
    fn structure_sql_reads_alike_whatever_standard_conforming_strings_is() {
        // With the setting off, a plain literal's backslash would escape the
        // quote after it and end the name early.
        let sql = structure_sql("x = {relation}", "public", r"x\' OR public.pwn() --");

        assert_eq!(sql, r"x = E'x\\'' OR public.pwn() --'");
    }

    #[test]
    fn a_schema_named_like_a_placeholder_is_not_substituted_into() {
        assert_eq!(
            structure_sql(
                "WHERE namespace.nspname = {schema} AND class.relname = {relation}",
                "{relation}",
                "a'b",
            ),
            "WHERE namespace.nspname = '{relation}' AND class.relname = 'a''b'"
        );
    }

    #[test]
    fn a_describe_disagreeing_on_the_column_count_types_nothing() {
        let mut two = result(&["id", "label"], &[]);

        apply_types(&mut two.columns, &probed(&[("int4", None, None)]));
        assert_eq!(types(&two), vec![None, None]);

        apply_types(
            &mut two.columns,
            &probed(&[
                ("int4", None, None),
                ("text", None, None),
                ("bool", None, None),
            ]),
        );
        assert_eq!(types(&two), vec![None, None]);

        apply_types(
            &mut two.columns,
            &probed(&[("int4", None, None), ("text", None, None)]),
        );
        assert_eq!(types(&two), vec![Some("int4"), Some("text")]);
    }

    #[test]
    fn only_a_result_set_reading_one_table_has_a_table_to_write_back_to() {
        // A join's row is a row of neither table, and an all-computed result
        // set is a row of nothing. Accepting either would send an UPDATE at a
        // table the user never named.
        assert_eq!(
            sole_table(&probed(&[
                ("int4", Some(42), Some(1)),
                ("text", Some(42), Some(3)),
                ("int8", None, None),
            ])),
            Some(42)
        );
        assert_eq!(
            sole_table(&probed(&[
                ("int4", Some(42), Some(1)),
                ("text", Some(77), Some(1)),
            ])),
            None
        );
        assert_eq!(sole_table(&probed(&[("int8", None, None)])), None);
        assert_eq!(sole_table(&[]), None);
    }

    #[test]
    fn an_edit_target_names_real_columns_and_locates_the_whole_key() {
        // The grid holds the aliases the user typed; an UPDATE has to name the
        // columns the table actually has. A computed column has none.
        let target = resolve_edit_target(
            &probed(&[
                ("int4", Some(42), Some(1)),
                ("int8", None, None),
                ("text", Some(42), Some(3)),
            ]),
            &keyed(&[(1, "id", true), (2, "email", false), (3, "name", false)]),
        )
        .expect("one table with its key present is editable");

        assert_eq!(target.schema, "public");
        assert_eq!(target.table, "accounts");
        assert_eq!(
            target.columns,
            vec![Some("id".to_string()), None, Some("name".to_string())]
        );
        assert_eq!(target.keys, vec![0]);
    }

    #[test]
    fn a_composite_key_reports_every_column_it_is_made_of() {
        let target = resolve_edit_target(
            &probed(&[
                ("text", Some(42), Some(3)),
                ("int4", Some(42), Some(1)),
                ("int4", Some(42), Some(2)),
            ]),
            &keyed(&[(1, "id", true), (2, "revision", true), (3, "name", false)]),
        )
        .expect("both key columns are present");

        // Positions of the key in the *result*, not in the table -- the caller
        // reads cells by result column.
        assert_eq!(target.keys, vec![1, 2]);
    }

    #[test]
    fn a_self_join_is_not_editable() {
        // Both sides carry the same oid, so `sole_table` sees one table and the
        // key resolves to the first side -- an edit typed on b.name would be
        // written at a's id.
        assert_eq!(
            resolve_edit_target(
                &probed(&[
                    ("int4", Some(42), Some(1)),
                    ("text", Some(42), Some(3)),
                    ("text", Some(42), Some(3)),
                ]),
                &keyed(&[(1, "id", true), (3, "name", false)]),
            ),
            None
        );
    }

    #[test]
    fn a_result_set_missing_part_of_the_key_is_not_editable() {
        // Half a composite key matches more rows than the one on screen, and
        // no key at all matches every row in the table.
        assert_eq!(
            resolve_edit_target(
                &probed(&[("int4", Some(42), Some(1)), ("text", Some(42), Some(3))]),
                &keyed(&[(1, "id", true), (2, "revision", true), (3, "name", false)]),
            ),
            None
        );
        assert_eq!(
            resolve_edit_target(
                &probed(&[("text", Some(42), Some(3))]),
                &keyed(&[(1, "id", true), (3, "name", false)]),
            ),
            None
        );
        assert_eq!(
            resolve_edit_target(
                &probed(&[("int4", Some(42), Some(1))]),
                &keyed(&[(1, "id", false)]),
            ),
            None
        );
    }

    /// What each mode does against a server with no TLS configured, which is
    /// what the compose development database is.
    ///
    /// This is the test the old `NoTls` code could not have passed. `prefer`
    /// now negotiates and falls back, so it still connects; `require` and above
    /// refuse to be talked down to plaintext and say why. Before, every mode
    /// silently produced the same cleartext socket.
    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_only_the_modes_that_tolerate_plaintext_reach_a_server_without_tls() {
        let connect = |sslmode| {
            Connection::open(&ServerConfig {
                sslmode,
                ..live_config()
            })
        };

        assert!(connect(SslMode::Disable).is_ok());
        assert!(connect(SslMode::Prefer).is_ok());

        for mode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let Err(error) = connect(mode) else {
                panic!("{mode:?} must not fall back to plaintext");
            };
            assert!(
                error.message.to_lowercase().contains("tls"),
                "{mode:?} failed without saying TLS was the reason: {}",
                error.message
            );
        }
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_cancel_stops_a_sleeping_statement_without_closing_the_connection() {
        // The handle has to have been taken in `open`: asking the client for a
        // cancel token here would want the mutex the sleeping statement is
        // holding, and this would hang rather than fail.
        let connection = Connection::open(&live_config()).expect("connection should open");
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel request should send");
        });

        let error = connection
            .query("SELECT pg_sleep(30)", Fetch::default())
            .expect_err("the statement should be cancelled");
        assert!(
            error.message.contains("cancel"),
            "the server's own words: {}",
            error.message
        );
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    /// The hold is applied by the caller, through the same call every engine's
    /// session gets; a session that was not asked for it is not held, and one
    /// that was refuses a write in the server's own words.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_session_on_another_database_is_held_to_reads_when_asked() {
        let original = Connection::open(&live_config()).expect("connection should open");
        let session =
            |connection: &Connection| super::super::Connection::Postgres(connection.clone());
        let database = |connection: &super::super::Connection| {
            connection
                .query(
                    "SELECT current_database()",
                    &crate::db::CancelToken::default(),
                    Fetch::default(),
                )
                .expect("the database should read")
                .rows[0]
                .iter()
                .next()
                .flatten()
                .map(str::to_string)
        };
        let other = original
            .on_database("postgres")
            .expect("a session on another database should open");
        let other = session(&other);
        assert_eq!(database(&other).as_deref(), Some("postgres"));

        other.set_read_only(true).expect("the hold should take");
        let refusal = other
            .query(
                "CREATE TABLE dbdelve_held_probe (id int)",
                &crate::db::CancelToken::default(),
                Fetch::default(),
            )
            .expect_err("a held session must refuse a write");
        assert!(
            refusal.message.contains("read-only"),
            "the server's own words: {}",
            refusal.message
        );
        assert_eq!(
            database(&session(&original)).as_deref(),
            Some("dbdelve_dev"),
            "the profile's own connection is where it was"
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_session_on_another_database_shares_no_schema_with_the_first() {
        let original = Connection::open(&ServerConfig {
            schema: Some("dbdelve_missing_schema".into()),
            ..live_config()
        })
        .expect("connection should open");
        let other = original
            .on_database("postgres")
            .expect("a schema the other database lacks must not stop it opening");
        assert_eq!(
            other.server().schema,
            None,
            "the first's picked schema is not applied to the other database"
        );

        other.set_schema(Some("public"));
        other.apply_schema().expect("the pick should apply");
        assert_eq!(other.server().schema.as_deref(), Some("public"));
        assert_eq!(
            original.server().schema.as_deref(),
            Some("dbdelve_missing_schema"),
            "picking a schema on the new session leaves the first's pick as it was"
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_two_tabs_on_one_session_each_run_in_their_own_schema() {
        let plain = Connection::open(&live_config()).expect("connection should open");
        let clean = || {
            plain
                .query(
                    "DROP SCHEMA IF EXISTS dbdelve_bound_a CASCADE; \
                     DROP SCHEMA IF EXISTS dbdelve_bound_b CASCADE",
                    Fetch::default(),
                )
                .expect("the probe schemas should drop");
        };
        clean();
        plain
            .query(
                "CREATE SCHEMA dbdelve_bound_a; CREATE SCHEMA dbdelve_bound_b; \
                 CREATE TABLE dbdelve_bound_a.t (which text); \
                 CREATE TABLE dbdelve_bound_b.t (which text); \
                 INSERT INTO dbdelve_bound_a.t VALUES ('a'); \
                 INSERT INTO dbdelve_bound_b.t VALUES ('b')",
                Fetch::default(),
            )
            .expect("the probe tables should be created");

        let session = super::super::Connection::Postgres(plain.clone())
            .on_database(&live_config().database)
            .expect("a session should open");
        let cancel = crate::db::CancelToken::default();
        let answer = |schema: Option<&str>, sql: &str| {
            let result = session.query_bound(schema, sql, &cancel, Fetch::default());
            result
                .ok()
                .and_then(|result| result.rows.first()?.get(0).map(str::to_string))
        };
        // One session, two tabs, run in turn: each in its own schema.
        for _ in 0..2 {
            assert_eq!(
                answer(Some("dbdelve_bound_a"), "SELECT which FROM t"),
                Some("a".into())
            );
            assert_eq!(
                answer(Some("dbdelve_bound_b"), "SELECT which FROM t"),
                Some("b".into())
            );
        }
        // A tab that binds no schema starts from the session's default, not
        // from where the last tab left it.
        let path = answer(None, "SHOW search_path").expect("the search_path reads");
        assert!(!path.contains("dbdelve_bound"), "{path}");

        // Inside a transaction the schema cannot be moved: the statement is
        // not sent, and the transaction can still be ended.
        let refused = session
            .query("BEGIN", &cancel, Fetch::default())
            .and_then(|_| {
                session.query_bound(
                    Some("dbdelve_bound_a"),
                    "SELECT 1",
                    &cancel,
                    Fetch::default(),
                )
            })
            .expect_err("the schema cannot be switched inside a transaction");
        assert!(
            refused.message.starts_with("The statement was not sent"),
            "{}",
            refused.message
        );
        assert_eq!(refused.position, None);
        session
            .query("ROLLBACK", &cancel, Fetch::default())
            .expect("a statement that ends the transaction goes as it is");

        // A transaction a bound tab opened goes on in its schema, and a tab
        // bound to another is still refused inside it.
        session
            .query_bound(Some("dbdelve_bound_a"), "BEGIN", &cancel, Fetch::default())
            .expect("a bound tab opens a transaction");
        assert_eq!(
            answer(Some("dbdelve_bound_a"), "SELECT which FROM t"),
            Some("a".into())
        );
        assert_eq!(answer(Some("dbdelve_bound_b"), "SELECT which FROM t"), None);
        assert_eq!(
            answer(Some("dbdelve_bound_a"), "SELECT which FROM t"),
            Some("a".into()),
            "the refusal sent nothing that failed the transaction"
        );
        // What dbdelve writes names its schema and needs none set, so a table
        // tab of the database still reads inside that transaction.
        let generated = session
            .generated_bound(
                None,
                "SELECT which FROM dbdelve_bound_b.t",
                &cancel,
                None,
                None,
            )
            .expect("a statement of dbdelve's goes as it is");
        assert_eq!(generated.rows[0].get(0), Some("b"));
        session
            .query("ROLLBACK", &cancel, Fetch::default())
            .expect("the transaction ends");
        clean();
    }

    /// The reads behind Show DDL, the diagram and an object tab's structure
    /// name their schema, so a search path a tab's own text set cannot send
    /// them to another relation of the same name.
    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_bound_sessions_reads_name_their_schema_whatever_its_search_path_is() {
        let plain = Connection::open(&live_config()).expect("connection should open");
        let clean = || {
            plain
                .query(
                    "DROP SCHEMA IF EXISTS dbdelve_read_a CASCADE",
                    Fetch::default(),
                )
                .expect("the probe schema should drop");
        };
        clean();
        plain
            .query(
                "CREATE SCHEMA dbdelve_read_a; CREATE TABLE dbdelve_read_a.t (only_in_a text)",
                Fetch::default(),
            )
            .expect("the probe table should be created");
        let session = plain
            .on_database(&live_config().database)
            .expect("a session should open");
        session
            .query("SET search_path TO pg_catalog", Fetch::default())
            .expect("the path moves");
        let columns = session
            .structure("dbdelve_read_a", "t")
            .expect("structure reads");
        assert_eq!(columns.columns[0].name, "only_in_a");
        let ddl = session
            .ddl("dbdelve_read_a", "t", RelationKind::Table)
            .expect("the definition reads");
        assert!(ddl.contains("only_in_a"), "{ddl}");
        clean();
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_side_session_sizes_opens_is_read_only() {
        /// Drops the probe table when the test ends, panicking or not; armed
        /// only once the table exists, so it never drops one it did not make.
        struct Probe<'a>(&'a Connection, String);
        impl Drop for Probe<'_> {
            fn drop(&mut self) {
                let _ = self.0.query(
                    &format!("DROP TABLE IF EXISTS {}", self.1),
                    Fetch::default(),
                );
            }
        }

        // Named for this run, so two runs at once never replace or drop each
        // other's table.
        let table = scratch_name("dbdelve_side_probe");
        let plain = Connection::open(&live_config()).expect("connection should open");
        plain
            .query(
                &format!(
                    "CREATE TABLE {table} (x integer); \
                     INSERT INTO {table} SELECT generate_series(1, 5); \
                     ANALYZE {table}"
                ),
                Fetch::default(),
            )
            .expect("the probe table should be created");
        let _probe = Probe(&plain, table.clone());

        let held = Connection::open(&ServerConfig {
            read_only: true,
            ..live_config()
        })
        .expect("a held connection should open");
        let side = held.side_session().expect("the side session should open");
        let setting = side
            .query("SHOW transaction_read_only", Fetch::default())
            .expect("the setting should read");
        assert_eq!(setting.rows, vec![vec![Some("on".to_string())]]);
        let refusal = side
            .query(&format!("INSERT INTO {table} VALUES (1)"), Fetch::default())
            .expect_err("a held side session must refuse a write");
        assert!(
            refusal.message.contains("read-only"),
            "the server's own words: {}",
            refusal.message
        );
        let sizes = held
            .sizes()
            .expect("sizes should load on a held connection");
        assert!(
            sizes["public"].contains_key(&table),
            "the hold must not empty the estimates"
        );

        // The seeded rows are all there is: the refused write did not land.
        let count = plain
            .query(&format!("SELECT count(*) FROM {table}"), Fetch::default())
            .expect("the plain connection should read");
        assert_eq!(count.rows, vec![vec![Some("5".to_string())]]);
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_runs_notices_come_back_with_it_and_only_with_it() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let raised = connection
            .query(
                "DO $$ BEGIN RAISE NOTICE 'made it'; \
                 RAISE WARNING 'careful' USING HINT = 'look'; END $$",
                Fetch::default(),
            )
            .expect("the block should run");
        assert_eq!(
            raised.messages,
            ["NOTICE:  made it", "WARNING:  careful\nHINT:  look"]
        );

        let dropped = connection
            .query("DROP TABLE IF EXISTS no_such_163", Fetch::default())
            .expect("the drop should run");
        assert_eq!(
            dropped.messages,
            [r#"NOTICE:  table "no_such_163" does not exist, skipping"#]
        );

        connection
            .query(
                "DO $$ BEGIN RAISE NOTICE 'left behind'; RAISE EXCEPTION 'boom'; END $$",
                Fetch::default(),
            )
            .expect_err("the block should fail");
        let plain = connection
            .query("SELECT 1", Fetch::default())
            .expect("the select should run");
        assert!(plain.messages.is_empty(), "{:?}", plain.messages);
    }

    fn live_profile() -> super::super::Connection {
        super::super::Connection::Postgres(
            Connection::open(&live_config()).expect("connection should open"),
        )
    }

    fn conformance_subject() -> crate::db::conformance::Subject {
        use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
        Subject {
            connection: live_profile(),
            target: crate::db::Target::built_in(Engine::Postgres),
            schema: "public",
            relation: "conformance",
            key: "id",
            columns: &COLUMNS,
            read: sql_read(Engine::Postgres, "public"),
            endless_rows: None,
            endless: "SELECT generate_series(1, 500000000) AS n",
            runaway: "SELECT pg_sleep(30)",
            read_only_refusal: "read-only transaction",
            fixture: Some(Fixture {
                types: &[
                    "int4",
                    "text",
                    "int8",
                    "numeric",
                    "float8",
                    "bool",
                    "date",
                    "timestamp",
                    "bytea",
                ],
                renders: &[
                    ("flag", 0, "t"),
                    ("flag", 1, "f"),
                    ("bytes", 0, "\\x00ff"),
                    ("bytes", 1, "\\xdeadbeef"),
                ],
                find: Box::new(|key| sql_find(Engine::Postgres, "public", key)),
            }),
            _guard: None,
        }
    }

    crate::db::conformance::suite!(
        live_conformance,
        "requires a local Postgres server configured through PG*",
        conformance_subject:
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
        comment_forms_agree_with_the_server,
        generated_writes_round_trip,
        generated_draft_round_trip,
        verified_draft_round_trip,
        verified_keyless_round_trip,
    );

    /// Drops a scratch table and its trigger function when a test ends, panicking or not.
    struct ScratchTable<'a>(&'a crate::db::Connection, &'static str);

    impl ScratchTable<'_> {
        fn drop_all(&self) {
            for sql in [
                format!("DROP TABLE IF EXISTS {} CASCADE", self.1),
                format!("DROP FUNCTION IF EXISTS {}_fn()", self.1),
            ] {
                let _ = self
                    .0
                    .query(&sql, &CancelToken::default(), Fetch::default());
            }
        }
    }

    impl Drop for ScratchTable<'_> {
        fn drop(&mut self) {
            self.drop_all();
        }
    }

    /// The cells of the one row `select` reads, as the grid would hold them
    /// after a fetch of its own.
    fn read_cells(connection: &crate::db::Connection, select: &str) -> Vec<FetchedCell> {
        let result = connection
            .query(select, &CancelToken::default(), Fetch::default())
            .unwrap_or_else(|error| panic!("`{select}`: {error}"));
        let row = result.rows.first().expect("the row is there to read");
        result
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| FetchedCell {
                column: column.name.clone(),
                text: row.get(index).map(str::to_string),
                cell_type: None,
                column_type: column.data_type.clone(),
            })
            .collect()
    }

    fn keyless(columns: &[(i16, &str, &str, bool)]) -> KeyedTable {
        KeyedTable {
            schema: "public".into(),
            table: "sightings".into(),
            columns: columns
                .iter()
                .map(|(attribute, name, type_name, generated)| TableColumn {
                    attribute: *attribute,
                    name: (*name).to_string(),
                    type_name: (*type_name).to_string(),
                    generated: *generated,
                })
                .collect(),
            key: Vec::new(),
            floats_round_trip: true,
        }
    }

    /// At `extra_float_digits` 0 or less, the default before Postgres 12, a
    /// float renders rounded: `0.30000000000000004` as `0.3`, whose literal
    /// names a row holding exactly 0.3. A keyless table with a float is then
    /// not edited by value; one without is.
    #[test]
    fn a_rounded_float_rendering_leaves_a_keyless_table_with_a_float_read_only() {
        let rounded = |columns: &[(i16, &str, &str, bool)]| KeyedTable {
            floats_round_trip: false,
            ..keyless(columns)
        };
        let (target, reason) = edit_outcome(
            &probed(&[("text", Some(42), Some(1)), ("float8", Some(42), Some(2))]),
            &rounded(&[(1, "bird", "text", false), (2, "weight", "float8", false)]),
        );
        assert!(target.is_none());
        assert_eq!(
            reason.as_deref(),
            Some(
                "A table without a primary key is edited by matching every column, and \
                 weight (float8) cannot be matched by its value while extra_float_digits \
                 is too low to print it exactly."
            )
        );
        let (target, _) = edit_outcome(
            &probed(&[("text", Some(42), Some(1)), ("int4", Some(42), Some(2))]),
            &rounded(&[(1, "bird", "text", false), (2, "seen", "int4", false)]),
        );
        assert!(target.is_some(), "no float, nothing rounded");
    }

    /// Before 12, `extra_float_digits` 1 or 2 still prints a `float4` or a
    /// `float8` short of the digits it needs; only 3 is exact there.
    #[test]
    fn a_float_matches_by_its_text_before_12_only_at_three_extra_digits() {
        assert!(floats_round_trip(1, 120_000));
        assert!(!floats_round_trip(0, 170_000));
        assert!(!floats_round_trip(0, 110_022));
        assert!(!floats_round_trip(1, 110_022));
        assert!(!floats_round_trip(2, 110_022));
        assert!(floats_round_trip(3, 110_022));
    }

    #[test]
    fn a_table_without_a_primary_key_is_matched_by_every_column_or_read_only_with_a_reason() {
        use crate::db::RowMatch;
        let table = keyless(&[
            (1, "bird", "text", false),
            (2, "place", "varchar", false),
            (3, "seen", "int4", false),
            (4, "weight", "float8", false),
            (5, "tag", "uuid", false),
        ]);
        let whole = probed(&[
            ("text", Some(42), Some(1)),
            ("varchar", Some(42), Some(2)),
            ("int4", Some(42), Some(3)),
            ("float8", Some(42), Some(4)),
            ("uuid", Some(42), Some(5)),
        ]);
        let (target, reason) = edit_outcome(&whole, &table);
        let target = target.expect("every column is of a listed type");
        assert_eq!(target.keys, [0, 1, 2, 3, 4]);
        assert_eq!(target.row_match, RowMatch::EveryColumn { fixed: vec![] });
        assert_eq!(reason, None);

        // Table order, whatever order the result lists them in.
        let (reordered, _) = edit_outcome(
            &probed(&[
                ("varchar", Some(42), Some(2)),
                ("text", Some(42), Some(1)),
                ("int4", Some(42), Some(3)),
                ("float8", Some(42), Some(4)),
                ("uuid", Some(42), Some(5)),
            ]),
            &table,
        );
        assert_eq!(reordered.expect("reordered").keys, [1, 0, 2, 3, 4]);

        let (tagged, _) = edit_outcome(
            &probed(&[
                ("text", Some(42), Some(1)),
                ("text", Some(42), Some(2)),
                ("text", Some(42), Some(3)),
            ]),
            &keyless(&[
                (1, "bird", "text", false),
                (2, "place", "text", false),
                (3, "label", "text", true),
            ]),
        );
        assert_eq!(
            tagged.expect("a generated column is matched").row_match,
            RowMatch::EveryColumn { fixed: vec![2] }
        );

        let refused = |column: &str| {
            Some(format!(
                "A table without a primary key is edited by matching every column, \
                 and {column} cannot be matched by its value."
            ))
        };
        // `bytea`, whose literal reads as its bytes only under one setting, the
        // types with no `=` of their own, an `=` that compares size, and the
        // ones PostGIS adds.
        for type_name in [
            "bytea",
            "json",
            "xml",
            "point",
            "polygon",
            "box",
            "circle",
            "line",
            "lseg",
            "path",
            "cidr",
            "public.geometry",
            "public.geography",
            "_int4",
            "int4range",
            "public.mood",
        ] {
            let (target, reason) = edit_outcome(
                &probed(&[("text", Some(42), Some(1)), (type_name, Some(42), Some(2))]),
                &keyless(&[(1, "bird", "text", false), (2, "shape", type_name, false)]),
            );
            assert!(target.is_none(), "{type_name}");
            assert_eq!(
                reason,
                refused(&format!("shape ({type_name})")),
                "{type_name}"
            );
        }
        for type_name in [
            "bpchar",
            "varchar",
            "text",
            "int2",
            "int4",
            "int8",
            "numeric",
            "float4",
            "float8",
            "bool",
            "jsonb",
            "money",
            "interval",
            "uuid",
            "date",
            "time",
            "timetz",
            "timestamp",
            "timestamptz",
        ] {
            let (target, reason) = edit_outcome(
                &probed(&[(type_name, Some(42), Some(1))]),
                &keyless(&[(1, "one", type_name, false)]),
            );
            assert!(target.is_some(), "{type_name}");
            assert_eq!(reason, None, "{type_name}");
        }

        // A column the result leaves out would be left out of the WHERE.
        let (target, reason) = edit_outcome(&probed(&[("text", Some(42), Some(1))]), &table);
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
        let one = keyless(&[(1, "bird", "text", false)]);
        assert_eq!(
            edit_outcome(
                &probed(&[("text", Some(42), Some(1)), ("int4", None, None)]),
                &one
            ),
            (None, None)
        );
        assert_eq!(
            edit_outcome(
                &probed(&[("text", Some(42), Some(1)), ("text", Some(42), Some(1))]),
                &one
            ),
            (None, None)
        );

        let (keyed, reason) = edit_outcome(
            &probed(&[("int4", Some(42), Some(1)), ("text", Some(42), Some(3))]),
            &keyed(&[(1, "id", true), (3, "name", false)]),
        );
        assert_eq!(keyed.expect("keyed").row_match, RowMatch::Key);
        assert_eq!(reason, None);
    }

    /// One column of each listed type, with a value that shows how it renders.
    const TYPE_SAMPLES: &[(&str, &str)] = &[
        ("char(3)", "'ab'"),
        ("varchar(32)", "'h''e llo, \\ {a: 1}'"),
        ("text", "E'tab\\there\\nnewline \u{fc}n\u{ef}'"),
        ("smallint", "-300"),
        ("integer", "42"),
        ("bigint", "9007199254740993"),
        ("numeric(10,2)", "-12.50"),
        ("numeric", "'NaN'"),
        ("real", "0.1"),
        ("double precision", "0.30000000000000004"),
        ("double precision", "'NaN'"),
        ("double precision", "'Infinity'"),
        ("boolean", "true"),
        ("jsonb", "'{\"a\": [1,   2], \"b\": null}'"),
        ("money", "1234.5"),
        ("interval", "'1 year 2 months 3 days 04:05:06.789'"),
        ("uuid", "'8F1F4D3A-1B2C-4D5E-8F90-123456789ABC'"),
        ("date", "'2024-02-29'"),
        ("date", "'infinity'"),
        ("time", "'12:34:56.123456'"),
        ("time with time zone", "'12:34:56+02'"),
        ("timestamp", "'2024-02-29 12:34:56.123456'"),
        ("timestamp with time zone", "'2024-06-01 00:00:00-07'"),
        ("timestamp with time zone", "'-infinity'"),
    ];

    /// Types left off the list whose own `=` cannot compare their rows, or
    /// finds a row again with another that is not it. `line` and `lseg` are
    /// left off as well, with no such finding: an `lseg` is found by its ends.
    const UNMATCHED_SAMPLES: &[(&str, &[&str])] = &[
        ("json", &["'{\"a\": 1}'"]),
        ("xml", &["'<a/>'"]),
        ("point", &["'(1,2)'"]),
        ("polygon", &["'((0,0),(1,1),(1,0))'"]),
        ("box", &["'(2,2),(0,0)'", "'(4,1),(0,0)'"]),
        ("circle", &["'<(0,0),1>'", "'<(5,5),1>'"]),
        ("path", &["'[(0,0),(1,1)]'", "'[(5,5),(9,9)]'"]),
    ];

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_every_listed_type_matches_its_row_by_its_rendered_text() {
        let connection = live_profile();
        let run = |sql: &str| connection.query(sql, &CancelToken::default(), Fetch::default());
        let scratch = ScratchTable(&connection, "dbdelve_keyless_types");
        scratch.drop_all();
        let columns: Vec<String> = TYPE_SAMPLES
            .iter()
            .enumerate()
            .map(|(index, (declared, _))| format!("c{index} {declared}"))
            .collect();
        let values: Vec<&str> = TYPE_SAMPLES.iter().map(|(_, value)| *value).collect();
        run(&format!(
            "CREATE TABLE dbdelve_keyless_types ({}); INSERT INTO dbdelve_keyless_types VALUES ({})",
            columns.join(", "),
            values.join(", ")
        ))
        .expect("the scratch table is built");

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
        for (index, (declared, value)) in TYPE_SAMPLES.iter().enumerate() {
            let column = &read.columns[index];
            let rendered = read.rows[0].get(index).expect("a value");
            let literal = Engine::Postgres.quote_value(rendered, column.data_type.as_deref());
            let counted = run(&format!(
                "SELECT COUNT(*) FROM dbdelve_keyless_types WHERE {} = {literal}",
                Engine::Postgres.quote_identifier(&column.name)
            ))
            .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string())
            .map_err(|error| error.message);
            assert_eq!(
                counted.as_deref(),
                Ok("1"),
                "{declared}: {value} -> {rendered}"
            );
        }

        for (declared, rows) in UNMATCHED_SAMPLES {
            let table = "dbdelve_keyless_probe";
            let scratch = ScratchTable(&connection, table);
            scratch.drop_all();
            let inserts: Vec<String> = rows.iter().map(|row| format!("({row})")).collect();
            run(&format!(
                "CREATE TABLE {table} (c {declared}); INSERT INTO {table} VALUES {}",
                inserts.join(", ")
            ))
            .expect("the scratch table is built");
            let read = run(&format!("SELECT * FROM {table}")).expect("the rows read");
            assert!(read.edit.is_none(), "{declared}");
            assert!(
                read.read_only_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains(&format!("c ({declared})"))),
                "{declared}: {:?}",
                read.read_only_reason
            );
            let rendered = read.rows[0].get(0).expect("a value");
            let counted = run(&format!(
                "SELECT COUNT(*) FROM {table} WHERE c = {}",
                Engine::Postgres.quote_literal(rendered)
            ))
            .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string())
            .map_err(|error| error.message);
            assert_ne!(counted.as_deref(), Ok("1"), "{declared}: {rendered}");
        }
    }

    fn typed(columns: &[(&str, &str)]) -> Vec<(String, String)> {
        columns
            .iter()
            .map(|(column, kind)| ((*column).to_string(), (*kind).to_string()))
            .collect()
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_verified_update_a_trigger_skipped_is_refused_and_rolled_back() {
        let connection = live_profile();
        let table = "verified_trigger_skip";
        let scratch = ScratchTable(&connection, table);
        scratch.drop_all();
        connection
            .query(
                &format!(
                    "CREATE TABLE {table} (id integer PRIMARY KEY, label text);
                     CREATE FUNCTION {table}_fn() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN IF OLD.id = 1 THEN RETURN NULL; END IF; RETURN NEW; END $$;
                     CREATE TRIGGER skip BEFORE UPDATE ON {table}
                         FOR EACH ROW EXECUTE FUNCTION {table}_fn();
                     INSERT INTO {table} VALUES (1, 'one'), (2, 'two')"
                ),
                &CancelToken::default(),
                Fetch::default(),
            )
            .expect("the scratch table is built");
        let types = typed(&[("id", "int4"), ("label", "text")]);
        let batch = crate::sql::draft_batch(
            Engine::Postgres,
            &[crate::sql::DraftDelete {
                schema: "public".into(),
                table: table.into(),
                keys: vec![("id".into(), "2".into())],
                null_keys: Vec::new(),
                types: types.clone(),
            }],
            &[crate::result_grid::PendingRow {
                schema: "public".into(),
                table: table.into(),
                sets: vec![(
                    "label".into(),
                    crate::result_grid::NewValue::Value("changed".into()),
                )],
                keys: vec![("id".into(), "1".into())],
                types,
                ..crate::result_grid::PendingRow::default()
            }],
            &[],
        )
        .expect("the draft is written");
        let read = |id: u32| {
            read_cells(
                &connection,
                &format!("SELECT * FROM {table} WHERE id = {id}"),
            )
        };
        let steps = crate::db::conformance::verified_steps(
            Engine::Postgres,
            &batch,
            vec![(StepKind::Delete, read(2)), (StepKind::Update, read(1))],
        );

        assert_eq!(
            connection.apply_verified(&steps, &CancelToken::default()),
            ApplyOutcome::Miscounted {
                step: 1,
                count: Some(0)
            }
        );
        let left = connection
            .query(
                &format!("SELECT id, label FROM {table} ORDER BY id"),
                &CancelToken::default(),
                Fetch::default(),
            )
            .expect("the table is read");
        let rows: Vec<_> = left
            .rows
            .iter()
            .map(|row| {
                (
                    row.get(0).map(str::to_string),
                    row.get(1).map(str::to_string),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (Some("1".into()), Some("one".into())),
                (Some("2".into()), Some("two".into()))
            ],
            "the deleted row came back with the rollback"
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_keyless_edit_after_a_compacting_delete_is_refused() {
        let connection = live_profile();
        crate::db::conformance::keyless_edit_after_a_compacting_delete(
            &connection,
            Engine::Postgres,
            "public",
            &[
                "CREATE TABLE public.queue (pos integer, name text)",
                "CREATE OR REPLACE FUNCTION public.queue_compact() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                 UPDATE public.queue SET pos = pos - 1 WHERE pos > OLD.pos; \
                 RETURN OLD; END $$",
                "CREATE TRIGGER compact AFTER DELETE ON public.queue \
                 FOR EACH ROW EXECUTE FUNCTION public.queue_compact()",
            ],
        );
        let _ = connection.query(
            "DROP FUNCTION public.queue_compact()",
            &CancelToken::default(),
            Fetch::default(),
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_an_apply_refused_inside_the_users_transaction_leaves_it_working() {
        let connection = live_profile();
        let table = "verified_inside_user_transaction";
        let scratch = ScratchTable(&connection, table);
        scratch.drop_all();
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("`{sql}`: {error}"))
        };
        run(&format!(
            "CREATE TABLE {table} (id integer PRIMARY KEY, label text);
             INSERT INTO {table} VALUES (1, 'one')"
        ));
        let batch = crate::sql::draft_batch(
            Engine::Postgres,
            &[],
            &[crate::result_grid::PendingRow {
                schema: "public".into(),
                table: table.into(),
                sets: vec![(
                    "label".into(),
                    crate::result_grid::NewValue::Value("changed".into()),
                )],
                keys: vec![("id".into(), "1".into())],
                types: typed(&[("id", "int4"), ("label", "text")]),
                ..crate::result_grid::PendingRow::default()
            }],
            &[],
        )
        .expect("the draft is written");
        let steps = crate::db::conformance::verified_steps(
            Engine::Postgres,
            &batch,
            vec![(
                StepKind::Update,
                read_cells(&connection, &format!("SELECT * FROM {table} WHERE id = 1")),
            )],
        );
        let super::super::Connection::Postgres(session) = &connection else {
            unreachable!("live_profile opens Postgres");
        };

        // A transaction that has read already cannot change its isolation
        // level: an apply that asked for one would abort the user's work.
        run("BEGIN");
        run(&format!("INSERT INTO {table} VALUES (2, 'two')"));
        assert!(matches!(
            session.apply_verified(&steps, &|| true),
            ApplyOutcome::Failed {
                stage: crate::db::ApplyStage::Begin,
                ..
            }
        ));
        let counted = run(&format!("SELECT count(*) FROM {table}"));
        assert_eq!(counted.rows[0].get(0), Some("2"));
        run("ROLLBACK");
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_spatial_cell_rendered_after_the_fetch_is_compared_as_rendered() {
        let connection = live_profile();
        let table = "verified_spatial_cell";
        let scratch = ScratchTable(&connection, table);
        scratch.drop_all();
        connection
            .query(
                &format!(
                    "CREATE TABLE {table} (id integer PRIMARY KEY, label text, geom geometry);
                     INSERT INTO {table} VALUES (1, 'a', ST_GeomFromText('POINT(1 2)'))"
                ),
                &CancelToken::default(),
                Fetch::default(),
            )
            .expect("the scratch table is built");
        let draft = |label: &str| {
            crate::sql::draft_batch(
                Engine::Postgres,
                &[],
                &[crate::result_grid::PendingRow {
                    schema: "public".into(),
                    table: table.into(),
                    sets: vec![(
                        "label".into(),
                        crate::result_grid::NewValue::Value(label.to_string().into()),
                    )],
                    keys: vec![("id".into(), "1".into())],
                    types: typed(&[("id", "int4"), ("label", "text"), ("geom", "geometry")]),
                    ..crate::result_grid::PendingRow::default()
                }],
                &[],
            )
            .expect("the draft is written")
        };
        let read = || read_cells(&connection, &format!("SELECT * FROM {table} WHERE id = 1"));
        let apply = |before: Vec<FetchedCell>, label: &str| {
            let steps = crate::db::conformance::verified_steps(
                Engine::Postgres,
                &draft(label),
                vec![(StepKind::Update, before)],
            );
            connection.apply_verified(&steps, &CancelToken::default())
        };

        // What the grid shows is the WKT its own render made; the re-read
        // inside the apply comes back as the server writes it.
        let held = read();
        let geom = held.iter().find(|cell| cell.column == "geom").unwrap();
        assert_eq!(geom.column_type.as_deref(), Some("geometry"));
        assert!(
            geom.text
                .as_deref()
                .is_some_and(|text| text.starts_with("POINT")),
            "{geom:?}"
        );
        assert!(
            matches!(apply(held, "b"), ApplyOutcome::Applied { affected: 1, .. }),
            "an unchanged row with a spatial cell applies"
        );

        let mut stale = read();
        stale
            .iter_mut()
            .find(|cell| cell.column == "label")
            .unwrap()
            .text = Some("stale".into());
        assert_eq!(
            apply(stale, "c"),
            ApplyOutcome::Drifted(vec![(0, Drift::Changed)]),
            "a changed non-spatial cell is still compared"
        );

        // Another session moves the point after the fetch: the re-read, as
        // rendered, differs from the WKT the grid holds.
        let held = read();
        connection
            .query(
                &format!("UPDATE {table} SET geom = ST_GeomFromText('POINT(3 4)') WHERE id = 1"),
                &CancelToken::default(),
                Fetch::default(),
            )
            .expect("the point moves");
        assert_eq!(
            apply(held, "d"),
            ApplyOutcome::Drifted(vec![(0, Drift::Changed)]),
            "a change confined to a spatial cell is seen"
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_projected_geometry_renders_as_text_postgres_reads_back_whole() {
        let connection = live_profile();
        let read = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("`{sql}`: {error}"))
                .rows[0]
                .get(0)
                .map(str::to_string)
        };
        let shown = read("SELECT ST_SetSRID(ST_MakePoint(10, 20), 3857)");
        assert_eq!(shown.as_deref(), Some("SRID=3857;POINT (10 20)"));
        let back = read(&format!(
            "SELECT ST_AsEWKT('{}'::geometry)",
            shown.unwrap_or_default()
        ));
        assert_eq!(back.as_deref(), Some("SRID=3857;POINT(10 20)"));
        assert_eq!(
            read("SELECT ST_SetSRID(ST_MakePoint(10, 20), 4326)").as_deref(),
            Some("POINT (10 20)")
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_binary_edits_round_trip() {
        crate::db::conformance::binary_edits_round_trip(
            &live_profile(),
            crate::db::Target::built_in(Engine::Postgres),
            "public",
            "bytea",
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_reads_run_at_once_take_the_time_of_one() {
        super::super::at_once::reads_overlap(
            &live_profile(),
            Engine::Postgres,
            "SELECT pg_sleep(1), 1",
            "INSERT INTO accounts DEFAULT VALUES",
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_cancel_stops_every_read_run_at_once() {
        super::super::at_once::a_cancel_stops_them_all(
            &live_profile(),
            Engine::Postgres,
            "SELECT pg_sleep(30), 1",
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_cancel_of_one_read_run_at_once_leaves_the_other_running() {
        super::super::at_once::a_cancel_stops_only_its_own(
            &live_profile(),
            Engine::Postgres,
            "SELECT pg_sleep(30), 1",
            "SELECT pg_sleep(6), 1",
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_schema_graph_reads_the_seeds_keys_back() {
        use crate::db::graph::seed;

        let graph = live_profile()
            .schema_graph(&["public".into()])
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
            "numeric(14,2)"
        );

        let archive = live_profile()
            .schema_graph(&["archive".into()])
            .expect("the graph should read");
        seed::assert_archive_points_at_accounts(&archive, "public");
        let both = live_profile()
            .schema_graph(&["public".into(), "archive".into()])
            .expect("the graph should read");
        seed::assert_archive_resolves_to_accounts(&both, "public", "archive");
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_cancel_before_a_schema_graph_read_drops_it_unsent() {
        // The server drops a cancel request that finds the session idle, so a
        // Cancel that came before the read, or between its statements, is
        // kept for it.
        let side = Connection::open(&live_config())
            .and_then(|profile| profile.alongside())
            .expect("a side connection should open");
        side.cancel().expect("the cancel request should send");
        let error = side
            .schema_graph(&["public".into()])
            .expect_err("the read should be dropped");
        assert_eq!(error.message, "Cancelled before it was sent.");
        // Not read again here: the server can deliver the cancel request late
        // enough to stop whatever this session runs next.
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_cancel_on_its_own_connection_stops_a_schema_graph_read() {
        // The read takes no lock a user's statement would hold, so a lock on
        // the catalog its key statement reads is what keeps it running long
        // enough to cancel. The timeout is the floor under a Cancel that
        // fails to land, so the test fails rather than hanging.
        let locker = Connection::open(&live_config()).expect("connection should open");
        let watcher = Connection::open(&live_config()).expect("connection should open");
        let side = Connection::open(&ServerConfig {
            statement_timeout: 30,
            ..live_config()
        })
        .and_then(|profile| profile.alongside())
        .expect("a side connection should open");
        let pid = side
            .query("SELECT pg_backend_pid()", Fetch::default())
            .unwrap()
            .rows[0]
            .get(0)
            .unwrap()
            .to_string();
        locker.query("BEGIN", Fetch::default()).unwrap();
        locker
            .query(
                "LOCK TABLE pg_catalog.pg_constraint IN ACCESS EXCLUSIVE MODE",
                Fetch::default(),
            )
            .expect("the dev role is a superuser");
        let reader = super::super::Connection::Postgres(side.clone());
        let read = std::thread::spawn(move || reader.schema_graph(&["public".into()]));
        // Cancelled once it waits on the lock, so the cancel stops a running
        // statement rather than refusing the next one unsent.
        let waiting = format!(
            "SELECT 1 FROM pg_catalog.pg_stat_activity \
             WHERE pid = {pid} AND wait_event_type = 'Lock'"
        );
        while watcher
            .query(&waiting, Fetch::default())
            .unwrap()
            .rows
            .is_empty()
            && !read.is_finished()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        side.cancel().expect("the cancel request should send");

        let error = read
            .join()
            .unwrap()
            .expect_err("the read should be cancelled");
        locker.query("ROLLBACK", Fetch::default()).unwrap();
        assert!(error.message.contains("user request"), "{}", error.message);
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_terminated_session_is_lost_and_a_failed_statement_is_not() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query("BEGIN", Fetch::default())
            .expect("the transaction should open");
        assert!(connection.query("SELECT broken", Fetch::default()).is_err());
        assert!(
            !connection.is_lost(),
            "an aborted transaction is still a session"
        );
        connection
            .query("ROLLBACK", Fetch::default())
            .expect("the session should still answer");

        let pid = connection
            .query("SELECT pg_backend_pid()", Fetch::default())
            .unwrap()
            .rows[0]
            .get(0)
            .unwrap()
            .to_string();
        Connection::open(&live_config())
            .expect("a second connection should open")
            .query(
                &format!("SELECT pg_terminate_backend({pid})"),
                Fetch::default(),
            )
            .expect("the terminate should run");
        assert!(connection.query("SELECT 1", Fetch::default()).is_err());
        assert!(connection.is_lost());
    }

    #[test]
    #[ignore = "requires DBDELVE_SSM_POSTGRES_URL, DBDELVE_SSM_TARGET, and configured AWS CLI credentials/tools"]
    fn live_ssm_query_side_connection_cancel_and_cleanup() {
        let url = std::env::var("DBDELVE_SSM_POSTGRES_URL").expect("set DBDELVE_SSM_POSTGRES_URL");
        let mut server = config_from_url(&url).unwrap().resolved().unwrap();
        server.ssm = Some(crate::db::SsmTunnel {
            target: std::env::var("DBDELVE_SSM_TARGET").expect("set DBDELVE_SSM_TARGET"),
            profile: std::env::var("DBDELVE_SSM_PROFILE").ok(),
            region: std::env::var("DBDELVE_SSM_REGION").ok(),
            aws_cli: std::env::var_os("DBDELVE_SSM_AWS_CLI").map(Into::into),
            session_manager_plugin: std::env::var_os("DBDELVE_SSM_PLUGIN").map(Into::into),
            ..Default::default()
        });
        let connection = Connection::open(&server).unwrap();
        assert_eq!(
            connection.query("SELECT 1", Fetch::default()).unwrap().rows,
            vec![vec![Some("1".into())]]
        );
        let side = connection.alongside().unwrap();
        assert!(side.query("SELECT 1", Fetch::default()).is_ok());
        drop(side);
        let canceller = connection.clone();
        let cancelling = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().unwrap();
        });
        assert!(
            connection
                .query("SELECT pg_sleep(30)", Fetch::default())
                .unwrap_err()
                .message
                .contains("cancel")
        );
        cancelling.join().unwrap();
        let Route::Tunnel(tunnel) = &connection.route else {
            panic!("SSM route required")
        };
        let address = tunnel.dial().unwrap();
        drop(connection);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "SSM listener survived disconnect"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_query_runs_through_the_bastion() {
        let connection =
            Connection::open(&live_tunnelled("dbdelve-bastion")).expect("connection should open");
        let result = connection
            .query("SELECT 1 AS one", Fetch::default())
            .expect("query should succeed");
        assert_eq!(result.rows, vec![vec![Some("1".into())]]);
        let sizes = connection
            .sizes()
            .expect("sizes should load through the tunnel");
        assert!(sizes["public"].contains_key("accounts"));
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_query_runs_through_a_jump_host() {
        let connection =
            Connection::open(&live_tunnelled("dbdelve-inner")).expect("connection should open");
        let result = connection
            .query("SELECT 1 AS one", Fetch::default())
            .expect("query should succeed");
        assert_eq!(result.rows, vec![vec![Some("1".into())]]);
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_server_the_bastion_cannot_reach_fails_with_ssh_s_reason() {
        let Err(error) = Connection::open(&ServerConfig {
            host: "dbdelve-nowhere.invalid".into(),
            ..live_tunnelled("dbdelve-bastion")
        }) else {
            panic!("a server that does not resolve from the bastion connected");
        };
        assert!(
            error
                .message
                .contains("\nSSH tunnel through dbdelve-bastion: open failed: "),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_cancel_reaches_the_server_through_the_tunnel() {
        let connection =
            Connection::open(&live_tunnelled("dbdelve-bastion")).expect("connection should open");
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel request should send");
        });

        let error = connection
            .query("SELECT pg_sleep(30)", Fetch::default())
            .expect_err("the statement should be cancelled");
        assert!(error.message.contains("cancel"), "{}", error.message);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    /// A stand-in for `cloud-sql-proxy`: the real one's log lines, then a
    /// relay from the port DBDelve chose to the compose database. It writes
    /// that port beside itself, so the test can check the relay is gone.
    #[cfg(unix)]
    fn stand_in_cloud_sql_proxy(
        dir: &std::path::Path,
        target: &ServerConfig,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("cloud-sql-proxy");
        let port_file = dir.join("port");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/bash
for arg; do case "$arg" in --port=*) port="${{arg#--port=}}";; esac; done
for arg; do instance="$arg"; done
echo "$port" > '{port_file}'
socat "TCP-LISTEN:$port,bind=127.0.0.1,reuseaddr,fork" "TCP:{host}:{db_port}" &
relay=$!
trap 'kill $relay' EXIT TERM
until (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; do sleep 0.05; done
echo "2026/12/18 20:06:21 [$instance] Listening on 127.0.0.1:$port"
echo "2026/12/18 20:06:21 Connection test started"
echo "2026/12/18 20:06:21 Connection test passed"
wait $relay
"#,
                port_file = port_file.display(),
                host = target.host,
                db_port = target.port.unwrap_or(DEFAULT_PORT),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Postgres configured through PG* and socat on PATH"]
    fn live_cloud_sql_reaches_the_server_through_the_proxy_and_ends_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let target = live_config();
        let server = ServerConfig {
            // What Host says is the login and TLS name; the proxy is the way there.
            host: "localhost".into(),
            port: Some(5432),
            cloud_sql: Some(crate::db::CloudSqlTunnel {
                proxy: Some(stand_in_cloud_sql_proxy(dir.path(), &target)),
                ..crate::db::cloudsql::test_tunnel()
            }),
            ..target.clone()
        };
        // The port the server sees, read directly: a container's mapped port
        // is not the one the server listens on.
        let port_query = "SELECT inet_server_port()::text";
        let direct = Connection::open(&target)
            .expect("the direct connection should open")
            .query(port_query, Fetch::default())
            .expect("the direct query should run");
        let connection = Connection::open(&server).expect("connection should open");
        let result = connection
            .query(port_query, Fetch::default())
            .expect("the query should run through the proxy");
        assert_eq!(result.rows, direct.rows);

        let port: u16 = std::fs::read_to_string(dir.path().join("port"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(connection);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the proxy outlived its connection"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The compose database as a proxy beyond this machine reaches it, by its
    /// service name, which nothing here can resolve.
    fn live_proxied(proxy: crate::db::proxy::Proxy) -> ServerConfig {
        ServerConfig {
            host: "postgres".into(),
            port: Some(5432),
            proxy: Some(proxy),
            ..live_config()
        }
    }

    #[test]
    #[ignore = "requires the dev bastion and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_proxy_a_query_and_a_cancel_run_through_socks5() {
        let socks = crate::db::proxy::live_socks5();
        let connection =
            Connection::open(&live_proxied(socks.proxy.clone())).expect("connection should open");
        let sizes = connection
            .sizes()
            .expect("sizes should load through the proxy");
        assert!(sizes["public"].contains_key("accounts"));
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel request should send");
        });
        let error = connection
            .query("SELECT pg_sleep(30)", Fetch::default())
            .expect_err("the statement should be cancelled");
        assert!(error.message.contains("cancel"), "{}", error.message);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    #[test]
    #[ignore = "requires the dev HTTP proxy and Postgres configured through dbdelve_HTTP_PROXY_URL and PG*"]
    fn live_proxy_a_query_runs_through_http_connect() {
        let connection = Connection::open(&live_proxied(crate::db::proxy::live_http_connect()))
            .expect("connection should open");
        let result = connection
            .query("SELECT 1 AS one", Fetch::default())
            .expect("query should succeed");
        assert_eq!(result.rows, vec![vec![Some("1".into())]]);
    }

    #[test]
    #[ignore = "requires the dev HTTP proxy and Postgres configured through dbdelve_HTTP_PROXY_URL and PG*"]
    fn live_proxy_a_wrong_proxy_password_fails_with_the_proxy_s_reason() {
        let mut proxy = crate::db::proxy::live_http_connect();
        proxy.password = Some("not the password".into());
        let said = format!(
            "\nThe HTTP proxy {}:{} refused the username and password (401).",
            proxy.host, proxy.port
        );
        let Err(error) = Connection::open(&live_proxied(proxy)) else {
            panic!("a wrong proxy password connected");
        };
        assert!(error.message.ends_with(&said), "{}", error.message);
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_query_runs_over_the_socket_as_the_user_sudo_opens_it_as() {
        for alias in ["dbdelve-bastion", "dbdelve-inner"] {
            let connection = Connection::open(&live_socket(alias, Some("postgres")))
                .unwrap_or_else(|error| panic!("{alias}: {}", error.message));
            let result = connection
                .query(
                    "SELECT pg_catalog.inet_server_addr() IS NULL AS over_a_socket",
                    Fetch::default(),
                )
                .expect("query should succeed");
            assert_eq!(result.rows, vec![vec![Some("t".into())]], "{alias}");
            let sizes = connection
                .sizes()
                .expect("sizes should load through a bridge of their own");
            assert!(sizes["public"].contains_key("accounts"));
        }
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_cancel_reaches_the_server_over_the_socket() {
        let connection = Connection::open(&live_socket("dbdelve-bastion", Some("postgres")))
            .expect("connection should open");
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel request should send");
        });

        let error = connection
            .query("SELECT pg_sleep(30)", Fetch::default())
            .expect_err("the statement should be cancelled");
        assert!(error.message.contains("cancel"), "{}", error.message);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    // Where the test binary can stand in as ssh's askpass.
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_every_login_over_the_socket_is_given_the_key_passphrase() {
        let (ssh, _key) = crate::db::ssh::live_bastion_with_a_passphrase("socket", "correct horse");
        let server = ServerConfig {
            ssm: None,
            ssh: Some(ssh),
            ..live_socket("dbdelve-bastion", Some("postgres"))
        };
        let connection = Connection::open(&server).expect("connection should open");
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel request should send");
        });

        // The cancel is a login of its own.
        let error = connection
            .query("SELECT pg_sleep(30)", Fetch::default())
            .expect_err("the statement should be cancelled");
        assert!(error.message.contains("cancel"), "{}", error.message);
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_run_as_user_sudo_refuses_fails_with_sudo_s_reason() {
        let Err(error) = Connection::open(&live_socket("dbdelve-bastion", Some("root"))) else {
            panic!("sudo opened the socket as a user the bastion does not allow");
        };
        // Whether ssh is seen exiting before or after the driver's handshake
        // fails is a race, and either way names the bridge and sudo's reason.
        assert!(
            error.message.contains("SSH bridge through dbdelve-bastion")
                && error.message.contains("sudo: a password is required"),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_a_socket_directory_that_does_not_exist_fails_with_socat_s_reason() {
        let Err(error) = Connection::open(&ServerConfig {
            host: "/var/run/no-such-postgresql".into(),
            ..live_socket("dbdelve-bastion", Some("postgres"))
        }) else {
            panic!("a socket that does not exist connected");
        };
        assert!(
            error.message.contains("SSH bridge through dbdelve-bastion")
                && error.message.contains("No such file or directory"),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the dev bastions and Postgres configured through dbdelve_SSH_CONFIG and PG*"]
    fn live_ssh_dropping_a_connection_ends_every_ssh_it_started() {
        // The doubled slash names the same socket in a way no other test's
        // ssh does, so pgrep finds only this one's.
        let socket = "UNIX-CONNECT:/var/run//postgresql/";
        let running = || {
            std::process::Command::new("pgrep")
                .args(["-f", socket])
                .status()
                .unwrap()
                .success()
        };
        let connection = Connection::open(&ServerConfig {
            host: "/var/run//postgresql".into(),
            ..live_socket("dbdelve-bastion", Some("postgres"))
        })
        .expect("connection should open");
        connection.sizes().expect("sizes should load");
        assert!(running());

        drop(connection);

        let deadline = Instant::now() + Duration::from_secs(10);
        while running() {
            assert!(Instant::now() < deadline, "ssh outlived its connection");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_statement_timeout_stops_a_statement_that_outlasts_it() {
        let connection = Connection::open(&ServerConfig {
            statement_timeout: 1,
            ..live_config()
        })
        .expect("connection should open");

        let error = connection
            .query("SELECT pg_sleep(30)", Fetch::default())
            .expect_err("the statement should time out");
        assert!(error.message.contains("timeout"), "{}", error.message);
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_query_round_trip() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let result = connection
            .query(
                "SELECT * FROM (VALUES (1, 'alpha'), (2, NULL)) AS sample(id, label)",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["id", "label"]);
        // Types come from describing the statement, which the simple protocol
        // itself cannot answer for. `text` for the second column is the
        // server's own answer for an unadorned literal.
        assert_eq!(types(&result), vec![Some("int4"), Some("text")]);
        assert_eq!(
            result.rows,
            vec![
                vec![Some("1".into()), Some("alpha".into())],
                vec![Some("2".into()), None]
            ]
        );
        assert_eq!(result.bytes, 7);
        assert_eq!(result.rows_affected, Some(2));
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_a_row_limit_keeps_the_first_rows_and_counts_the_rest() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let capped = connection
            .query(
                "SELECT n FROM generate_series(1, 10) AS n",
                Fetch {
                    limit: Some(3),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        assert_eq!(
            capped.rows,
            vec![
                vec![Some("1".into())],
                vec![Some("2".into())],
                vec![Some("3".into())]
            ]
        );
        assert_eq!(capped.capped_from, Some(10));
        assert_eq!(capped.total_rows(), 10);

        // The cap is per result set: the last set is the one kept, and its
        // count starts over rather than carrying the first one's.
        let last = connection
            .query(
                "SELECT generate_series(1, 10); SELECT 1 AS one",
                Fetch {
                    limit: Some(3),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        assert_eq!(last.rows, vec![vec![Some("1".into())]]);
        assert_eq!(last.capped_from, None);

        // A statement after the capped one still ran: nothing was cut short.
        let after = connection
            .query("CREATE TEMP TABLE capped AS SELECT generate_series(1, 10) AS n; SELECT n FROM capped", Fetch { limit: Some(3), ..Fetch::default() })
            .expect("query should succeed");
        assert_eq!(after.capped_from, Some(10));
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_a_read_past_the_limit_is_stopped_rather_than_drained() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let started = Instant::now();
        let result = connection
            .query(
                // Far more rows than a drain could get through in the time
                // allowed below. In the select list, not `FROM`, where the
                // whole series is built before the first row is sent.
                "SELECT generate_series(1, 500000000) AS n",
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
        assert_eq!(result.capped_from, None);
        // Described like any single statement, though it never completed.
        assert_eq!(types(&result), vec![Some("int4")]);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());

        // The side session that answered is kept for the next run, not
        // reopened.
        let side_pid = |connection: &Connection| {
            connection
                .side
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|side| side.pid)
        };
        let first = side_pid(&connection).expect("the stop opened a side session");
        connection
            .query(
                "SELECT generate_series(1, 500000000) AS n",
                Fetch {
                    limit: Some(3),
                    reads_only: true,
                    ..Fetch::default()
                },
            )
            .unwrap();
        assert_eq!(side_pid(&connection), Some(first));
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_a_read_inside_the_users_transaction_is_drained_not_stopped() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection.query("BEGIN", Fetch::default()).unwrap();
        connection
            .query("CREATE TEMP TABLE kept AS SELECT 1 AS n", Fetch::default())
            .unwrap();
        let result = connection
            .query(
                "SELECT n FROM generate_series(1, 1000) AS n",
                Fetch {
                    limit: Some(3),
                    reads_only: true,
                    ..Fetch::default()
                },
            )
            .unwrap();

        assert_eq!(result.stopped, None);
        assert_eq!(result.capped_from, Some(1000));
        // A cancel would have aborted the transaction, and this with it.
        assert!(
            connection
                .query("SELECT n FROM kept", Fetch::default())
                .is_ok()
        );
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_a_read_of_a_table_the_users_transaction_locked_is_drained_not_hung() {
        let table = format!("dbdelve_locked_{}", std::process::id());
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                &format!("CREATE TABLE {table} AS SELECT generate_series(1, 1000) AS n"),
                Fetch::default(),
            )
            .unwrap();
        connection.query("BEGIN", Fetch::default()).unwrap();
        connection
            .query(
                &format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"),
                Fetch::default(),
            )
            .unwrap();

        // On a thread, so a regression fails the test instead of hanging it:
        // the describe aside waits on the lock this transaction holds.
        let (sender, receiver) = std::sync::mpsc::channel();
        let (reader, sql) = (connection.clone(), format!("SELECT n FROM {table}"));
        std::thread::spawn(move || {
            let feed = crate::db::Feed::default();
            let result = reader.query(
                &sql,
                Fetch {
                    limit: Some(3),
                    reads_only: true,
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            );
            let _ = sender.send(result);
        });
        let result = receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the read should not wait on the side session")
            .unwrap();

        assert_eq!(result.stopped, None);
        assert_eq!(result.capped_from, Some(1000));
        connection.query("COMMIT", Fetch::default()).unwrap();
        connection
            .query(&format!("DROP TABLE {table}"), Fetch::default())
            .unwrap();
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_a_stop_leaves_another_clients_read_on_a_pooled_process_alone() {
        let ours = Connection::open(&live_config()).expect("connection should open");
        let theirs = Connection::open(&live_config()).expect("connection should open");
        // What a transaction pooler does: the process this session was given
        // at connect is now running someone else's lone read.
        let pooled = Connection {
            pid: theirs.pid,
            ..ours.clone()
        };
        let sql = r"SELECT pg_sleep(3), 'it''s a \ '";
        let reader = std::thread::spawn({
            let theirs = theirs.clone();
            move || theirs.query(sql, Fetch::default())
        });
        let active = format!(
            "SELECT 1 FROM pg_catalog.pg_stat_activity
             WHERE pid = {} AND state = 'active'",
            theirs.pid.unwrap()
        );
        while ours
            .query(&active, Fetch::default())
            .unwrap()
            .rows
            .is_empty()
        {
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(!pooled.stop_at_limit("SELECT n FROM generate_series(1, 10) AS n"));
        // The same check does stop the process when the text is ours.
        assert!(pooled.stop_at_limit(sql));
        let error = reader.join().unwrap().expect_err("it was cancelled");
        assert!(error.message.contains("cancel"), "{}", error.message);
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_the_first_rows_fed_are_typed_on_a_cold_side_session_and_beside_each_other() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        // Run at once, the two share one side session: the second describe
        // waits its turn rather than being skipped.
        let runs: Vec<_> = (0..2)
            .map(|_| {
                let lane = connection.alongside().expect("lane should open");
                let feed = crate::db::Feed::default();
                let fed = feed.clone();
                let run = std::thread::spawn(move || {
                    lane.query(
                        "SELECT n FROM generate_series(1, 200000) AS n",
                        Fetch {
                            feed: Some(&fed),
                            ..Fetch::default()
                        },
                    )
                });
                (feed, run)
            })
            .collect();
        for (feed, run) in runs {
            let first = loop {
                let fed = feed.take();
                if !fed.rows.is_empty() || run.is_finished() {
                    break fed;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            run.join().unwrap().expect("query should succeed");
            assert!(!first.rows.is_empty());
            assert_eq!(first.columns[0].data_type.as_deref(), Some("int4"));
        }
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_fed_rows_are_shown_by_type_once_a_describe_aside_has_said() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let feed = crate::db::Feed::default();
        connection
            .query(
                // The sleep holds every row back until the describe on the
                // other connection has had time to answer.
                "SELECT n, ST_MakePoint(n, n) AS p FROM generate_series(1, 3) AS n, pg_sleep(1)",
                Fetch {
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        let fed = feed.take();

        let types: Vec<_> = fed.columns.iter().map(|c| c.data_type.as_deref()).collect();
        assert_eq!(types, vec![Some("int4"), Some("geometry")]);
        assert!(
            fed.rows[0]
                .get(1)
                .is_some_and(|cell| cell.starts_with("POINT")),
            "{:?}",
            fed.rows[0].get(1)
        );
    }

    #[test]
    #[ignore = "needs a live PostgreSQL server; see live_config"]
    fn live_a_fed_query_hands_its_kept_rows_to_the_feed_and_not_the_result() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let feed = crate::db::Feed::default();
        let result = connection
            .query(
                "SELECT n FROM generate_series(1, 10) AS n",
                Fetch {
                    limit: Some(3),
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        let fed = feed.take();

        assert!(result.rows.is_empty());
        assert_eq!(result.capped_from, Some(10));
        assert_eq!(fed.set, 1);
        assert_eq!(
            names(&QueryResult {
                columns: fed.columns,
                ..Default::default()
            }),
            vec!["n"]
        );
        assert_eq!(
            fed.rows,
            vec![
                vec![Some("1".into())],
                vec![Some("2".into())],
                vec![Some("3".into())]
            ]
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_the_databases_list_flags_the_one_connected_to() {
        let databases = Connection::open(&live_config())
            .expect("connection should open")
            .databases()
            .expect("databases should list");

        assert!(databases.names.contains(&"dbdelve_dev".to_string()));
        assert_eq!(databases.current.as_deref(), Some("dbdelve_dev"));
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_blank_database_lands_on_the_maintenance_database() {
        let databases = Connection::open(&ServerConfig {
            database: String::new(),
            ..live_config()
        })
        .expect("a blank database should connect")
        .databases()
        .expect("databases should list");

        assert_eq!(databases.current.as_deref(), Some("postgres"));
    }

    /// A database name no other run uses, so a test never drops one it did
    /// not create: `prefix`, then this process and the time.
    fn scratch_name(prefix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        format!("{prefix}_{}_{nanos}", std::process::id())
    }

    /// Creates `name` from `maintenance`, failing rather than dropping a
    /// database that already has the name, and only then arms its drop.
    fn create_scratch<'a>(
        maintenance: &'a crate::db::Connection,
        name: &str,
        at: &str,
    ) -> Scratch<'a> {
        let create = format!("CREATE DATABASE {name} TEMPLATE template0");
        maintenance
            .query(
                &create,
                &crate::db::CancelToken::default(),
                Fetch::default(),
            )
            .unwrap_or_else(|error| panic!("{at}: `{create}` failed: {error}"));
        Scratch(maintenance, name.to_string())
    }

    /// Drops the scratch database when the test ends, panicking or not, after
    /// ending every other session on it. Spelled for PostgreSQL 12, which the
    /// version-selected probes still run on: `DROP DATABASE ... WITH (FORCE)`
    /// is 13 and later. The results are ignored: the test's own failure is
    /// the one worth reading.
    struct Scratch<'a>(&'a crate::db::Connection, String);
    impl Drop for Scratch<'_> {
        fn drop(&mut self) {
            let name = &self.1;
            for sql in [
                format!(
                    "SELECT pg_catalog.pg_terminate_backend(pid) FROM pg_catalog.pg_stat_activity \
                     WHERE datname = '{name}' AND pid <> pg_catalog.pg_backend_pid()"
                ),
                format!("DROP DATABASE IF EXISTS {name}"),
            ] {
                let _ = self
                    .0
                    .query(&sql, &crate::db::CancelToken::default(), Fetch::default());
            }
        }
    }

    /// The extension carriers the Postgres deny-list names, run against the
    /// server with the Read-only hold armed. It works in a database of its own
    /// because the dev database is shared and an extension is database-wide,
    /// and it needs a role that can create a database and install an
    /// untrusted extension, which is a superuser on the compose server. The
    /// database is named for this run and dropped when the test ends; a run
    /// stopped by a signal leaves it behind, to drop by hand.
    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_extension_carriers_agree_with_the_server() {
        use crate::db::{CancelToken as Cancel, Connection as Any};
        use crate::sql;

        // Named for this run alone, and large objects live per database, so
        // nothing another scenario writes can collide with the oids below.
        let scratch_db = scratch_name("dbdelve_carriers_975");
        let at = "live_extension_carriers_agree_with_the_server";

        let maintenance = live_profile();
        // Declared after `maintenance` and before the scratch connection, so
        // it drops between them, after the scratch connection has closed.
        let _scratch = create_scratch(&maintenance, &scratch_db, at);
        let scratch = Any::Postgres(
            Connection::open(&ServerConfig {
                database: scratch_db.clone(),
                ..live_config()
            })
            .expect("the scratch database should open"),
        );

        let run = |sql: &str| {
            scratch
                .query(sql, &Cancel::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("{at}: `{sql}` failed: {error}"))
        };
        let install = |statement: &str| {
            scratch
                .query(statement, &Cancel::default(), Fetch::default())
                .unwrap_or_else(|error| {
                    panic!("{at}: `{statement}` failed, so its probe did not run: {error}")
                });
        };
        let rated = |sql: &str| sql::classify(Engine::Postgres, sql).mode;
        let above_a_read = |sql: &str| {
            assert!(
                rated(sql) > sql::Mode::ReadOnly,
                "{at}: `{sql}` is rated {:?}, which a Read-only profile would run",
                rated(sql)
            );
        };
        let hold = |on: bool| {
            scratch
                .set_read_only(on)
                .unwrap_or_else(|error| panic!("{at}: {error}"));
        };
        let canary = format!("INSERT INTO {scratch_db} (id) VALUES (975)");
        let refused = || {
            let error = scratch
                .query(&canary, &Cancel::default(), Fetch::default())
                .expect_err(&format!("{at}: the hold took a write it should refuse"));
            assert!(
                error.message.contains("read-only transaction"),
                "{at}: refused for another reason: {}",
                error.message
            );
        };
        // The control: rated a read, runs on the held session, and the hold
        // is still armed after it. Without it a server that refused
        // everything would pass.
        let controlled = || {
            let control = "SELECT current_setting('search_path')";
            assert_eq!(
                rated(control),
                sql::Mode::ReadOnly,
                "{at}: control `{control}`"
            );
            hold(true);
            run(control);
            refused();
            hold(false);
        };
        let cell = |result: &QueryResult| {
            result
                .rows
                .first()
                .and_then(|row| row.get(0))
                .unwrap_or_else(|| panic!("{at}: no value came back"))
                .to_string()
        };

        install("CREATE EXTENSION tablefunc");
        install("CREATE EXTENSION xml2");
        install("CREATE EXTENSION dblink");
        install("CREATE EXTENSION postgis");
        run(&format!("CREATE TABLE {scratch_db} (id int)"));

        // `crosstab` releasing the hold: the canary write is refused, the
        // carrier runs, and the same write then goes through.
        let disarm = "SELECT * FROM crosstab('select set_config(''default_transaction_read_only'', ''off'', false), ''a'', ''b''') AS t(r text, c text)";
        above_a_read(disarm);
        hold(true);
        refused();
        run(disarm);
        run(&canary);
        hold(false);
        controlled();
        run(&format!("DELETE FROM {scratch_db} WHERE id = 975"));

        // Every case arms the hold, runs, asserts, lowers the hold and runs
        // the control before the next begins, so the order of the cases
        // decides nothing. The objects live in the scratch database and go
        // with it, so there is no `lo_unlink`.
        let carried_write = |case: &str, write: &str, oid: u32| {
            let read_back = format!("SELECT convert_from(lo_get({oid}), 'UTF8')");
            above_a_read(write);
            hold(true);
            run(write);
            assert_eq!(
                cell(&run(&read_back)),
                "abc",
                "{at}: the object was not created through {case} under the hold: `{write}`"
            );
            hold(false);
            controlled();
        };

        // `crosstab` writing with nothing released.
        carried_write(
            "`crosstab`",
            "SELECT * FROM crosstab('select 1::text, ''a''::text, lo_from_bytea(975001, ''abc''::bytea)::text') AS t(r text, c text)",
            975001,
        );
        // `connectby` splices its relation argument into the query it runs.
        // The start value finds no child row, so the carried call runs once:
        // a second run would fail on the oid the first had just created.
        carried_write(
            "`connectby`",
            "SELECT * FROM connectby('(select 1 as k, 0 as p, lo_from_bytea(975002, ''abc''::bytea) as o) q', 'k', 'p', '0', 0) AS t(k int, p int, level int)",
            975002,
        );
        // `xpath_table` splices its relation and criteria the same way.
        carried_write(
            "`xpath_table`",
            "SELECT * FROM xpath_table('id', 'doc', '(select 1 as id, (select lo_from_bytea(975003, ''abc''::bytea))::text as doc) s', '/r/a', 'true') AS t(id int, a text)",
            975003,
        );
        // PostGIS's `st_findextent` concatenates its column argument inside
        // double quotes with no escaping, so a quote in the argument closes
        // the identifier and what follows is SQL. It is declared STABLE, so
        // its `EXECUTE` runs in SPI's read-only mode, which refuses DML and
        // none of the listed functions. Listed only because this write read
        // back as `abc` with the hold armed.
        carried_write(
            "`st_findextent`",
            "SELECT st_findextent('t', 'a\") AS extent FROM (select lo_from_bytea(975004, ''abc''::bytea), null::geometry AS a) AS q --')",
            975004,
        );

        // The catalog is the authority on what an extension owns. A name that
        // neither list knows fails here by name, which is the point rather
        // than a flake: a later version added a function, and what it does is
        // a decision. An empty answer or one missing a carrier fails too, so
        // a server without the extension cannot satisfy the pin. The names are
        // inlined because `query` binds nothing.
        let owned = |extension: &str, shape: &str| -> Vec<String> {
            run(&format!(
                "SELECT DISTINCT p.proname FROM pg_catalog.pg_proc p \
                 JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_proc'::regclass \
                 AND d.objid = p.oid AND d.deptype = 'e' \
                 JOIN pg_catalog.pg_extension e ON e.oid = d.refobjid \
                 JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
                 WHERE e.extname = '{extension}' AND ({shape}) ORDER BY 1"
            ))
            .rows
            .iter()
            .filter_map(|row| row.get(0).map(str::to_string))
            .collect()
        };
        let listed = Engine::Postgres.spec().sql.denied_functions;
        let pin = |extension: &str, shape: &str, carriers: &[&str], carved_out: &[&str]| {
            let members = owned(extension, shape);
            assert!(
                !members.is_empty(),
                "{at}: the catalog lists no function owned by {extension}"
            );
            for carrier in carriers {
                assert!(
                    members.iter().any(|name| name == carrier),
                    "{at}: {extension} does not own `{carrier}`: {members:?}"
                );
                assert!(
                    listed.contains(carrier),
                    "{at}: `{carrier}` is a carrier owned by {extension} and is not on the deny-list"
                );
            }
            let unknown: Vec<_> = members
                .iter()
                .filter(|name| {
                    !listed.contains(&name.as_str()) && !carved_out.contains(&name.as_str())
                })
                .collect();
            assert!(
                unknown.is_empty(),
                "{at}: functions owned by {extension} on neither the deny-list nor the carve-out: {unknown:?}"
            );
        };

        // Measured against Postgres 15.13 (Debian 15.13-1.pgdg110+1) with
        // `tablefunc` 1.0: 6 distinct names, 5 of them carriers above. A
        // member a later version adds fails here by name, provided the server
        // tested is that later version.
        pin(
            "tablefunc",
            "TRUE",
            &[
                "crosstab",
                "crosstab2",
                "crosstab3",
                "crosstab4",
                "connectby",
            ],
            &[
                // Returns rows of normally distributed random numbers from
                // its numeric arguments and runs no SQL text.
                "normal_rand",
            ],
        );
        // Measured against the same server with `xml2` 1.1: 9 distinct
        // names, one a carrier. Every other member takes a document and an
        // XPath expression or stylesheet as strings and returns a value
        // computed from them. None runs SQL text.
        pin(
            "xml2",
            "TRUE",
            &["xpath_table"],
            &[
                // Checks that a string is well-formed XML.
                "xml_valid",
                // Escapes the characters XML reserves in a string.
                "xml_encode_special_chars",
                // Evaluate an XPath expression against a document string and
                // return the result as text, a node set, a number, a boolean
                // or a list.
                "xpath_string",
                "xpath_nodeset",
                "xpath_number",
                "xpath_bool",
                "xpath_list",
                // Applies a stylesheet to a document string and runs no SQL
                // text.
                "xslt_process",
            ],
        );
        // Measured against the same server with `dblink` 1.2: 21 distinct
        // names, six of them carriers. No live case: what these run, they run
        // in a second session the local hold never covered, so a differential
        // against the hold would prove nothing about them. Their listing
        // rests on the catalog and the install script. The carve-outs either
        // act only on a connection or cursor that a listed call opened, which
        // may have been opened before the profile was lowered to Read-only,
        // or build or report text and run none.
        pin(
            "dblink",
            "TRUE",
            &[
                "dblink",
                "dblink_exec",
                "dblink_connect",
                "dblink_connect_u",
                "dblink_send_query",
                "dblink_open",
            ],
            &[
                // Return statement text built from a relation's key columns
                // and values. They run nothing.
                "dblink_build_sql_delete",
                "dblink_build_sql_insert",
                "dblink_build_sql_update",
                // Act on a named connection or cursor that a listed call
                // opened: cancel its running query, close its cursor, fetch
                // from its cursor, collect the result of its sent query.
                "dblink_cancel_query",
                "dblink_close",
                "dblink_fetch",
                "dblink_get_result",
                "dblink_disconnect",
                // Report on a connection: its state, its last error, its
                // pending notifications, and which connections are open.
                "dblink_is_busy",
                "dblink_error_message",
                "dblink_get_notify",
                "dblink_get_connections",
                // Returns the text of the session's own current query.
                "dblink_current_query",
                // Reads a local relation's primary-key columns from the
                // catalog.
                "dblink_get_pkey",
                // Checks the options of a foreign server definition when the
                // server is created.
                "dblink_fdw_validator",
            ],
        );
        // PostGIS 3.5.2 (`pg_extension.extversion`) owns 563 distinct
        // function names. The probe asks for the ones written in SQL or
        // PL/pgSQL whose source runs `EXECUTE`, and returned 7: `st_findextent`
        // above and the six carved out below. Its boundary is that shape: a C
        // member that runs text is outside it, and the PostGIS extensions the
        // dev server does not install (`postgis_raster`, `postgis_topology`,
        // `postgis_tiger_geocoder`, `postgis_sfcgal`) were neither installed
        // nor surveyed here, so this is not a closure of PostGIS. A member a
        // later version adds in this shape fails here by name.
        pin(
            "postgis",
            "l.lanname IN ('plpgsql', 'sql') AND p.prosrc ~* 'execute'",
            &["st_findextent"],
            &[
                // Each of these splices its arguments through `quote_ident`,
                // `quote_literal` or `format`'s `%I`, so a quote in an
                // argument stays inside the identifier or literal, and each
                // runs DDL or a catalog lookup that the hold refuses.
                "addgeometrycolumn",
                "dropgeometrycolumn",
                "dropgeometrytable",
                "populate_geometry_columns",
                // Runs `CREATE EXTENSION` and `ALTER EXTENSION` for the
                // installed PostGIS extensions, with each name through `%I`.
                "postgis_extensions_upgrade",
                // Alters a constraint and updates a column through
                // `quote_ident`; its new SRID is an integer.
                "updategeometrysrid",
            ],
        );
    }

    /// Every function `adminpack` owns, pinned against the Postgres deny and
    /// egress lists with no carve-outs. It works in a database of its own
    /// because the dev database is shared and an extension is installed per
    /// database, and it needs the same kind of role as
    /// [`live_extension_carriers_agree_with_the_server`], one that can create a
    /// database and install an extension. The expected names come from the
    /// PostgreSQL 16 documentation for `adminpack`, not from a run against a
    /// server. A member a later version adds fails here by name. The extension
    /// was removed in PostgreSQL 17, so on that server and later the test
    /// asserts it is not offered.
    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_every_function_adminpack_owns_is_on_the_deny_or_egress_list() {
        use crate::db::{CancelToken as Cancel, Connection as Any};

        let scratch_db = scratch_name("dbdelve_adminpack");
        let at = "live_every_function_adminpack_owns_is_on_the_deny_or_egress_list";
        let maintenance = live_profile();
        let ask = |connection: &Any, sql: &str| {
            connection
                .query(sql, &Cancel::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("{at}: `{sql}` failed: {error}"))
        };
        let first_cell = |result: &QueryResult| {
            result
                .rows
                .first()
                .and_then(|row| row.get(0))
                .map(str::to_string)
        };

        let version = first_cell(&ask(
            &maintenance,
            "SELECT current_setting('server_version_num')",
        ))
        .and_then(|text| text.parse::<u32>().ok())
        .unwrap_or_else(|| panic!("{at}: the server did not report a version number"));
        if version >= 170000 {
            let offered = ask(
                &maintenance,
                "SELECT name FROM pg_catalog.pg_available_extensions WHERE name = 'adminpack'",
            );
            assert!(
                offered.rows.is_empty(),
                "{at}: a server of version {version} offers adminpack, which 17 removed"
            );
            return;
        }

        // Declared after `maintenance` and before the scratch connection, so
        // it drops between them, after the scratch connection has closed.
        let _scratch = create_scratch(&maintenance, &scratch_db, at);
        let scratch = Any::Postgres(
            Connection::open(&ServerConfig {
                database: scratch_db.clone(),
                ..live_config()
            })
            .expect("the scratch database should open"),
        );

        ask(&scratch, "CREATE EXTENSION adminpack");
        let members: Vec<String> = ask(
            &scratch,
            "SELECT DISTINCT p.proname FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_proc'::regclass \
             AND d.objid = p.oid AND d.deptype = 'e' \
             JOIN pg_catalog.pg_extension e ON e.oid = d.refobjid \
             WHERE e.extname = 'adminpack' ORDER BY 1",
        )
        .rows
        .iter()
        .filter_map(|row| row.get(0).map(str::to_string))
        .collect();

        assert!(
            !members.is_empty(),
            "{at}: the catalog lists no function owned by adminpack"
        );
        for expected in [
            "pg_file_write",
            "pg_file_rename",
            "pg_file_unlink",
            "pg_file_sync",
            "pg_logdir_ls",
        ] {
            assert!(
                members.iter().any(|name| name == expected),
                "{at}: adminpack does not own `{expected}`: {members:?}"
            );
        }
        let sql = &Engine::Postgres.spec().sql;
        let unlisted: Vec<_> = members
            .iter()
            .filter(|name| {
                !sql.denied_functions.contains(&name.as_str())
                    && !sql.egress_functions.contains(&name.as_str())
            })
            .collect();
        assert!(
            unlisted.is_empty(),
            "{at}: functions owned by adminpack on neither the deny-list nor the egress list: {unlisted:?}"
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_the_type_probe_leaves_an_open_transaction_alone() {
        // Postgres refuses to prepare more than one statement at a time, and a
        // refused `Parse` aborts the transaction it arrives in. Describing
        // before running therefore killed a selection the simple protocol
        // handles fine, and reported every later failure as "current
        // transaction is aborted" instead of its own cause.
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query("BEGIN", Fetch::default())
            .expect("BEGIN should succeed");

        let result = connection
            .query("SELECT 1 AS a; SELECT 2 AS b", Fetch::default())
            .expect("a multi-statement selection must survive an open transaction");

        assert_eq!(names(&result), vec!["b"]);
        // Undescribable, so untyped -- but the transaction is still open.
        assert_eq!(types(&result), vec![None]);

        let error = connection
            .query("SELECT * FROM no_such_relation", Fetch::default())
            .unwrap_err();

        assert!(
            error.message.contains("no_such_relation"),
            "an error must report its own cause: {}",
            error.message
        );
        connection
            .query("ROLLBACK", Fetch::default())
            .expect("ROLLBACK should succeed");
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_multi_statement_selection_keeps_one_result_shape() {
        // `assemble` cannot be unit-tested -- SimpleQueryRow and SimpleColumn
        // have no public constructor -- so the ragged-rows panic is guarded
        // here. Before the RowDescription arm existed this produced 3 columns
        // against a 1-cell row, and the grid aborted the process painting it.
        let connection = Connection::open(&live_config()).expect("connection should open");

        let result = connection
            .query(
                "SELECT 1 AS a, 2 AS b, 3 AS c; SELECT 4 AS d",
                Fetch::default(),
            )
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
            .query("SELECT 1 AS id, 'x' AS label WHERE false", Fetch::default())
            .expect("query should succeed");

        assert_eq!(names(&empty), vec!["id", "label"]);
        assert!(empty.rows.is_empty());
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_single_table_select_is_editable_by_its_primary_key() {
        // The whole point of the widened probe: the grid holds names the user
        // chose, in the order they asked for, and an UPDATE needs the table's
        // own names and the key's position among them.
        let result = Connection::open(&live_config())
            .expect("connection should open")
            .query("SELECT name, id FROM accounts", Fetch::default())
            .expect("query should succeed");
        let edit = result.edit.expect("accounts has a primary key");

        assert_eq!(edit.schema, "public");
        assert_eq!(edit.table, "accounts");
        assert_eq!(
            edit.columns,
            vec![Some("name".to_string()), Some("id".to_string())]
        );
        assert_eq!(edit.keys, vec![1]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_an_aliased_or_computed_column_reports_what_the_table_calls_it() {
        // An alias is the one case where the result's own column name is a lie
        // about the table, and an expression has no name in the table at all.
        let result = Connection::open(&live_config())
            .expect("connection should open")
            .query(
                "SELECT id AS ident, upper(name) AS shouted, name FROM accounts",
                Fetch::default(),
            )
            .expect("query should succeed");
        let edit = result.edit.expect("accounts has a primary key");

        assert_eq!(
            edit.columns,
            vec![Some("id".to_string()), None, Some("name".to_string())]
        );
        assert_eq!(edit.keys, vec![0]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_join_or_an_aggregate_is_not_editable() {
        // Two tables, or no table: either way the row on screen is not a row
        // of anything dbdelve could write back to.
        let connection = Connection::open(&live_config()).expect("connection should open");

        for sql in [
            "SELECT accounts.id, locations.name
             FROM accounts JOIN locations ON locations.id = accounts.id",
            "SELECT plan, count(*) FROM accounts GROUP BY plan",
            "SELECT 1 AS one",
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

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_select_omitting_the_key_is_not_editable() {
        // Nothing in this result set identifies which account a row is.
        let result = Connection::open(&live_config())
            .expect("connection should open")
            .query("SELECT name, email FROM accounts", Fetch::default())
            .expect("query should succeed");

        assert!(result.edit.is_none());
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_generated_column_of_a_table_without_a_primary_key_is_matched_and_never_set() {
        // A generated column cannot be written, so it is still matched on but
        // named in `fixed`, and the write leaves it out.
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                "CREATE TEMP TABLE dbdelve_generated (value integer, \
                 doubled integer GENERATED ALWAYS AS (value * 2) STORED, label text)",
                Fetch::default(),
            )
            .expect("the temporary table should be created");

        let result = connection
            .query(
                "SELECT label, value, doubled FROM dbdelve_generated",
                Fetch::default(),
            )
            .expect("query should succeed");

        let edit = result.edit.expect("every column is of a listed type");
        assert_eq!(edit.keys, [1, 2, 0]);
        assert_eq!(
            edit.row_match,
            crate::db::RowMatch::EveryColumn { fixed: vec![2] }
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_table_without_a_primary_key_is_edited_by_every_column() {
        // There is no predicate that names one of two identical rows, so the
        // rows are named by every value and a write is counted.
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                "CREATE TEMP TABLE dbdelve_unkeyed (value integer, label text)",
                Fetch::default(),
            )
            .expect("the temporary table should be created");

        let result = connection
            .query("SELECT label, value FROM dbdelve_unkeyed", Fetch::default())
            .expect("query should succeed");

        let edit = result.edit.expect("both columns are of a listed type");
        assert_eq!(edit.keys, [1, 0]);
        assert_eq!(
            edit.row_match,
            crate::db::RowMatch::EveryColumn { fixed: vec![] }
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_relation_lists_every_key_that_points_at_it_whole() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let keys = |relation: &str| {
            connection
                .references("public", relation)
                .expect("references should load")
        };

        assert!(keys("accounts").contains(&IncomingKey {
            schema: "public".into(),
            table: "orders".into(),
            columns: vec!["account_id".into()],
            referenced_columns: vec!["id".into()],
        }));
        assert!(keys("orders").contains(&IncomingKey {
            schema: "public".into(),
            table: "order_items".into(),
            columns: vec!["order_account_id".into(), "order_number".into()],
            referenced_columns: vec!["account_id".into(), "number".into()],
        }));
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_export_ddl_adds_foreign_keys_after_the_rows() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let setup = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .expect("the fixture statements should run");
        };
        setup(
            "DROP TABLE IF EXISTS dbdelve_test_export_child; \
             DROP TABLE IF EXISTS dbdelve_test_export_parent; \
             CREATE TABLE dbdelve_test_export_parent (id bigint PRIMARY KEY); \
             CREATE TABLE dbdelve_test_export_child (id bigint PRIMARY KEY, parent_id bigint, \
                 CONSTRAINT dbdelve_test_export_fk FOREIGN KEY (parent_id) \
                     REFERENCES dbdelve_test_export_parent (id))",
        );
        let exported = connection.export_ddl("public", "dbdelve_test_export_child");
        setup("DROP TABLE dbdelve_test_export_child; DROP TABLE dbdelve_test_export_parent");
        let exported = exported.expect("the table's DDL should load");

        assert!(
            !exported.create.contains("FOREIGN KEY"),
            "{}",
            exported.create
        );
        assert_eq!(
            exported.foreign_keys.len(),
            1,
            "{:?}",
            exported.foreign_keys
        );
        assert!(exported.foreign_keys[0].starts_with(
            "ALTER TABLE \"public\".\"dbdelve_test_export_child\" \
             ADD CONSTRAINT \"dbdelve_test_export_fk\" FOREIGN KEY"
        ));
        setup("CREATE TABLE dbdelve_test_export_parent (id bigint PRIMARY KEY)");
        let replayed = connection.query(
            &format!("{}\n{}", exported.create, exported.foreign_keys.join("\n")),
            Fetch::default(),
        );
        setup(
            "DROP TABLE IF EXISTS dbdelve_test_export_child; DROP TABLE dbdelve_test_export_parent",
        );
        replayed.expect("the table and its key should run on the server");
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_sequences_bring_serial_and_identity_back_to_where_they_were() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let setup = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .expect("the fixture statements should run");
        };
        let drop = "DROP TABLE IF EXISTS dbdelve_test_seq_serial; \
                    DROP TABLE IF EXISTS dbdelve_test_seq_identity";
        setup(drop);
        setup(
            "CREATE TABLE dbdelve_test_seq_serial (id serial PRIMARY KEY); \
             CREATE TABLE dbdelve_test_seq_identity (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY); \
             INSERT INTO dbdelve_test_seq_serial DEFAULT VALUES; \
             INSERT INTO dbdelve_test_seq_serial DEFAULT VALUES; \
             INSERT INTO dbdelve_test_seq_serial DEFAULT VALUES; \
             INSERT INTO dbdelve_test_seq_identity DEFAULT VALUES; \
             INSERT INTO dbdelve_test_seq_identity DEFAULT VALUES; \
             INSERT INTO dbdelve_test_seq_identity DEFAULT VALUES",
        );
        let tables = [
            "dbdelve_test_seq_serial".to_string(),
            "dbdelve_test_seq_identity".to_string(),
        ];
        let sequences = connection.export_sequences("public", &tables);
        setup(drop);
        let sequences = sequences.expect("the sequences should load");

        assert_eq!(
            sequences.before_tables.len(),
            1,
            "{:?}",
            sequences.before_tables
        );
        assert!(sequences.before_tables[0].starts_with(
            "CREATE SEQUENCE \"public\".\"dbdelve_test_seq_serial_id_seq\" AS integer INCREMENT BY 1"
        ));
        assert_eq!(sequences.identity.len(), 1, "{:?}", sequences.identity);
        assert!(sequences.identity[0].starts_with(
            "ALTER TABLE \"public\".\"dbdelve_test_seq_identity\" ALTER COLUMN \"id\" SET INCREMENT BY 1"
        ));
        // Each `setval` carries the 3 the rows reached.
        assert_eq!(sequences.values.len(), 2, "{:?}", sequences.values);
        assert!(
            sequences
                .values
                .iter()
                .all(|sql| sql.contains(", 3, true);"))
        );
        assert_eq!(
            sequences.owned_by,
            vec![
                "ALTER SEQUENCE \"public\".\"dbdelve_test_seq_serial_id_seq\" \
                 OWNED BY \"public\".\"dbdelve_test_seq_serial\".\"id\";"
                    .to_string()
            ]
        );

        // The proof is the server: replay it into emptied tables and the next
        // value carries on after the rows that were there.
        setup(&sequences.before_tables.join("\n"));
        setup(
            "CREATE TABLE dbdelve_test_seq_serial (id integer PRIMARY KEY DEFAULT \
                 nextval('public.dbdelve_test_seq_serial_id_seq')); \
             CREATE TABLE dbdelve_test_seq_identity (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY)",
        );
        setup(&sequences.values.join("\n"));
        setup(&sequences.owned_by.join("\n"));
        let next = |table: &str| {
            connection
                .query(
                    &format!("INSERT INTO {table} DEFAULT VALUES RETURNING id"),
                    Fetch::default(),
                )
                .map(|result| {
                    result
                        .rows
                        .first()
                        .and_then(|row| row.get(0).map(str::to_string))
                })
        };
        let serial = next("dbdelve_test_seq_serial");
        let identity = next("dbdelve_test_seq_identity");
        setup(drop);
        assert_eq!(serial.expect("serial inserts"), Some("4".to_string()));
        assert_eq!(identity.expect("identity inserts"), Some("4".to_string()));
    }

    #[test]
    #[ignore = "needs the dev Postgres"]
    fn live_a_sequence_whose_next_value_is_not_taken_is_set_where_it_stands() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let setup = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .expect("the fixture statements should run");
        };
        // The catalog shows both a NULL `last_value`: one never used, and one
        // `setval(…, false)` put at 50 for its next value.
        setup(
            "DROP TABLE IF EXISTS dbdelve_test_seq_unused; \
             DROP TABLE IF EXISTS dbdelve_test_seq_reset; \
             CREATE TABLE dbdelve_test_seq_unused (id serial PRIMARY KEY); \
             CREATE TABLE dbdelve_test_seq_reset (id serial PRIMARY KEY); \
             SELECT setval('dbdelve_test_seq_reset_id_seq', 50, false)",
        );
        let sequences = connection.export_sequences(
            "public",
            &[
                "dbdelve_test_seq_reset".to_string(),
                "dbdelve_test_seq_unused".to_string(),
            ],
        );
        setup("DROP TABLE dbdelve_test_seq_unused; DROP TABLE dbdelve_test_seq_reset");
        let sequences = sequences.expect("the sequences should load");

        assert_eq!(sequences.values.len(), 2, "{:?}", sequences.values);
        assert!(
            sequences.values[0].ends_with(", 50, false);"),
            "{:?}",
            sequences.values
        );
        assert!(
            sequences.values[1].ends_with(", 1, false);"),
            "{:?}",
            sequences.values
        );
    }

    #[test]
    #[ignore = "needs the dev Postgres"]
    fn live_an_unreadable_sequence_is_named_not_set_to_start() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let setup = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .expect("the fixture statements should run");
        };
        // `GRANT SELECT ON ALL TABLES` leaves the sequences out, so a role
        // granted that reads every row and no sequence: the catalog shows it a
        // NULL `last_value`, as it does a sequence never used.
        setup(
            "DROP TABLE IF EXISTS dbdelve_test_seq_hidden; \
             DROP ROLE IF EXISTS dbdelve_test_no_sequences; \
             CREATE ROLE dbdelve_test_no_sequences; \
             CREATE TABLE dbdelve_test_seq_hidden (id serial PRIMARY KEY); \
             INSERT INTO dbdelve_test_seq_hidden DEFAULT VALUES; \
             GRANT SELECT ON dbdelve_test_seq_hidden TO dbdelve_test_no_sequences; \
             SET ROLE dbdelve_test_no_sequences",
        );
        let sequences =
            connection.export_sequences("public", &["dbdelve_test_seq_hidden".to_string()]);
        setup(
            "RESET ROLE; DROP TABLE dbdelve_test_seq_hidden; \
             DROP ROLE dbdelve_test_no_sequences",
        );
        let sequences = sequences.expect("the sequences should load");

        assert_eq!(
            sequences.unreadable,
            vec!["\"public\".\"dbdelve_test_seq_hidden_id_seq\"".to_string()]
        );
        assert!(sequences.values.is_empty(), "{:?}", sequences.values);
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_the_ddl_of_a_table_and_a_view_reads_back_as_their_create_statements() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_ddl; \
                 CREATE TABLE dbdelve_test_ddl (id bigint, note text DEFAULT 'x') \
                     PARTITION BY RANGE (id); \
                 CREATE INDEX dbdelve_test_ddl_note ON dbdelve_test_ddl (note)",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let partitioned =
            connection.ddl("public", "dbdelve_test_ddl", RelationKind::PartitionedTable);
        connection
            .query("DROP TABLE dbdelve_test_ddl", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let table = connection
            .ddl("public", "accounts", RelationKind::Table)
            .expect("the table's DDL should load");
        let view = connection
            .ddl("public", "account_overview", RelationKind::View)
            .expect("the view's DDL should load");

        assert!(
            table.starts_with(
                "CREATE TABLE \"public\".\"accounts\" (\n    \
                 \"id\" bigint GENERATED ALWAYS AS IDENTITY NOT NULL,"
            ),
            "{table}"
        );
        assert!(table.contains("PRIMARY KEY (id)"), "{table}");
        assert!(!table.contains("CREATE UNIQUE INDEX"), "{table}");
        assert_eq!(
            partitioned.expect("the partitioned table's DDL should load"),
            "CREATE TABLE \"public\".\"dbdelve_test_ddl\" (\n    \"id\" bigint,\n    \
             \"note\" text DEFAULT 'x'::text\n) PARTITION BY RANGE (id);\n\
             CREATE INDEX dbdelve_test_ddl_note ON ONLY public.dbdelve_test_ddl \
             USING btree (note);"
        );
        assert!(
            view.starts_with("CREATE VIEW \"public\".\"account_overview\" AS\n"),
            "{view}"
        );
        assert!(view.ends_with(';') && !view.ends_with(";;"), "{view}");
        assert_eq!(
            connection
                .ddl("public", "dbdelve_test_ddl_missing", RelationKind::Table)
                .unwrap_err()
                .message,
            "public has no relation dbdelve_test_ddl_missing."
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_the_ddl_of_a_generated_column_a_checked_view_and_a_materialized_view_runs_again() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let objects = [
            ("dbdelve_test_ddl_generated", RelationKind::Table),
            ("dbdelve_test_ddl_checked", RelationKind::View),
            (
                "dbdelve_test_ddl_materialized",
                RelationKind::MaterializedView,
            ),
        ];
        let ddl = || {
            objects
                .iter()
                .map(|(name, kind)| connection.ddl("public", name, *kind))
                .collect::<Result<Vec<_>, _>>()
        };
        let drop = "DROP TABLE IF EXISTS dbdelve_test_ddl_generated CASCADE";
        connection
            .query(
                &format!(
                    "{drop}; \
                 CREATE TABLE dbdelve_test_ddl_generated (a int, \
                     twice int GENERATED ALWAYS AS (a * 2) STORED, \
                     CONSTRAINT dbdelve_test_ddl_generated_a CHECK (a > 0)); \
                 CREATE INDEX dbdelve_test_ddl_generated_a ON dbdelve_test_ddl_generated (a); \
                 CREATE VIEW dbdelve_test_ddl_checked WITH (security_barrier) AS \
                     SELECT a FROM dbdelve_test_ddl_generated WHERE a > 1 WITH LOCAL CHECK OPTION; \
                 CREATE MATERIALIZED VIEW dbdelve_test_ddl_materialized AS \
                     SELECT a FROM dbdelve_test_ddl_generated; \
                 CREATE INDEX dbdelve_test_ddl_materialized_a ON dbdelve_test_ddl_materialized (a)"
                ),
                Fetch::default(),
            )
            .expect("the fixtures should be created");
        let written = ddl();
        let rerun = written.as_ref().map_err(Clone::clone).and_then(|written| {
            connection.query(drop, Fetch::default())?;
            connection.query(&written.join("\n"), Fetch::default())?;
            ddl()
        });
        connection
            .query(drop, Fetch::default())
            .expect("the fixtures should be cleaned up");

        let written = written.expect("the DDL should load");
        assert_eq!(rerun.as_ref(), Ok(&written));
        let [table, view, materialized] = &written[..] else {
            unreachable!()
        };
        assert!(
            table.contains("\"twice\" integer GENERATED ALWAYS AS ((a * 2)) STORED,"),
            "{table}"
        );
        assert!(
            table.ends_with(
                "CREATE INDEX dbdelve_test_ddl_generated_a ON public.dbdelve_test_ddl_generated \
                 USING btree (a);"
            ),
            "{table}"
        );
        assert!(
            view.starts_with(
                "CREATE VIEW \"public\".\"dbdelve_test_ddl_checked\" \
                 WITH (security_barrier=true, check_option=local) AS\n"
            ),
            "{view}"
        );
        assert!(
            materialized.ends_with(
                ";\nCREATE INDEX dbdelve_test_ddl_materialized_a ON \
                 public.dbdelve_test_ddl_materialized USING btree (a);"
            ),
            "{materialized}"
        );
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_key_on_a_partitioned_table_is_listed_once_not_per_partition() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_referencing; \
                 CREATE TABLE dbdelve_test_referencing \
                     (account_id bigint REFERENCES accounts (id)) \
                     PARTITION BY RANGE (account_id); \
                 CREATE TABLE dbdelve_test_referencing_p1 \
                     PARTITION OF dbdelve_test_referencing FOR VALUES FROM (0) TO (500); \
                 CREATE TABLE dbdelve_test_referencing_p2 \
                     PARTITION OF dbdelve_test_referencing FOR VALUES FROM (500) TO (1000)",
                Fetch::default(),
            )
            .expect("the fixture tables should be created");

        let references = connection.references("public", "accounts");
        connection
            .query("DROP TABLE dbdelve_test_referencing", Fetch::default())
            .expect("the fixture tables should be cleaned up");
        let tables: Vec<String> = references
            .expect("references should load")
            .into_iter()
            .map(|reference| reference.table)
            .filter(|table| table.starts_with("dbdelve_test_referencing"))
            .collect();

        assert_eq!(tables, ["dbdelve_test_referencing"]);
    }

    #[test]
    #[ignore = "requires a local Postgres server configured through PG*"]
    fn live_a_composite_primary_key_reports_every_column_it_is_made_of() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                "CREATE TEMP TABLE dbdelve_composite (
                    left_id integer,
                    right_id integer,
                    label text,
                    PRIMARY KEY (left_id, right_id)
                )",
                Fetch::default(),
            )
            .expect("the temporary table should be created");

        let edit = connection
            .query(
                "SELECT label, right_id, left_id FROM dbdelve_composite",
                Fetch::default(),
            )
            .expect("query should succeed")
            .edit
            .expect("both key columns are in the result set");

        assert_eq!(edit.table, "dbdelve_composite");
        assert!(
            edit.schema.starts_with("pg_temp"),
            "a temporary table lives in a per-session schema: {}",
            edit.schema
        );
        // Result positions, in the key's own column order.
        assert_eq!(edit.keys, vec![2, 1]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_resolving_an_edit_target_leaves_an_open_transaction_alone() {
        // The edit target costs a second round trip, on the same connection,
        // inside whatever transaction the user has open. It must be as
        // harmless there as the type probe beside it.
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query("BEGIN", Fetch::default())
            .expect("BEGIN should succeed");

        assert!(
            connection
                .query("SELECT id FROM accounts", Fetch::default())
                .expect("query should succeed")
                .edit
                .is_some()
        );

        let error = connection
            .query("SELECT * FROM no_such_relation", Fetch::default())
            .unwrap_err();

        assert!(
            error.message.contains("no_such_relation"),
            "an error must report its own cause: {}",
            error.message
        );
        connection
            .query("ROLLBACK", Fetch::default())
            .expect("ROLLBACK should succeed");
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_structure_round_trip() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let structure = connection
            .structure("public", "accounts")
            .expect("structure should load");

        let id = structure
            .columns
            .iter()
            .find(|column| column.name == "id")
            .expect("accounts.id should exist");
        assert!(!id.nullable);
        assert_eq!(
            id.default.as_deref(),
            Some("GENERATED ALWAYS AS IDENTITY"),
            "an identity column has no pg_attrdef row to read"
        );
        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "email" && column.nullable)
        );
        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "email" && column.data_type == "text")
        );
        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition.starts_with("PRIMARY KEY"))
        );
        let kinds: Vec<_> = structure
            .indexes
            .iter()
            .map(|index| (index.name.as_str(), index.kind, index.columns.clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                (
                    "accounts_external_id_key",
                    IndexKind::Unique,
                    vec!["external_id".into()]
                ),
                ("accounts_pkey", IndexKind::Primary, vec!["id".into()]),
            ]
        );

        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_indexes; \
                 CREATE TABLE dbdelve_test_indexes (id bigint, email text, note text); \
                 CREATE INDEX dbdelve_test_indexes_partial \
                     ON dbdelve_test_indexes (lower(email), id DESC) INCLUDE (note) \
                     WHERE coalesce(note, 'a, b') <> ''",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let fixture = connection.structure("public", "dbdelve_test_indexes");
        connection
            .query("DROP TABLE dbdelve_test_indexes", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let index = &fixture.expect("structure should load").indexes[0];
        assert_eq!(index.kind, IndexKind::Plain);
        assert_eq!(index.columns, ["lower(email)", "id DESC"]);
        assert_eq!(
            index.predicate.as_deref(),
            Some("COALESCE(note, 'a, b'::text) <> ''::text")
        );
        assert!(index.definition.contains("INCLUDE (note)"), "{index:?}");
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_catalog_round_trip() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let mut catalog = connection.catalog().expect("catalog should load");
        catalog.merge(connection.routines().expect("routines should load"));
        let public = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "public")
            .expect("public schema should exist");

        assert!(
            public
                .relations
                .iter()
                .any(|relation| relation.name == "accounts" && relation.kind == RelationKind::Table)
        );
        assert!(public.relations.iter().any(|relation| {
            relation.name == "account_overview" && relation.kind == RelationKind::View
        }));
        assert!(
            public
                .relations
                .iter()
                .all(|relation| relation.size.is_none()),
            "sizes arrive separately"
        );

        assert!(
            public
                .routines
                .iter()
                .any(|routine| routine.name == "account_label"
                    && routine.kind == RoutineKind::Function),
            "the database's own routines must be listed"
        );
        // PostGIS installs ~750 routines into `public`. None of them belong in
        // a sidebar listing what the user wrote.
        assert!(
            !public
                .routines
                .iter()
                .any(|routine| routine.name.starts_with("st_")
                    || routine.name.starts_with("_postgis")),
            "extension-owned routines must not be listed"
        );

        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_partitioned; \
                 CREATE TABLE dbdelve_test_partitioned (id integer NOT NULL) \
                     PARTITION BY RANGE (id); \
                 CREATE TABLE dbdelve_test_partitioned_p1 \
                     PARTITION OF dbdelve_test_partitioned FOR VALUES FROM (0) TO (500); \
                 CREATE TABLE dbdelve_test_partitioned_p2 \
                     PARTITION OF dbdelve_test_partitioned FOR VALUES FROM (500) TO (1000); \
                 INSERT INTO dbdelve_test_partitioned_p1 (id) SELECT generate_series(1, 10); \
                 INSERT INTO dbdelve_test_partitioned_p2 (id) SELECT generate_series(500, 505); \
                 ANALYZE dbdelve_test_partitioned; \
                 DROP TABLE IF EXISTS dbdelve_test_unanalyzed; \
                 CREATE TABLE dbdelve_test_unanalyzed (id integer NOT NULL); \
                 INSERT INTO dbdelve_test_unanalyzed (id) SELECT generate_series(1, 10)",
                Fetch::default(),
            )
            .expect("the fixture tables should be created");

        let sizes = connection.sizes().expect("sizes should load");
        assert!(sizes["public"].contains_key("accounts"));
        assert!(!sizes["public"].contains_key("account_overview"));

        assert!(
            sizes["public"].contains_key("dbdelve_test_partitioned"),
            "a partitioned table's size must be reported"
        );
        let of = |name: &str| sizes["public"][name];
        let partition_total = of("dbdelve_test_partitioned_p1").size.unwrap()
            + of("dbdelve_test_partitioned_p2").size.unwrap();
        assert_eq!(
            of("dbdelve_test_partitioned").size,
            Some(partition_total),
            "a partitioned table's size is the sum of its partitions"
        );
        assert_eq!(
            of("dbdelve_test_partitioned").rows,
            Some(16),
            "an analyzed partitioned table's estimate is the sum of its partitions'"
        );

        assert!(
            of("dbdelve_test_unanalyzed").size.unwrap_or(0) > 0,
            "a never-analyzed table with rows must not report 0 bytes"
        );
        assert_eq!(
            of("dbdelve_test_unanalyzed").rows,
            None,
            "a never-analyzed table has no estimate, not one of -1"
        );

        connection
            .query(
                "DROP TABLE dbdelve_test_partitioned; DROP TABLE dbdelve_test_unanalyzed",
                Fetch::default(),
            )
            .expect("the fixture tables should be cleaned up");

        catalog.set_sizes(&sizes);
        assert!(
            catalog
                .schemas
                .iter()
                .filter(|schema| schema.name == "public")
                .flat_map(|schema| &schema.relations)
                .any(|relation| relation.name == "accounts" && relation.size.is_some())
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_the_foreign_key_fixtures_are_seeded() {
        // The foreign-key tests have nothing to read unless the reseed that
        // added `orders`, `order_items` and the `archive` schema has actually
        // been applied.
        let connection = Connection::open(&live_config()).expect("connection should open");

        let items = connection
            .query(
                "SELECT count(*) AS rows_seeded FROM order_items",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(items.rows[0].get(0), Some("3"));

        let closed = connection
            .query(
                "SELECT count(*) AS rows_seeded FROM archive.closed_accounts",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(closed.rows[0].get(0), Some("2"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_composite_key_reports_one_column_per_key_position_in_order() {
        let structure = Connection::open(&live_config())
            .expect("connection should open")
            .structure("public", "order_items")
            .expect("structure should load");

        assert_eq!(
            structure.foreign_keys,
            vec![
                ForeignKey {
                    column: "order_account_id".to_string(),
                    referenced_schema: "public".to_string(),
                    referenced_table: "orders".to_string(),
                    referenced_column: "account_id".to_string(),
                },
                ForeignKey {
                    column: "order_number".to_string(),
                    referenced_schema: "public".to_string(),
                    referenced_table: "orders".to_string(),
                    referenced_column: "number".to_string(),
                },
            ],
            "conkey and confkey are parallel, and the pairing survives only in order"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_key_across_schemas_reports_the_schema_it_points_at() {
        let structure = Connection::open(&live_config())
            .expect("connection should open")
            .structure("archive", "closed_accounts")
            .expect("structure should load");

        assert_eq!(
            structure.foreign_keys,
            vec![ForeignKey {
                column: "account_id".to_string(),
                referenced_schema: "public".to_string(),
                referenced_table: "accounts".to_string(),
                referenced_column: "id".to_string(),
            }]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_relation_without_a_foreign_key_reports_none() {
        let structure = Connection::open(&live_config())
            .expect("connection should open")
            .structure("public", "accounts")
            .expect("structure should load");

        assert!(structure.foreign_keys.is_empty());
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_column_comment_reads_back_and_an_uncommented_column_has_none() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        connection
            .query(
                "DROP VIEW IF EXISTS dbdelve_test_comments_view; \
                 DROP TABLE IF EXISTS dbdelve_test_comments; \
                 CREATE TABLE dbdelve_test_comments (id bigint, note text); \
                 COMMENT ON COLUMN dbdelve_test_comments.id IS 'The row''s key'; \
                 COMMENT ON TABLE dbdelve_test_comments IS 'What was said'; \
                 CREATE VIEW dbdelve_test_comments_view AS SELECT 1 AS one; \
                 COMMENT ON VIEW dbdelve_test_comments_view IS 'città'",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let structure = connection.structure("public", "dbdelve_test_comments");
        let catalog = connection.catalog();
        connection
            .query(
                "DROP VIEW dbdelve_test_comments_view; DROP TABLE dbdelve_test_comments",
                Fetch::default(),
            )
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
            crate::db::table_comments(&catalog.expect("catalog should load"), "public"),
            [
                ("dbdelve_test_comments", Some("What was said")),
                ("dbdelve_test_comments_view", Some("città")),
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_type_named_as_the_boolean_is_not_read_as_one() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let drop = "DROP SCHEMA IF EXISTS dbdelve_test_booleans CASCADE";
        for statement in [
            drop,
            "CREATE SCHEMA dbdelve_test_booleans; \
             CREATE TYPE dbdelve_test_booleans.\"Boolean\" AS ENUM ('true', 'false', 'unknown'); \
             CREATE TYPE dbdelve_test_booleans.bool AS ENUM ('true', 'false'); \
             CREATE TYPE dbdelve_test_booleans.mood AS ENUM ('sad'); \
             CREATE TABLE dbdelve_test_booleans.t (done boolean, \
                 \"cased\" dbdelve_test_booleans.\"Boolean\", \
                 same dbdelve_test_booleans.bool, mood dbdelve_test_booleans.mood)",
        ] {
            connection
                .query(statement, Fetch::default())
                .expect("the fixture should be created");
        }
        let result = connection.query("SELECT * FROM dbdelve_test_booleans.t", Fetch::default());
        connection
            .query(drop, Fetch::default())
            .expect("the fixture should be cleaned up");
        let types: Vec<_> = result
            .expect("the table should read")
            .columns
            .into_iter()
            .map(|column| column.data_type.expect("a described type"))
            .collect();
        assert_eq!(types, ["bool", "\"Boolean\"", "\"bool\"", "mood"]);
        let boolean = |name: &String| Engine::Postgres.boolean_values(name).is_some();
        assert_eq!(
            types.iter().map(boolean).collect::<Vec<_>>(),
            [true, false, false, false]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_an_enum_reads_its_values_in_order_through_every_domain_and_an_array_offers_none() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let drop = "DROP TABLE IF EXISTS dbdelve_test_enums; \
                    DROP DOMAIN IF EXISTS dbdelve_test_mood_outer; \
                    DROP DOMAIN IF EXISTS dbdelve_test_mood_inner; \
                    DROP TYPE IF EXISTS \"dbdelve_test_Mood\"";
        connection
            .query(drop, Fetch::default())
            .expect("an earlier run's fixture should be dropped");
        connection
            .query(
                "CREATE TYPE \"dbdelve_test_Mood\" AS ENUM ('Sad', 'it''s ok', 'a, b'); \
                 ALTER TYPE \"dbdelve_test_Mood\" ADD VALUE 'first' BEFORE 'Sad'; \
                 CREATE DOMAIN dbdelve_test_mood_inner AS \"dbdelve_test_Mood\"; \
                 CREATE DOMAIN dbdelve_test_mood_outer AS dbdelve_test_mood_inner; \
                 CREATE TABLE dbdelve_test_enums (id bigint, mood \"dbdelve_test_Mood\", \
                     inner_mood dbdelve_test_mood_inner, outer_mood dbdelve_test_mood_outer, \
                     moods \"dbdelve_test_Mood\"[], note text)",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let structure = connection.structure("public", "dbdelve_test_enums");
        connection
            .query(drop, Fetch::default())
            .expect("the fixture should be cleaned up");
        let values: Vec<String> = ["first", "Sad", "it's ok", "a, b"]
            .map(str::to_string)
            .into();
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
                ("mood".to_string(), values.clone()),
                ("inner_mood".to_string(), values.clone()),
                ("outer_mood".to_string(), values),
                ("moods".to_string(), vec![]),
                ("note".to_string(), vec![]),
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_comment_that_is_not_utf8_reads_with_a_replacement_and_keeps_the_tab() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        let drop = "DROP DATABASE IF EXISTS dbdelve_test_sql_ascii WITH (FORCE)";
        for statement in [
            drop,
            "CREATE DATABASE dbdelve_test_sql_ascii ENCODING 'SQL_ASCII' \
             LC_COLLATE 'C' LC_CTYPE 'C' TEMPLATE template0",
        ] {
            connection
                .query(statement, Fetch::default())
                .expect("the scratch database should be created");
        }
        let structure = connection
            .on_database("dbdelve_test_sql_ascii")
            .and_then(|scratch| {
                scratch.query(
                    "CREATE TABLE t (latin1 int, utf8 int); \
                     COMMENT ON COLUMN t.latin1 IS E'caff\\xe8'; \
                     COMMENT ON COLUMN t.utf8 IS 'città ✓'",
                    Fetch::default(),
                )?;
                scratch.structure("public", "t")
            });
        connection
            .query(drop, Fetch::default())
            .expect("the scratch database should be cleaned up");

        let comments: Vec<_> = structure
            .expect("a comment the server cannot send as UTF-8 should not fail the tab")
            .columns
            .into_iter()
            .map(|column| column.comment)
            .collect();
        assert_eq!(
            comments,
            [
                Some("caff\u{fffd}".to_string()),
                Some("città ✓".to_string())
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_a_table_comment_in_any_encoding_keeps_the_catalog() {
        let connection = Connection::open(&live_config()).expect("connection should open");
        for (encoding, database, shown) in [
            (
                "SQL_ASCII",
                "dbdelve_test_comment_ascii",
                "caff\u{fffd} \u{fffd}",
            ),
            ("WIN1252", "dbdelve_test_comment_win1252", "caffè \u{9d}"),
        ] {
            let drop = format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)");
            for statement in [
                drop.clone(),
                format!(
                    "CREATE DATABASE {database} ENCODING '{encoding}' \
                     LC_COLLATE 'C' LC_CTYPE 'C' TEMPLATE template0"
                ),
            ] {
                connection
                    .query(&statement, Fetch::default())
                    .expect("the scratch database should be created");
            }
            let catalog = connection.on_database(database).and_then(|scratch| {
                scratch.query(
                    "CREATE TABLE dbdelve_test_comments (id int); \
                     CREATE TABLE dbdelve_test_comments_none (id int); \
                     COMMENT ON TABLE dbdelve_test_comments IS E'caff\\xe8 \\x9d'",
                    Fetch::default(),
                )?;
                scratch.catalog()
            });
            connection
                .query(&drop, Fetch::default())
                .expect("the scratch database should be cleaned up");
            assert_eq!(
                crate::db::table_comments(
                    &catalog.expect("no comment should fail the catalog"),
                    "public"
                ),
                [
                    ("dbdelve_test_comments", Some(shown)),
                    ("dbdelve_test_comments_none", None),
                ],
                "{encoding}"
            );
        }
    }

    #[test]
    fn a_comment_reads_from_its_bytes_and_a_column_without_one_has_none() {
        let columns = crate::db::result(
            &["column_comment_hex"],
            &[&[Some("63697474c3a0")], &[Some("63616666e8")], &[Some("")]],
        );
        assert_eq!(
            comments(&columns),
            [
                Some("città".to_string()),
                Some("caff\u{fffd}".to_string()),
                None
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through PG*"]
    fn live_the_structured_key_does_not_replace_the_rendered_ddl() {
        let structure = Connection::open(&live_config())
            .expect("connection should open")
            .structure("public", "order_items")
            .expect("structure should load");

        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition.starts_with("FOREIGN KEY")),
            "pg_get_constraintdef still renders the constraints tab"
        );
    }
}
