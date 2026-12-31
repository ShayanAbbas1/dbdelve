//! The SQL Server boundary.
//!
//! tiberius is an async client with no runtime of its own, so each connection
//! owns a tokio current-thread runtime and blocks on it from the background
//! thread every call already runs on -- the arrangement the `postgres` crate
//! keeps privately around tokio-postgres, made visible here. Nothing tokio-
//! shaped leaves this module.
//!
//! The wire carries values in binary, so unlike the text protocols of the other
//! two servers every value is rendered here, in the server's own formats.
//!
//! Column provenance is learned the way Postgres learns it: by describing the
//! statement on a round trip of its own, after it ran.
//! `sys.dm_exec_describe_first_result_set` names the database, schema, table and
//! column behind each result column, and the primary key comes from the
//! catalog.

use std::collections::HashSet;
use std::net::{Shutdown, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use tiberius::{
    AuthMethod, Client, ColumnData, ColumnType, Config, EncryptionLevel, QueryItem,
    time::{DateTime2, Time},
};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use tracing::instrument::WithSubscriber;
use tracing::span;

use super::tunnel::{Tunnel, tunnelled};
use super::{
    ApplyOutcome, ApplyStage, Catalog, Cell, Column, DbError, EditTarget, Engine, ExportDdl, Fetch,
    GraphCancel, IncomingKey, Index, QueryResult, RelationKind, Row, RowMatch, SchemaGraph,
    Sending, ServerConfig, SslMode, Stopped, Structure, VerifiedStep, assemble_catalog,
    assemble_databases, assemble_foreign_keys, assemble_references, assemble_schema_graph,
    assemble_sequences, assemble_structure, create_table, plain_error, required_cell,
    schema_literals, split_foreign_keys, terminated,
};

const DATABASES_SQL: &str = "
SELECT name, CASE WHEN name = DB_NAME() THEN 1 ELSE 0 END AS is_current
FROM sys.databases
WHERE HAS_DBACCESS(name) = 1
ORDER BY name";

const RELATIONS_SQL: &str = "
SELECT
    s.name AS schema_name,
    o.name AS relation_name,
    CASE o.type WHEN 'U' THEN 'table' WHEN 'V' THEN 'view' END AS relation_kind,
    CASE WHEN o.type = 'U' THEN sizes.size_bytes END AS size_bytes,
    CASE WHEN o.type = 'U' THEN counts.row_estimate END AS row_estimate
FROM sys.objects AS o
JOIN sys.schemas AS s ON s.schema_id = o.schema_id
-- The catalog views rather than `sys.dm_db_partition_stats`, which needs
-- VIEW DATABASE STATE and would fail the whole catalog for a login without it.
LEFT JOIN (
    SELECT p.object_id, SUM(a.used_pages) * 8192 AS size_bytes
    FROM sys.partitions AS p
    JOIN sys.allocation_units AS a ON a.container_id = p.partition_id
    GROUP BY p.object_id
) AS sizes ON sizes.object_id = o.object_id
-- Apart from the sizes, whose join repeats a partition once per allocation
-- unit; and only the heap or clustered index, since every other index holds
-- the same rows again.
LEFT JOIN (
    SELECT p.object_id, SUM(p.rows) AS row_estimate
    FROM sys.partitions AS p
    WHERE p.index_id IN (0, 1)
    GROUP BY p.object_id
) AS counts ON counts.object_id = o.object_id
WHERE o.type IN ('U', 'V')
    AND o.is_ms_shipped = 0
ORDER BY s.name, o.name
";

// The names alone: a sequence's `current_value` is not needed to list it, and
// reading it asks for more than the catalog view does. `sys.sequences` is SQL
// Server 2012 and later; an older server refuses it and the routines stay.
const SEQUENCES_SQL: &str = "
SELECT SCHEMA_NAME(schema_id) AS schema_name,
       name AS sequence_name
FROM sys.sequences
ORDER BY 1, 2
";

// The definition and not the sequence's position: `current_value` is not read.
// `cache_size` is null for the server's default cache, which is its own clause.
const SEQUENCE_PARTS_SQL: &str = "
SELECT CASE WHEN TYPE_NAME(system_type_id) IN (N'decimal', N'numeric')
            THEN TYPE_NAME(system_type_id) + N'(' + CAST(precision AS nvarchar(5))
                 + N',' + CAST(scale AS nvarchar(5)) + N')'
            ELSE TYPE_NAME(system_type_id) END AS data_type,
       CAST(start_value AS nvarchar(100)) AS start_value,
       CAST(increment AS nvarchar(100)) AS increment,
       CAST(minimum_value AS nvarchar(100)) AS minimum_value,
       CAST(maximum_value AS nvarchar(100)) AS maximum_value,
       CASE WHEN is_cycling = 1 THEN N'yes' ELSE N'no' END AS cycle,
       CASE WHEN is_cached = 0 THEN N'NO CACHE'
            WHEN cache_size IS NULL THEN N'CACHE'
            ELSE N'CACHE ' + CAST(cache_size AS nvarchar(20)) END AS cache
FROM sys.sequences
WHERE object_id = {object}
";

// `COALESCE` throughout because the assembler refuses a null, and these are
// null for reasons that are not errors: a procedure returns nothing, and
// `OBJECT_DEFINITION` is null for an encrypted module or a user without
// `VIEW DEFINITION`.
const ROUTINES_SQL: &str = "
SELECT
    s.name AS schema_name,
    o.name AS routine_name,
    CASE WHEN o.type IN ('P', 'PC') THEN 'procedure' ELSE 'function' END AS routine_kind,
    COALESCE(STUFF((
        SELECT N', ' + CAST(p.name COLLATE DATABASE_DEFAULT + N' ' + {type} AS nvarchar(max))
        FROM sys.parameters AS p
        WHERE p.object_id = o.object_id AND p.parameter_id > 0
        ORDER BY p.parameter_id
        FOR XML PATH(''), TYPE
    ).value('.', 'nvarchar(max)'), 1, 2, N''), N'') AS identity_arguments,
    CASE
        WHEN o.type IN ('IF', 'TF', 'FT') THEN N'TABLE'
        ELSE COALESCE((
            SELECT {type}
            FROM sys.parameters AS p
            WHERE p.object_id = o.object_id AND p.parameter_id = 0
        ), N'')
    END AS result_type,
    CASE WHEN o.type IN ('FS', 'FT', 'PC') THEN 'external' ELSE 'sql' END AS language,
    COALESCE(OBJECT_DEFINITION(o.object_id), N'') AS definition
FROM sys.objects AS o
JOIN sys.schemas AS s ON s.schema_id = o.schema_id
WHERE o.type IN ('FN', 'IF', 'TF', 'FS', 'FT', 'P', 'PC')
    AND o.is_ms_shipped = 0
ORDER BY s.name, o.name
";

/// A column's or parameter's type as `CREATE TABLE` would spell it. The catalog
/// keeps the length in bytes, which is twice the declared length for the
/// UTF-16 types. An alias type is its own name and carries no length.
///
/// Every catalog string concatenated in these queries is `COLLATE
/// DATABASE_DEFAULT`: the catalog's collation is the server's, a database's
/// can differ, and concatenating across the two is an error rather than a
/// choice.
///
/// `TYPE_NAME(p.user_type_id)` is null for an alias type the login has no
/// permission on, so it falls back to the base system type: an approximation,
/// but never the null that used to fail the whole tab.
///
/// `{named}` is where DDL puts [`DDL_TYPE_NAME_SQL`], and `{resolved}` where
/// it asks that an alias's name be known before it leaves the length out
/// (see [`type_sql`]).
const TYPE_SQL: &str = "(COALESCE({named}
    TYPE_NAME(p.user_type_id),
    TYPE_NAME(p.system_type_id)
) COLLATE DATABASE_DEFAULT + CASE
    WHEN p.user_type_id <> p.system_type_id{resolved} THEN N''
    WHEN TYPE_NAME(p.system_type_id) IN ('varchar', 'char', 'varbinary', 'binary')
        THEN N'(' + CASE WHEN p.max_length = -1 THEN N'max'
            ELSE CAST(p.max_length AS nvarchar(10)) END + N')'
    WHEN TYPE_NAME(p.system_type_id) IN ('nvarchar', 'nchar')
        THEN N'(' + CASE WHEN p.max_length = -1 THEN N'max'
            ELSE CAST(p.max_length / 2 AS nvarchar(10)) END + N')'
    WHEN TYPE_NAME(p.system_type_id) IN ('decimal', 'numeric')
        THEN N'(' + CAST(p.precision AS nvarchar(10)) + N',' + CAST(p.scale AS nvarchar(10)) + N')'
    WHEN TYPE_NAME(p.system_type_id) IN ('datetime2', 'time', 'datetimeoffset')
        THEN N'(' + CAST(p.scale AS nvarchar(10)) + N')'
    ELSE N''
END)";

/// A user-defined type as DDL spells it: quoted and schema-qualified. Its
/// name is the user's, and DDL is text meant to be run back, where a name
/// such as `int); DROP TABLE t; --` would otherwise be statements of its own.
/// Null for a built-in type, which keeps its catalog spelling.
const DDL_TYPE_NAME_SQL: &str = "(
        SELECT QUOTENAME(SCHEMA_NAME(t.schema_id), '\"') + N'.' + QUOTENAME(t.name, '\"')
        FROM sys.types AS t
        WHERE t.user_type_id = p.user_type_id AND t.is_user_defined = 1
    ),";

/// [`TYPE_SQL`] for DDL, which quotes a user-defined type, or for display,
/// which shows its bare name. Display text holds no subquery: a routine's
/// signature aggregates it, and SQL Server refuses a subquery inside an
/// aggregate.
///
/// An alias the login may not see falls back to its base type. Shown, the
/// bare base name is enough; in DDL it is written with its length, since a
/// bare `nvarchar` declares `nvarchar(1)` and the rows would not fit.
fn type_sql(ddl: bool) -> String {
    match ddl {
        true => TYPE_SQL
            .replace("{named}", DDL_TYPE_NAME_SQL)
            .replace("{resolved}", " AND TYPE_NAME(p.user_type_id) IS NOT NULL"),
        false => TYPE_SQL.replace("{named}", "").replace("{resolved}", ""),
    }
}

// The structure queries name one relation by `{object}`, an `OBJECT_ID` over
// the quoted name, substituted by `structure_sql`. `{column}` spells a column
// name and `{ddl}` is 1 when the text is for `Connection::ddl` rather than the
// Structure tab, whose key text `Structure::row_key` reads back as bare names
// with no clustering or `DESC` in it.
const STRUCTURE_COLUMNS_SQL: &str = "
SELECT
    p.name AS column_name,
    {type} AS data_type,
    CASE WHEN p.is_nullable = 1 THEN 'yes' ELSE 'no' END AS nullable,
    -- An identity or computed column has no default constraint, so reading
    -- only the default would report that the user must supply a value the
    -- server generates.
    CASE
        WHEN p.is_identity = 1 THEN N'IDENTITY('
            + COALESCE(CAST(identity_column.seed_value AS nvarchar(40)), N'') + N','
            + COALESCE(CAST(identity_column.increment_value AS nvarchar(40)), N'') + N')'
        -- The definition is null without VIEW DEFINITION.
        WHEN p.is_computed = 1 THEN N'AS '
            + COALESCE(computed.definition COLLATE DATABASE_DEFAULT, N'<hidden>')
            + CASE WHEN computed.is_persisted = 1 THEN N' PERSISTED' ELSE N'' END
        ELSE COALESCE(default_constraint.definition COLLATE DATABASE_DEFAULT, N'')
    END AS column_default,
    -- The comment SSMS and most tools write; any other extended property is
    -- the user's own and not a comment.
    COALESCE(CAST(description.value AS nvarchar(max)), N'') AS column_comment,
    -- `sys.columns.is_hidden` is a column only since 2016, and naming it fails
    -- the query before that, where this property is NULL.
    -- A column set stands in `SELECT *` for the table's sparse columns.
    CASE WHEN COLUMNPROPERTY(p.object_id, p.name, 'IsHidden') = 1
            OR (p.is_sparse = 1 AND EXISTS (
                SELECT 1 FROM sys.columns AS column_set
                WHERE column_set.object_id = p.object_id AND column_set.is_column_set = 1))
        THEN 'yes' ELSE 'no' END AS column_hidden
FROM sys.columns AS p
LEFT JOIN sys.identity_columns AS identity_column
    ON identity_column.object_id = p.object_id AND identity_column.column_id = p.column_id
LEFT JOIN sys.computed_columns AS computed
    ON computed.object_id = p.object_id AND computed.column_id = p.column_id
LEFT JOIN sys.default_constraints AS default_constraint
    ON default_constraint.object_id = p.default_object_id
LEFT JOIN sys.extended_properties AS description
    ON description.class = 1
    AND description.major_id = p.object_id
    AND description.minor_id = p.column_id
    AND description.name = N'MS_Description'
WHERE p.object_id = {object}
ORDER BY p.column_id
";

// A columnstore index's columns all carry key_ordinal 0 and is_included_column
// 1 -- there is no key -- so the key and include lists below are read through
// `OUTER APPLY` rather than one inner join, or a columnstore index would join
// to nothing and vanish, and a `GROUP BY` over both lists at once would cross
// every key column with every included one.
//
// Every ordered list in these catalog queries is `FOR XML PATH` rather than
// `STRING_AGG ... WITHIN GROUP`: that needs SQL Server 2017, and even there a
// database at compatibility level 100 refuses it as a syntax error.
const STRUCTURE_INDEXES_SQL: &str = "
SELECT
    i.name AS object_name,
    CASE i.type
        -- A clustered columnstore index has no key: every column is stored,
        -- and none is worth naming.
        WHEN 5 THEN i.type_desc COLLATE DATABASE_DEFAULT + N' INDEX'
        WHEN 6 THEN i.type_desc COLLATE DATABASE_DEFAULT + N' INDEX ('
            + COALESCE(included.list, N'') + N')'
        ELSE CASE WHEN i.is_unique = 1 THEN N'UNIQUE ' ELSE N'' END
            + i.type_desc COLLATE DATABASE_DEFAULT + N' INDEX ('
            + COALESCE(keyed.list, N'') + N')'
            + CASE WHEN included.list IS NULL THEN N''
                ELSE N' INCLUDE (' + included.list + N')' END
            + CASE WHEN i.has_filter = 1
                THEN N' WHERE ' + COALESCE(i.filter_definition COLLATE DATABASE_DEFAULT, N'')
                ELSE N'' END
    END AS definition,
    CASE
        WHEN i.is_primary_key = 1 THEN N'primary'
        WHEN i.is_unique = 1 THEN N'unique'
        ELSE N'plain'
    END AS index_kind,
    i.filter_definition AS index_predicate
FROM sys.indexes AS i
OUTER APPLY (
    SELECT STUFF((
        SELECT N', ' + CAST({column} COLLATE DATABASE_DEFAULT
            + CASE WHEN ic.is_descending_key = 1 THEN N' DESC' ELSE N'' END AS nvarchar(max))
        FROM sys.index_columns AS ic
        JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
        WHERE ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = 0
        ORDER BY ic.key_ordinal
        FOR XML PATH(''), TYPE
    ).value('.', 'nvarchar(max)'), 1, 2, N'') AS list
) AS keyed
OUTER APPLY (
    SELECT STUFF((
        SELECT N', ' + CAST({column} COLLATE DATABASE_DEFAULT AS nvarchar(max))
        FROM sys.index_columns AS ic
        JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
        WHERE ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = 1
        ORDER BY ic.index_column_id
        FOR XML PATH(''), TYPE
    ).value('.', 'nvarchar(max)'), 1, 2, N'') AS list
) AS included
WHERE i.object_id = {object} AND i.name IS NOT NULL
ORDER BY i.name
";

// Each index's columns one row apiece, in the order its `index_columns` takes
// them: the key, or what a nonclustered columnstore index stores. Aggregated
// in Rust ([`attach_index_columns`]) because the separator the rows split on
// is a control character, which `FOR XML` refuses to serialize.
const STRUCTURE_INDEX_COLUMNS_SQL: &str = "
SELECT
    i.name AS object_name,
    {column} COLLATE DATABASE_DEFAULT
        + CASE WHEN ic.is_descending_key = 1 THEN N' DESC' ELSE N'' END AS column_name
FROM sys.indexes AS i
JOIN sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
WHERE i.object_id = {object} AND i.name IS NOT NULL
    AND ic.is_included_column = CASE i.type WHEN 6 THEN 1 ELSE 0 END
ORDER BY i.name, CASE i.type WHEN 6 THEN ic.index_column_id ELSE ic.key_ordinal END
";

const STRUCTURE_CONSTRAINTS_SQL: &str = "
SELECT
    k.name AS object_name,
    CASE k.type WHEN 'PK' THEN N'PRIMARY KEY' ELSE N'UNIQUE' END
        + CASE WHEN {ddl} = 1 THEN N' ' + key_index.type_desc COLLATE DATABASE_DEFAULT ELSE N'' END
        + N' ('
        + COALESCE(STUFF((
            SELECT N', ' + CAST({column} COLLATE DATABASE_DEFAULT
                + CASE WHEN {ddl} = 1 AND ic.is_descending_key = 1 THEN N' DESC' ELSE N'' END
                AS nvarchar(max))
            FROM sys.index_columns AS ic
            JOIN sys.columns AS c
                ON c.object_id = ic.object_id AND c.column_id = ic.column_id
            WHERE ic.object_id = k.parent_object_id
                AND ic.index_id = k.unique_index_id
                AND ic.is_included_column = 0
            ORDER BY ic.key_ordinal
            FOR XML PATH(''), TYPE
        ).value('.', 'nvarchar(max)'), 1, 2, N''), N'')
        + N')' AS definition
FROM sys.key_constraints AS k
JOIN sys.indexes AS key_index
    ON key_index.object_id = k.parent_object_id AND key_index.index_id = k.unique_index_id
WHERE k.parent_object_id = {object}
UNION ALL
SELECT
    f.name,
    N'FOREIGN KEY ('
        + COALESCE(STUFF((
            SELECT N', ' + CAST({column} COLLATE DATABASE_DEFAULT AS nvarchar(max))
            FROM sys.foreign_key_columns AS fc
            JOIN sys.columns AS c
                ON c.object_id = fc.parent_object_id AND c.column_id = fc.parent_column_id
            WHERE fc.constraint_object_id = f.object_id
            ORDER BY fc.constraint_column_id
            FOR XML PATH(''), TYPE
        ).value('.', 'nvarchar(max)'), 1, 2, N''), N'')
        -- Referenced identifiers are quoted: unlike the source column list
        -- above, they cross a schema boundary the reader has no other way to
        -- see the bounds of.
        + N') REFERENCES '
        + COALESCE(QUOTENAME(OBJECT_SCHEMA_NAME(f.referenced_object_id), '\"') COLLATE DATABASE_DEFAULT, N'')
        + N'.' + COALESCE(QUOTENAME(OBJECT_NAME(f.referenced_object_id), '\"') COLLATE DATABASE_DEFAULT, N'')
        + N' ('
        + COALESCE(STUFF((
            SELECT N', ' + CAST(QUOTENAME(c.name, '\"') COLLATE DATABASE_DEFAULT AS nvarchar(max))
            FROM sys.foreign_key_columns AS fc
            JOIN sys.columns AS c
                ON c.object_id = fc.referenced_object_id AND c.column_id = fc.referenced_column_id
            WHERE fc.constraint_object_id = f.object_id
            ORDER BY fc.constraint_column_id
            FOR XML PATH(''), TYPE
        ).value('.', 'nvarchar(max)'), 1, 2, N''), N'')
        + N')'
        + CASE WHEN f.delete_referential_action_desc <> 'NO_ACTION'
            THEN N' ON DELETE ' + REPLACE(f.delete_referential_action_desc, '_', ' ') COLLATE DATABASE_DEFAULT
            ELSE N'' END
        + CASE WHEN f.update_referential_action_desc <> 'NO_ACTION'
            THEN N' ON UPDATE ' + REPLACE(f.update_referential_action_desc, '_', ' ') COLLATE DATABASE_DEFAULT
            ELSE N'' END
        + CASE WHEN f.is_not_for_replication = 1 THEN N' NOT FOR REPLICATION' ELSE N'' END
        + CASE WHEN {ddl} = 0 AND f.is_disabled = 1 THEN N' DISABLED' ELSE N'' END
        + CASE WHEN {ddl} = 0 AND f.is_not_trusted = 1 THEN N' NOT TRUSTED' ELSE N'' END
FROM sys.foreign_keys AS f
WHERE f.parent_object_id = {object}
UNION ALL
SELECT c.name, N'CHECK ' + COALESCE(c.definition COLLATE DATABASE_DEFAULT, N'')
FROM sys.check_constraints AS c
WHERE c.parent_object_id = {object}
ORDER BY object_name
";

// The structured half of a foreign key, beside the rendered DDL above.
// `constraint_column_id` is what keeps a composite key's columns in key order.
const STRUCTURE_FOREIGN_KEYS_SQL: &str = "
SELECT
    source_column.name AS column_name,
    OBJECT_SCHEMA_NAME(fc.referenced_object_id) AS referenced_schema,
    OBJECT_NAME(fc.referenced_object_id) AS referenced_table,
    referenced_column.name AS referenced_column
FROM sys.foreign_key_columns AS fc
JOIN sys.foreign_keys AS f ON f.object_id = fc.constraint_object_id
JOIN sys.columns AS source_column
    ON source_column.object_id = fc.parent_object_id
    AND source_column.column_id = fc.parent_column_id
JOIN sys.columns AS referenced_column
    ON referenced_column.object_id = fc.referenced_object_id
    AND referenced_column.column_id = fc.referenced_column_id
WHERE fc.parent_object_id = {object}
ORDER BY f.name, fc.constraint_column_id
";

// The ER diagram's three reads, each over whole schemas. A table with no
// columns still comes back, as one row of NULLs, so it is drawn.
const GRAPH_COLUMNS_SQL: &str = "
SELECT
    s.name AS table_schema,
    t.name AS table_name,
    p.name AS column_name,
    {type} AS data_type,
    CASE WHEN p.is_nullable = 1 THEN 'yes' ELSE 'no' END AS nullable
FROM sys.tables AS t
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
LEFT JOIN sys.columns AS p ON p.object_id = t.object_id
WHERE s.name IN ({schemas}) AND t.is_ms_shipped = 0
ORDER BY s.name, t.name, p.column_id
";

// From the indexes rather than `sys.key_constraints`, because a unique index
// makes a column as unique as a constraint does. A filtered or disabled index
// does not.
const GRAPH_UNIQUE_KEYS_SQL: &str = "
SELECT
    s.name AS table_schema,
    t.name AS table_name,
    i.name AS constraint_name,
    c.name AS column_name,
    CASE WHEN i.is_primary_key = 1 THEN 'primary' ELSE 'unique' END AS key_kind
FROM sys.indexes AS i
JOIN sys.tables AS t ON t.object_id = i.object_id
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
JOIN sys.index_columns AS ic
    ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = 0
JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
WHERE s.name IN ({schemas})
    AND t.is_ms_shipped = 0
    AND i.is_unique = 1
    AND i.has_filter = 0
    AND i.is_disabled = 0
    AND i.is_hypothetical = 0
ORDER BY s.name, t.name, i.name, ic.key_ordinal
";

// The referenced table is joined rather than named by `OBJECT_NAME`, which is
// NULL for an object the login cannot see.
const GRAPH_FOREIGN_KEYS_SQL: &str = "
SELECT
    s.name AS table_schema,
    t.name AS table_name,
    f.name AS constraint_name,
    source_column.name AS column_name,
    referenced_schema.name AS referenced_schema,
    referenced_table.name AS referenced_table,
    referenced_column.name AS referenced_column
FROM sys.foreign_key_columns AS fc
JOIN sys.foreign_keys AS f ON f.object_id = fc.constraint_object_id
JOIN sys.tables AS t ON t.object_id = fc.parent_object_id
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
JOIN sys.columns AS source_column
    ON source_column.object_id = fc.parent_object_id
    AND source_column.column_id = fc.parent_column_id
JOIN sys.tables AS referenced_table ON referenced_table.object_id = fc.referenced_object_id
JOIN sys.schemas AS referenced_schema ON referenced_schema.schema_id = referenced_table.schema_id
JOIN sys.columns AS referenced_column
    ON referenced_column.object_id = fc.referenced_object_id
    AND referenced_column.column_id = fc.referenced_column_id
WHERE s.name IN ({schemas}) AND t.is_ms_shipped = 0
ORDER BY s.name, t.name, f.name, fc.constraint_column_id
";

// The same catalog read from the referenced side: who points at this relation.
const REFERENCES_SQL: &str = "
SELECT
    OBJECT_SCHEMA_NAME(fc.parent_object_id) AS source_schema,
    OBJECT_NAME(fc.parent_object_id) AS source_table,
    source_column.name AS column_name,
    referenced_column.name AS referenced_column,
    f.name AS constraint_name
FROM sys.foreign_key_columns AS fc
JOIN sys.foreign_keys AS f ON f.object_id = fc.constraint_object_id
JOIN sys.columns AS source_column
    ON source_column.object_id = fc.parent_object_id
    AND source_column.column_id = fc.parent_column_id
JOIN sys.columns AS referenced_column
    ON referenced_column.object_id = fc.referenced_object_id
    AND referenced_column.column_id = fc.referenced_column_id
WHERE fc.referenced_object_id = {object}
ORDER BY source_schema, source_table, f.name, fc.constraint_column_id
";

// An inner join on the primary index is what makes a table without one return
// nothing, which is the same answer as a table DBDelve cannot identify rows in.
const PRIMARY_KEY_SQL: &str = "
SELECT c.name AS column_name
FROM sys.indexes AS i
JOIN sys.index_columns AS ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
JOIN sys.columns AS c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
WHERE i.object_id = {object} AND i.is_primary_key = 1
ORDER BY ic.key_ordinal
";

// What a table with no primary key is edited by: each of its columns and the
// type the catalog names. `sys.tables` is what keeps a view out: its rows are
// no table's, and it has no primary key to have been refused for. A column
// that is an alias type reports the alias, which is on no list, or its base
// type where the login cannot see the alias.
const EDIT_COLUMNS_SQL: &str = "
SELECT c.name AS column_name,
       COALESCE(TYPE_NAME(c.user_type_id), TYPE_NAME(c.system_type_id)) AS data_type
FROM sys.tables AS t
JOIN sys.columns AS c ON c.object_id = t.object_id
WHERE t.object_id = {object}
ORDER BY c.column_id
";

// Mode 2 describes a view as the view, as a cursor would, rather than seeing
// through it to its base tables: a row read through a view is edited through
// the view's own key, which it has none of. `is_hidden` columns are keys the
// describe adds for a cursor and the statement never returned.
const DESCRIBE_SQL: &str = "
SELECT
    name AS column_name,
    source_server,
    source_database,
    source_schema,
    source_table,
    source_column,
    -- False for a computed, identity or rowversion column, which a positioned
    -- `UPDATE` refuses; the column still names its row's key when it is one.
    is_updateable,
    DB_NAME() AS current_database
FROM sys.dm_exec_describe_first_result_set({statement}, NULL, 2)
WHERE is_hidden = 0 AND error_number IS NULL
ORDER BY column_ordinal
";

/// Without this a host that resolves but drops packets pins the UI in
/// "Connecting…" for the OS SYN retry budget. It bounds the login too, which
/// the TCP connect alone would not.
const CONNECT_TIMEOUT_SECONDS: u64 = 10;

/// The port the server listens on when the profile does not say.
pub(super) const DEFAULT_PORT: u16 = 1433;

/// What every statement dbdelve writes assumes of the session, and what a
/// user's `SET` can change under it: `XACT_ABORT` is what makes a bracketed
/// batch all-or-nothing, the quoting reads differently without the next four,
/// and `ROWCOUNT` would cut a preview short. `DATEFORMAT` is belt and braces:
/// `Engine::quote_value` spells `datetime` in the ISO form no `DATEFORMAT` or
/// `SET LANGUAGE` reorders, since the same literal is appended to a query
/// tab's buffer and runs there under the user's. The last three are what the
/// xml `.value()` the catalog's `FOR XML PATH` lists are read through demands
/// (Msg 1934 otherwise), so a user's `SET CONCAT_NULL_YIELDS_NULL OFF` cannot
/// break Structure. See [`scoped`] for why they do not outlive the batch.
///
/// One line: it goes in front of the statement, whose line numbers the
/// server's errors are counted in.
const SESSION_OPTIONS: &str = "SET XACT_ABORT ON; SET QUOTED_IDENTIFIER ON; SET ANSI_NULLS ON; \
    SET ANSI_WARNINGS ON; SET IMPLICIT_TRANSACTIONS OFF; SET ROWCOUNT 0; SET DATEFORMAT ymd; \
    SET ANSI_PADDING ON; SET CONCAT_NULL_YIELDS_NULL ON; SET NUMERIC_ROUNDABORT OFF; ";

/// What the preflight and describe of a user's statement assert of the
/// session, and nothing more: they compile the statement, so they do it under
/// the user's quoting and the rest of the user's options, but must neither
/// open a transaction nor be cut short by the user's `ROWCOUNT`.
const USER_DESCRIBE_OPTIONS: &str = "SET IMPLICIT_TRANSACTIONS OFF; SET ROWCOUNT 0; ";

/// Asked before a statement runs: how many transactions are open, and what the
/// first result set will hold. The count is what says afterwards whether a
/// failure took a transaction with it. The columns are what stops a type
/// tiberius cannot decode (sql_variant, and CLR types such as geography, 240)
/// from panicking the driver part way through a result, which closes the
/// session and the transaction in it. The join keeps the count when the
/// describe returns nothing.
const PREFLIGHT_SQL: &str = "
SELECT
    @@TRANCOUNT AS open_transactions,
    d.name AS column_name,
    d.system_type_id,
    d.system_type_name
FROM (SELECT 1 AS one) AS t
LEFT JOIN sys.dm_exec_describe_first_result_set({statement}, NULL, 0) AS d
    ON d.error_number IS NULL AND d.is_hidden = 0
ORDER BY d.column_ordinal
";

/// A `mssql://` or `sqlserver://` URL, read by dbdelve. tiberius parses only
/// ADO.NET and JDBC strings, neither of which is a URL.
pub fn config_from_url(url: &str) -> Result<ServerConfig, String> {
    super::server_from_url(url, "SQL Server")
}

type Tds = Client<Compat<TcpStream>>;

/// The name the server shows for this login: the profile's, else `DBDelve`.
fn application_name_of(server: &ServerConfig) -> &str {
    server
        .properties
        .application_name
        .as_deref()
        .unwrap_or("DBDelve")
}

/// dbdelve's five rungs as tiberius's two settings.
///
/// tiberius builds its own rustls configuration and offers three trusts:
/// none at all, the platform store, or one named certificate. Neither of the
/// last two can skip the hostname alone, so `verify-ca` checks the name too
/// here -- stricter than asked, never weaker.
///
/// `Off` is not "no TLS": it encrypts the login packet, then drops to plaintext
/// for everything after. It is what `disable` gets, and never a fallback. Every
/// rung that promises encryption asks for `Required`, which fails rather than
/// negotiate down. (`On` is never sent: tiberius panics when a server answers
/// it with less.)
fn config(server: &ServerConfig, encryption: EncryptionLevel) -> Config {
    let mut config = Config::new();
    config.host(&server.host);
    if let Some(port) = server.port {
        config.port(port);
    }
    if !server.database.is_empty() {
        config.database(&server.database);
    }
    config.application_name(application_name_of(server));
    // Sent as typed, blank included: cloud IAM issues a token or nothing.
    config.authentication(AuthMethod::sql_server(&server.user, &server.password));
    config.encryption(encryption);
    match (server.sslmode, &server.root_certificate) {
        (SslMode::VerifyCa | SslMode::VerifyFull, Some(path)) => {
            config.trust_cert_ca(crate::store::home_expanded(path).display())
        }
        (SslMode::VerifyCa | SslMode::VerifyFull, None) => {}
        (SslMode::Disable | SslMode::Prefer | SslMode::Require, _) => config.trust_cert(),
    }
    config
}

fn encryption(mode: SslMode) -> EncryptionLevel {
    match mode {
        SslMode::Disable => EncryptionLevel::Off,
        SslMode::Prefer | SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
            EncryptionLevel::Required
        }
    }
}

/// How a statement Cancel stopped part way begins its error, which goes on to
/// say what the reset cost.
pub(crate) const CANCELLED: &str =
    "Cancelled: the statement was stopped by closing its connection.";

/// Why a session was closed after a capped read.
const UNCAPPED: &str = "dbdelve could not take back the SET ROWCOUNT the row limit sent ahead of \
     it, so the session was closed rather than left capping every statement after it.";

/// The largest row limit `SET ROWCOUNT` can carry one past: it takes an
/// `int`. A larger one drains instead.
const MAX_ROWCOUNT_LIMIT: usize = i32::MAX as usize - 1;

/// A runtime, and the client it drives.
struct Session {
    runtime: Runtime,
    client: Tds,
    /// The profile's statement timeout, which bounds every round trip.
    timeout: u32,
    /// Set when a round trip left the session unusable: a read abandoned part
    /// way, or a driver panic, leaves the stream where nothing can resume it.
    lost: Option<Lost>,
    /// The user's own `SET ROWCOUNT` is in force, which a capped read's reset
    /// would take with it, so reads are drained instead.
    rowcount: bool,
    /// Asked once per login, only for a generated page.
    legacy_paging: Option<bool>,
    /// The last statement failed in transit, not by the server's word: the
    /// socket broke, or the server went away. A verified apply's `COMMIT`
    /// that fails so may have landed.
    in_transit: bool,
    /// A verified apply's read is in flight: it runs under `REPEATABLE READ`,
    /// so the shared locks it takes are held to the apply's `COMMIT`.
    repeatable_read: bool,
}

enum Lost {
    TimedOut,
    Panicked(String),
    /// The `SET ROWCOUNT` a capped read went out under could not be taken
    /// back, and every statement after it would be capped too.
    Capped,
    /// A batch moved the session to another database and the `USE` back
    /// failed: what was said, and the session left there would run the next
    /// statement, an edit's among them, on that database.
    Unmoved(String),
}

impl Session {
    fn needs_top(&mut self) -> bool {
        if let Some(legacy) = self.legacy_paging {
            return legacy;
        }
        // ProductVersion is a sql_variant, which tiberius cannot read.
        let version = first_value(
            self,
            &scoped("SELECT CONVERT(varchar(128), SERVERPROPERTY('ProductVersion'))"),
        );
        // FMTONLY can suppress the row. Retry on the next generated page.
        self.legacy_paging = version.ok().flatten().as_deref().and_then(before_2012);
        self.legacy_paging.unwrap_or(false)
    }

    /// One round trip, under the statement timeout. `None` once a trip has
    /// lost the session, which `Connection::run` answers by reconnecting.
    fn trip(&mut self, sql: &str) -> Option<Result<Collected, tiberius::error::Error>> {
        self.fetching(sql, Fetch::default(), false, 0)
    }

    /// [`Self::trip`], keeping what `fetch` asks for of the rows, and with
    /// what the server said while it ran when `listening`.
    ///
    /// The timeout stops applying once a set's kept rows reach the limit, and
    /// applies again when the next set begins. What comes between is rows read
    /// only to be counted and dropped, and stopping them would close the
    /// connection and take the user's transaction with it for rows nobody
    /// sees. Cancel still reaches it.
    ///
    /// ponytail: the timeout does not come back for a statement after the
    /// batch's last set, which begins no set because tiberius keeps the done
    /// tokens to itself, nor for any set once it has passed during a drain.
    /// The first needs the done tokens, the second the deadline checked again
    /// as each set begins.
    fn fetching(
        &mut self,
        sql: &str,
        fetch: Fetch,
        listening: bool,
        skip: usize,
    ) -> Option<Result<Collected, tiberius::error::Error>> {
        if self.lost.is_some() {
            return None;
        }
        let (runtime, client, seconds) = (&self.runtime, &mut self.client, self.timeout);
        let heard = listening.then(|| Arc::new(Heard::default()));
        let outcome = guarded(|| {
            runtime.block_on(async {
                let past_limit = std::cell::Cell::new(false);
                let collect = async {
                    let drain = collect(client, sql, fetch, &past_limit, skip);
                    match &heard {
                        Some(heard) => drain.with_subscriber(Arc::clone(heard)).await,
                        None => drain.await,
                    }
                };
                match seconds {
                    0 => Ok(collect.await),
                    seconds => {
                        tokio::pin!(collect);
                        tokio::select! {
                            collected = &mut collect => Ok(collected),
                            () = tokio::time::sleep(Duration::from_secs(seconds.into())) => {
                                match past_limit.get() {
                                    true => Ok(collect.await),
                                    false => Err(()),
                                }
                            }
                        }
                    }
                }
            })
        });
        match outcome {
            Ok(Ok(mut result)) => {
                if let (Ok(collected), Some(heard)) = (&mut result, heard) {
                    collected.result.messages = heard.take();
                }
                Some(result)
            }
            Ok(Err(_)) => {
                self.lost = Some(Lost::TimedOut);
                None
            }
            Err(error) => {
                self.lost = Some(Lost::Panicked(error.message));
                None
            }
        }
    }
}

/// The line tiberius 0.12.3 logs an INFO token on, in `get_info`. Its
/// environment changes ("Begin transaction", "Changed database from …") are
/// logged at the same level from the same module, and only the line tells them
/// apart; the exact pin on tiberius is what keeps this the right one.
const INFO_TOKEN_LINE: u32 = 194;

/// What the server said beside a submission's results: `PRINT`, a `RAISERROR`
/// of severity 10 or less, a `USE`'s "Changed database context". tiberius
/// decodes these INFO tokens and leaves them out of the result stream, logging
/// each as a `tracing` event and nothing else, so they are heard there, by a
/// subscriber over the one future that drains the submission.
#[derive(Default)]
struct Heard(Mutex<Vec<String>>);

impl Heard {
    fn take(&self) -> Vec<String> {
        let mut heard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut heard)
    }
}

fn is_info_token(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.is_event()
        && *metadata.level() == tracing::Level::INFO
        && metadata.target() == "tiberius::tds::stream::token"
        && metadata.line() == Some(INFO_TOKEN_LINE)
}

impl tracing::Subscriber for Heard {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        is_info_token(metadata)
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::INFO)
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        // A callsite every live subscriber is always interested in skips
        // `enabled`, so the check is made again here.
        if !is_info_token(event.metadata()) {
            return;
        }
        let mut message = Message(None);
        event.record(&mut message);
        if let Some(text) = message.0 {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(text);
        }
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

/// An event's `message` field, the text its format string made.
struct Message(Option<String>);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

/// Who wrote a statement, which decides what runs around it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Typed by the user: run as typed, under whatever the user has `SET`.
    User,
    /// Written by dbdelve at the user's ask, a relation tab's preview or an
    /// edit: run under [`SESSION_OPTIONS`], and cancellable.
    Generated,
    /// dbdelve's catalog and structure queries: under [`SESSION_OPTIONS`],
    /// never editable, and not what Cancel is for, but for a diagram's read on
    /// a connection of its own ([`Connection::schema_graph`]).
    Internal,
}

/// What Cancel reaches without the session mutex, which the running statement
/// holds.
#[derive(Default)]
struct InFlight {
    /// A second handle on the live socket. Shutting it down is what reaches
    /// the statement: tiberius has no way to send the protocol's attention
    /// signal, and `KILL` needs `ALTER ANY CONNECTION`, which an ordinary login
    /// does not have.
    socket: Option<std::net::TcpStream>,
    /// A statement Cancel is for holds the session. A catalog load does not
    /// count: Cancel stops the user's statement, never the explorer's. A
    /// diagram's read on a connection of its own does.
    running: bool,
    stopped: bool,
    /// Statements Cancel is for, waiting for the session.
    queued: usize,
    /// A Cancel that arrived while one was waiting, carried out when it gets
    /// the session.
    cancel_queued: bool,
    /// A second handle on the socket of a login still replaying the startup
    /// script, which a statement waiting on it has no bound on. A Cancel for
    /// that statement shuts it down, which drops the login unsent to.
    signing_in: Option<std::net::TcpStream>,
}

impl InFlight {
    /// Publishes `socket` as a login's still replaying its startup script,
    /// for a Cancel to drop. `false`, publishing nothing, when a Cancel for
    /// the statement waiting on this login came while it signed in, before
    /// there was a socket to shut: the script would otherwise run unbounded
    /// for a statement already cancelled. `cancel_queued` stays set, for
    /// `acquire` to answer that statement with.
    fn replaying(&mut self, socket: Option<std::net::TcpStream>) -> bool {
        if self.cancel_queued {
            return false;
        }
        self.signing_in = socket;
        true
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
    /// `None` once a stopped statement has taken the session with it and
    /// reconnecting failed; the next run tries again.
    session: Arc<Mutex<Option<Session>>>,
    in_flight: Arc<Mutex<InFlight>>,
    /// Kept to reconnect after a stop, for the reason mysql.rs keeps its
    /// credentials: nothing above `src/db/` may learn that this engine needs
    /// them again.
    server: ServerConfig,
    /// What every login dials, reconnects included, and held so ssh runs as
    /// long as any clone does.
    tunnel: Option<Arc<Tunnel>>,
    /// Opened for one statement ([`Self::alongside`]): a stop closes it for
    /// good rather than reconnecting, and has no session of the user's to
    /// report lost.
    alongside: bool,
    /// A Cancel for this session's schema graph read ([`Self::schema_graph`]),
    /// asked and taken under [`Self::in_flight`]'s lock.
    graph: GraphCancel,
    /// The login's default schema in the database it opened on.
    default_schema: Option<String>,
    /// The statements the profile's gated startup script came to, run by
    /// [`Self::connect`] on every login: the main session's, one opened for a
    /// database, one beside it, and any reconnect after a stop. Empty until
    /// [`Self::with_startup`] sets it.
    startup: Arc<[String]>,
}

impl Connection {
    pub fn open(server: &ServerConfig) -> Result<Self, DbError> {
        tunnelled(server, DEFAULT_PORT, |tunnel| {
            let mut connection = Self {
                session: Arc::new(Mutex::new(None)),
                in_flight: Arc::new(Mutex::new(InFlight::default())),
                server: server.clone(),
                tunnel,
                alongside: false,
                graph: GraphCancel::default(),
                default_schema: None,
                startup: Arc::default(),
            };
            let mut session = connection.connect()?;
            // Asked even when the profile names one, for the server's spelling
            // of it: names are read in any case, and the list of databases
            // spells them the server's way. With none named, the login's
            // default, so `held_to_database` and a reconnect return to it
            // rather than to "".
            connection.server.database =
                current_database(&mut session).map_err(|error| match error.message.is_empty() {
                    true => plain_error(
                        "The connection closed while asking which database the login landed in."
                            .into(),
                    ),
                    false => error,
                })?;
            let session = connection.read_default_schema(session)?;
            *connection.session.lock().expect("unshared until returned") = Some(session);
            Ok(connection)
        })
    }

    /// Read the login's default schema over `session`, which is only where a
    /// list of schemas opens and so not worth failing a login over. A read
    /// that times out marks the session lost, though, and a lost session
    /// stored as open fails its first statement without sending it, so that
    /// one is replaced by a new login.
    fn read_default_schema(&mut self, mut session: Session) -> Result<Session, DbError> {
        self.default_schema = first_value(&mut session, "SELECT SCHEMA_NAME()").unwrap_or_default();
        match session.lost {
            Some(_) => self.connect(),
            None => Ok(session),
        }
    }

    fn connect(&self) -> Result<Session, DbError> {
        self.server
            .forgetting_on_failure(Engine::SqlServer, self.sign_in())
    }

    /// `prefer` and `disable` are the rungs that may reach less than their
    /// first attempt, and reaching it is what the words mean: a second attempt
    /// that negotiates nothing, for a server that cannot encrypt at all.
    fn sign_in(&self) -> Result<Session, DbError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| plain_error(format!("Could not start the connection: {error}")))?;

        let dial = self.tunnel.as_deref().map(Tunnel::dial).transpose()?;
        let signing_in = ServerConfig {
            password: self.server.login_password(Engine::SqlServer)?.into_owned(),
            ..self.server.clone()
        };
        let attempt =
            |encryption| guarded(|| runtime.block_on(login(&signing_in, dial, encryption)));
        let (client, socket) = match attempt(encryption(self.server.sslmode))? {
            Err(error)
                if matches!(self.server.sslmode, SslMode::Prefer | SslMode::Disable)
                    && negotiation_failed(&error) =>
            {
                attempt(EncryptionLevel::NotSupported)?
            }
            other => other,
        }
        .map_err(|error| connect_error(&error, &self.server))?;

        let mut session = Session {
            runtime,
            client,
            timeout: self.server.statement_timeout,
            lost: None,
            rowcount: false,
            legacy_paging: None,
            in_transit: false,
            repeatable_read: false,
        };
        // Session options last on a login are the script's: a login holds them
        // until the connection drops, so replaying here covers every one.
        // Published for the while as a login's, so a Cancel can drop it.
        // A login with no script has nothing left to bound, and `acquire`
        // still honours the Cancel once it returns.
        if !self.startup.is_empty() && !self.in_flight().replaying(socket.try_clone().ok()) {
            return Err(plain_error(super::CANCELLED_QUEUED.into()));
        }
        let replayed = run_startup(&mut session, &self.startup, &self.server.database);
        self.in_flight().signing_in = None;
        // Only once the script ran: a login it failed is dropped here, and
        // its socket with it, rather than kept open for a Cancel to find.
        replayed?;
        self.in_flight().socket = Some(socket);
        Ok(session)
    }

    /// Runs `statements` now on the session `open` logged in, and keeps them
    /// for every login from here on. The first error stops the rest.
    pub fn with_startup(mut self, statements: Vec<String>) -> Result<Self, DbError> {
        {
            let mut session = self.session.lock().map_err(|_| {
                plain_error(
                    "The connection is unavailable after an earlier internal failure.".into(),
                )
            })?;
            if let Some(session) = session.as_mut() {
                run_startup(session, &statements, &self.server.database)?;
            }
        }
        self.startup = statements.into();
        Ok(self)
    }

    /// One `SELECT 1` on the session. A statement holding it is the session in
    /// use, so the ping is skipped, never queued behind it; a session that has
    /// not logged in yet is left alone, since a ping that logged in would open
    /// a login nobody asked for. A poisoned lock is a session every later
    /// statement would fail on. `idle` is asked once the session is held, and
    /// a `false` skips it too, as on Postgres.
    pub fn ping(&self, idle: &dyn Fn() -> bool) -> Result<(), DbError> {
        let mut session = match self.session.try_lock() {
            Ok(session) => session,
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Poisoned(_)) => {
                return Err(plain_error("The connection is closed.".into()));
            }
        };
        match session.as_mut() {
            None => Ok(()),
            Some(_) if !idle() => Ok(()),
            Some(session) => {
                // Bounded by [`super::PING_WITHIN`] even under no statement
                // timeout: one that expires marks the session lost, so the
                // next statement finds it so rather than waiting behind a
                // ping on a socket gone quiet.
                let within = u32::try_from(super::PING_WITHIN.as_secs()).unwrap_or(u32::MAX);
                let bound = match session.timeout {
                    0 => within,
                    timeout => timeout.min(within),
                };
                let kept = std::mem::replace(&mut session.timeout, bound);
                let pinged = ask(session, "SELECT 1").map(|_| ());
                session.timeout = kept;
                match pinged {
                    Err(_) if matches!(session.lost, Some(Lost::TimedOut)) => {
                        Err(plain_error(format!(
                            "The server did not answer a keep-alive within {bound} seconds, \
                             so the connection was closed."
                        )))
                    }
                    pinged => pinged,
                }
            }
        }
    }

    /// The profile's database, or the login's default when it names none,
    /// as the server spelled it on opening.
    pub fn current_database(&self) -> &str {
        &self.server.database
    }

    /// A second session, for a statement to run on beside this one's; see
    /// [`super::Connection::query_alongside`]. It logs in on its first run,
    /// as a reconnect does.
    pub fn alongside(&self) -> Self {
        Self {
            session: Arc::new(Mutex::new(None)),
            in_flight: Arc::default(),
            alongside: true,
            graph: GraphCancel::default(),
            ..self.clone()
        }
    }

    /// A session on `database`, for the (connection, database) pair: a login
    /// from this connection's live server config -- its resolved password,
    /// over the tunnel it already holds -- with the database replaced, so the
    /// login itself lands there and no `USE` is written. Its `server` names
    /// that database, which is what [`held_to_database`] restores after a
    /// batch moves the session. It shares no session or stop state with this
    /// connection, and carries no read-only hold of its own; the caller
    /// applies it.
    pub fn on_database(&self, database: &str) -> Result<Self, DbError> {
        let mut connection = Self {
            session: Arc::new(Mutex::new(None)),
            in_flight: Arc::default(),
            server: ServerConfig {
                database: database.to_string(),
                ..self.server.clone()
            },
            alongside: false,
            // Its own: a Cancel on this session would otherwise drop the next
            // statement of a diagram read on the first.
            graph: GraphCancel::default(),
            ..self.clone()
        };
        let mut session = connection.connect()?;
        // The server's spelling, as `open` asks for it: a restore after a
        // `USE` and a reconnect then name it as the server does.
        connection.server.database = current_database(&mut session)?;
        let session = connection.read_default_schema(session)?;
        *connection.session.lock().expect("unshared until returned") = Some(session);
        Ok(connection)
    }

    pub fn current_schema(&self) -> Option<&str> {
        self.default_schema.as_deref()
    }

    fn in_flight(&self) -> std::sync::MutexGuard<'_, InFlight> {
        // Nothing panics while holding it, and it holds plain flags.
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Stops the running statement by closing its connection, which is the only
    /// channel to the server the driver leaves open. The server abandons a batch
    /// whose client has gone, rolling back what it had open -- so, unlike
    /// Postgres and MySQL, the session does not survive, and the run it stopped
    /// says so and reconnects.
    pub fn cancel(&self) -> Result<(), DbError> {
        let mut in_flight = self.in_flight();
        self.graph.ask();
        if !in_flight.running {
            // Waiting behind a catalog load: stopping the load would let the
            // statement run anyway. Waiting on a login's startup script, which
            // runs unbounded under no statement timeout: that login is dropped.
            in_flight.cancel_queued = in_flight.queued > 0;
            if in_flight.cancel_queued
                && let Some(socket) = &in_flight.signing_in
            {
                let _ = socket.shutdown(Shutdown::Both);
            }
            return Ok(());
        }
        in_flight.stopped = true;
        if let Some(socket) = &in_flight.socket {
            socket
                .shutdown(Shutdown::Both)
                .map_err(|error| plain_error(format!("Could not cancel: {error}")))?;
        }
        Ok(())
    }

    /// Run one statement verbatim, keeping what `fetch` asks for of its rows;
    /// see [`super::Connection::query`].
    ///
    /// The SQL is never rewritten — no limit injected, no reformatting. A
    /// lone read is stopped at the limit by `SET ROWCOUNT`, sent as a batch of
    /// its own before it and taken back after it, unless the user's own
    /// `SET ROWCOUNT` is in force. Anything else has the rows past the limit
    /// read and dropped: the only other stop the driver has is closing the
    /// connection, which takes the user's transaction and temporary tables
    /// with it.
    pub fn query(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.run(sql, Origin::User, fetch, true)
    }

    /// A statement dbdelve wrote at the user's ask, run under the session
    /// options it was written for.
    pub fn generated(&self, sql: &str, fetch: Fetch) -> Result<QueryResult, DbError> {
        self.run(sql, Origin::Generated, fetch, true)
    }

    /// A draft applied as one verified sequence on the session's lock, taken
    /// once (see [`super::run_verified`]). Every statement goes through
    /// [`Self::execute`] as [`Origin::Generated`], the way a grid's preview
    /// and edits do: a re-read is previewed by [`readable_preview`], so a CLR
    /// or `sql_variant` column reads as the grid's cell did and is neither
    /// refused nor a false drift; `BEGIN TRANSACTION` and `COMMIT` go out
    /// bare, as `execute` sends a bracket; and a write's count is the
    /// `SELECT @@ROWCOUNT` `execute` asks right after it, before anything
    /// else is sent, since a bracket or a later statement would reset it.
    ///
    /// Counted in `in_flight` as [`Self::run`] is, so a Cancel finds it. No
    /// binding is put back for a bound tab: a session a `USE` moved is moved
    /// back before any run returns ([`held_to_database`]).
    pub fn apply_verified(
        &self,
        steps: &[VerifiedStep],
        proceed: &dyn Fn() -> bool,
    ) -> ApplyOutcome {
        let failed = |error| ApplyOutcome::Failed {
            stage: ApplyStage::Begin,
            error,
        };
        let mut guard = match self.acquire(true) {
            Ok(guard) => guard,
            Err(error) => return failed(error),
        };
        // Registers the run, so a Cancel finds the session, and checks for one
        // that came first.
        if !proceed() {
            return failed(plain_error("Cancelled before it was sent.".into()));
        }
        // Read off the held session after each statement, for the lost test,
        // which cannot borrow the guard `send` holds: a `COMMIT` that failed
        // in transit, not by the server's word, may have landed.
        let in_transit = std::cell::Cell::new(false);
        let mut send = |sql: &str, sending: Sending| {
            // A session whose `ROLLBACK` failed is closed and opened again,
            // which ends whatever the apply left open on it.
            if sending == Sending::Abandon {
                let reset = self.stop(
                    &mut guard,
                    "The apply's ROLLBACK failed, so its session was closed.".into(),
                );
                return match guard.is_some() {
                    true => Ok(QueryResult::default()),
                    false => Err(reset),
                };
            }
            // A statement that reset the session leaves a fresh one, or none
            // when the reconnect failed; only a `ROLLBACK` follows, whose
            // error the sequence does not report.
            let Some(session) = guard.as_mut() else {
                return Err(plain_error(
                    "The connection is unavailable after it was reset.".into(),
                ));
            };
            if sending == Sending::Open {
                outside_transaction(session)?;
            }
            // A re-read's rows stay locked until the apply ends, so no other
            // session changes one between its re-read and its write. The level
            // is set inside the read's own `sp_executesql`, which puts the
            // session's back when it returns.
            session.repeatable_read = sending == Sending::Read;
            // A read is gated in the `LIMIT` spelling the grammar reads, and
            // sent in T-SQL's, as a preview is.
            let paged = match sending {
                Sending::Read => crate::sql::paged(Engine::SqlServer, sql, &[]),
                _ => None,
            };
            let sql = paged.as_deref().unwrap_or(sql);
            // Nothing here reads where the rows came from, so no describe is paid.
            let result = self
                .run_held(
                    &mut guard,
                    sql,
                    Origin::Generated,
                    Fetch::default(),
                    true,
                    false,
                )
                .and_then(|(result, _)| kept_transaction(sql, result))
                .and_then(|result| counted_alone(sending, result));
            in_transit.set(guard.as_ref().is_some_and(|session| session.in_transit));
            result
        };
        // ponytail: a write's count is the outer statement's `@@ROWCOUNT`. An
        // `INSTEAD OF` trigger that writes nothing still counts 1, and an
        // `AFTER` trigger's writes are not counted, with or without `SET
        // NOCOUNT ON`, so on SQL Server the count does not prove the write. The
        // re-read before it still catches a changed or missing row. The
        // upgrade is a read-back of the row after each write.
        super::run_verified(
            Engine::SqlServer,
            steps,
            &mut send,
            proceed,
            &|_| false,
            &|error| lost_session(error) || in_transit.get(),
        )
    }

    /// dbdelve's own SQL. Its rows are never editable, so it does not pay for
    /// the describe that would say where they came from.
    fn internal_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        self.run(sql, Origin::Internal, Fetch::default(), false)
    }

    /// [`Self::internal_query`] that registers with Cancel and drops unsent if
    /// `cancel` has already been asked, for agent metadata calls whose deadline
    /// must stop the server statement.
    fn internal_query_cancellable(
        &self,
        sql: &str,
        cancel: &super::CancelToken,
    ) -> Result<QueryResult, DbError> {
        let held = || !cancel.is_asked();
        self.run(
            sql,
            Origin::Internal,
            Fetch {
                held: Some(&held),
                ..Fetch::default()
            },
            true,
        )
    }

    /// `cancellable` is apart from `origin` because only the bookkeeping Cancel
    /// reads depends on it: what runs around the statement is the origin's.
    fn run(
        &self,
        sql: &str,
        origin: Origin,
        fetch: Fetch,
        cancellable: bool,
    ) -> Result<QueryResult, DbError> {
        let skip_edit = fetch.skip_edit_target;
        let mut guard = self.acquire(cancellable)?;
        let (mut result, probed) =
            self.run_held(&mut guard, sql, origin, fetch, cancellable, !skip_edit)?;
        if !skip_edit && !probed.is_empty() {
            drop(guard);
            (result.edit, result.read_only_reason) = self.edit_target(sql, &probed);
        }
        Ok(result)
    }

    /// The session's lock, taken for a run, with a session behind it: one
    /// stopped earlier whose reconnect failed is opened again here.
    /// `cancellable` counts the wait in the queue a Cancel reads.
    fn acquire(
        &self,
        cancellable: bool,
    ) -> Result<std::sync::MutexGuard<'_, Option<Session>>, DbError> {
        if cancellable {
            self.in_flight().queued += 1;
        }
        let mut locked = self.session.lock();
        // Still queued while it reconnects, which can take the whole connect
        // bound, so a Cancel meanwhile is kept for the check below rather than
        // finding nothing running to stop.
        let connected = match &mut locked {
            Ok(guard) if guard.is_none() => self.connect().map(|session| **guard = Some(session)),
            _ => Ok(()),
        };
        let cancelled = cancellable && {
            let mut in_flight = self.in_flight();
            in_flight.queued -= 1;
            std::mem::take(&mut in_flight.cancel_queued)
        };
        let guard = locked.map_err(|_| DbError {
            message: "The connection is unavailable after an earlier internal failure.".into(),
            position: None,
        })?;
        if cancelled {
            return Err(plain_error(super::CANCELLED_QUEUED.into()));
        }
        connected?;
        Ok(guard)
    }

    /// One statement on the session `guard` holds, with Cancel and the timeout
    /// reaching it, and what each does to the session settled: a stopped or
    /// lost session is closed and replaced before this returns. The columns
    /// are those [`Self::edit_target`] asks about, which the caller does once
    /// it has let go of the lock. `describe` is whether they are asked for at
    /// all: a verified apply never reads them, so it does not pay the trip.
    fn run_held(
        &self,
        guard: &mut Option<Session>,
        sql: &str,
        origin: Origin,
        fetch: Fetch,
        cancellable: bool,
        describe: bool,
    ) -> Result<(QueryResult, Vec<ProbedColumn>), DbError> {
        let session = guard.as_mut().expect("acquired with a session");

        let held = if cancellable {
            // Under the lock Cancel takes, so a Cancel either finds the
            // statement running or keeps it from being sent.
            let mut in_flight = self.in_flight();
            let held = fetch.hold()?;
            in_flight.running = true;
            in_flight.stopped = false;
            Some(held)
        } else {
            None
        };
        let ran = self.execute(session, sql, origin, fetch, describe);
        // While it still reads as running: a Cancel let in after this would
        // find nothing running and keep itself for the next statement queued.
        drop(held);
        let stopped = {
            let mut in_flight = self.in_flight();
            in_flight.running = false;
            std::mem::take(&mut in_flight.stopped)
        };

        let limit = self.server.statement_timeout;
        let lost = session.lost.take();
        if stopped || lost.is_some() {
            // The server has no statement timeout, so the timer is dbdelve's,
            // and what it stops has to be stopped the way Cancel stops it.
            let what = match (ran, lost) {
                (None, Some(Lost::TimedOut)) => format!(
                    "The statement ran past the {limit}-second statement timeout and was stopped \
                     by closing its connection."
                ),
                (None, Some(Lost::Panicked(message))) => message,
                (None, Some(Lost::Capped)) => UNCAPPED.into(),
                (None, Some(Lost::Unmoved(message))) => format!("The statement ran, but {message}"),
                (None, None) => CANCELLED.into(),
                // What dbdelve asks after the statement is what was stopped,
                // and the statement's own work stands.
                (Some(ran), lost) => {
                    let after = match lost {
                        Some(Lost::TimedOut) => format!(
                            "a query dbdelve sends after it ran past the {limit}-second statement \
                             timeout."
                        ),
                        Some(Lost::Panicked(message)) => format!("then {message}"),
                        Some(Lost::Capped) => UNCAPPED.into(),
                        Some(Lost::Unmoved(message)) => message,
                        None => "Cancel arrived after that.".into(),
                    };
                    match ran.result {
                        // Whole, so it lands as a result rather than as an
                        // error or as rows a cancel cut short, and the reset
                        // is said beside it.
                        Ok(mut result) => {
                            let reset =
                                self.stop(guard, format!("The statement finished, but {after}"));
                            result.notice = Some(reset.message);
                            return Ok((result, Vec::new()));
                        }
                        Err(error) => {
                            format!("{}\n\nThe statement failed, but {after}", error.message)
                        }
                    }
                }
            };
            return Err(self.stop(guard, what));
        }

        let Some(Ran { result, probed }) = ran else {
            unreachable!("a run that did not finish was stopped or lost the session")
        };
        Ok((result?, probed))
    }

    /// The statement and every round trip that belongs to it, all inside the
    /// one window Cancel and the statement timeout reach. `None` when the
    /// statement itself did not finish.
    fn execute(
        &self,
        session: &mut Session,
        sql: &str,
        origin: Origin,
        fetch: Fetch,
        describe: bool,
    ) -> Option<Ran> {
        let mut statement = sql.to_string();
        let mut before = None;
        if origin != Origin::Internal
            && let Some(Ok(preflight)) = session.trip(&describing(
                &PREFLIGHT_SQL.replace("{statement}", &Engine::SqlServer.quote_literal(sql)),
                origin,
            ))
        {
            let described = &preflight.result;
            before = described
                .rows
                .first()
                .and_then(|row| named(described, row, "open_transactions")?.parse().ok());
            let unreadable = unreadable_columns(described);
            if !unreadable.is_empty() {
                match readable_preview(sql, described).filter(|_| origin == Origin::Generated) {
                    Some(projected) => statement = projected,
                    None => {
                        return Some(Ran {
                            result: Err(plain_error(unreadable_error(&unreadable))),
                            probed: Vec::new(),
                        });
                    }
                }
            }
        }

        let mut skip = 0;
        if let Some((page, offset)) = legacy_page(&statement, origin, || session.needs_top()) {
            statement = page;
            skip = offset;
        }
        let submitted = match origin {
            Origin::User => statement.clone(),
            // A transaction opened or closed inside `sp_executesql` changes
            // `@@TRANCOUNT` across a module boundary, which the server reports
            // as error 266, so an import's brackets go out bare.
            Origin::Generated if crate::sql::is_transaction_bracket(&statement) => {
                statement.clone()
            }
            Origin::Generated if session.repeatable_read => scoped_under(
                &format!("{SESSION_OPTIONS}SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; "),
                &statement,
            ),
            Origin::Generated | Origin::Internal => scoped(&statement),
        };
        // A lone read is stopped at the limit by the server: one row past it
        // says there were more, and nothing past that is sent. A batch of its
        // own rather than a prefix on the user's text, which would move every
        // line number the server reports. Never a write: `SET ROWCOUNT` caps
        // those too, and `sql::stoppable` admits none.
        let capped = fetch.limit.filter(|limit| {
            origin == Origin::User
                && fetch.reads_only
                && *limit <= MAX_ROWCOUNT_LIMIT
                && !session.rowcount
        });
        let capped = match capped {
            Some(limit) => match session.trip(&format!("SET ROWCOUNT {}", limit + 1))? {
                Ok(_) => Some(limit),
                // Nothing was set, so the rows past the limit are drained.
                Err(_) => None,
            },
            None => None,
        };
        // Timed from here, not from the call: one connection serialises a
        // profile's queries, and time spent waiting behind the catalog load is
        // not time the server spent on this statement.
        let started = Instant::now();
        session.in_transit = false;
        let outcome = session.fetching(&submitted, fetch, origin != Origin::Internal, skip)?;
        let elapsed = started.elapsed();
        if origin == Origin::User
            && let Some(set) = sets_rowcount(sql)
        {
            session.rowcount = set;
        }
        let mut result = match outcome {
            Ok(mut collected) => {
                // One submission, one duration: every set of a batch carries
                // the whole batch's time, because that is the only time the
                // protocol reports. The first set's is timed to its last kept
                // row when rows past the limit came after it: draining them
                // is not the wait for the rows on screen.
                collected.result.elapsed = match collected.filled {
                    Some(at) if collected.result.capped_from.is_some() => {
                        at.duration_since(started)
                    }
                    _ => elapsed,
                };
                for set in &mut collected.result.rest {
                    set.elapsed = elapsed;
                }
                Ok(collected)
            }
            Err(error @ tiberius::error::Error::Server(_)) => Err(query_error(&error, sql)),
            // The socket Cancel shut down, rather than anything the server said.
            Err(_) if self.in_flight().stopped => return None,
            Err(error) => {
                session.in_transit = true;
                Err(query_error(&error, sql))
            }
        };
        if capped.is_some() {
            // Taken back whatever the statement did, before anything else is
            // asked. One that cannot be is a session that would cap every
            // statement after it, so it is closed instead: a fresh one starts
            // uncapped.
            let reset = matches!(session.trip("SET ROWCOUNT 0"), Some(Ok(_)));
            if !reset && session.lost.is_none() && !self.in_flight().stopped {
                session.lost = Some(Lost::Capped);
            }
            if let Ok(collected) = &mut result
                && collected.result.capped_from.take().is_some()
            {
                collected.result.stopped = Some(Stopped::AtLimit);
            }
        }
        if origin == Origin::Internal {
            return Some(Ran {
                result: result.map(|collected| collected.result),
                probed: Vec::new(),
            });
        }

        if let Err(error) = result {
            result = Err(transaction_outcome(session, sql, origin, before, error));
        }
        // After a `SET ROWCOUNT`, `@@ROWCOUNT` is that `SET`'s.
        if let Ok(collected) = &mut result
            && collected.sets == 0
            && capped.is_none()
        {
            // tiberius keeps the done tokens to itself, so the count is asked
            // for. It is the last statement's, as Postgres reports it.
            collected.result.rows_affected = session
                .trip("SELECT @@ROWCOUNT")
                .and_then(Result::ok)
                .and_then(|count| count.result.rows.first()?.get(0)?.parse().ok());
        }
        if let Ok(collected) = &mut result
            && origin == Origin::User
            && let Some(before) = before
        {
            still_open(session, sql, before, &mut collected.result);
        }
        // After a failure too: a batch that moved the session and then failed
        // leaves it moved all the same.
        if mentions_use(sql)
            && let Err(moved) = held_to_database(session, &self.server.database)
            && session.lost.is_none()
        {
            result = Err(match result {
                Ok(_) => moved,
                Err(error) => DbError {
                    message: format!("{}\n\n{}", error.message, moved.message),
                    position: error.position,
                },
            });
        }

        let (result, probed) = match result {
            Ok(collected) => {
                let rows = collected.result;
                let probed = if describe && collected.sets == 1 && !rows.columns.is_empty() {
                    describe_columns(session, &statement, &rows.columns, origin)
                } else {
                    Vec::new()
                };
                (Ok(rows), probed)
            }
            Err(error) => (Err(error), Vec::new()),
        };
        Some(Ran { result, probed })
    }

    /// Close what is left of a stopped session and open another, saying what
    /// that cost.
    fn stop(&self, session: &mut Option<Session>, what: String) -> DbError {
        if let Some(socket) = &self.in_flight().socket {
            // The runtime's own handle closes when the session drops, but this
            // second one would keep the connection open behind it.
            let _ = socket.shutdown(Shutdown::Both);
        }
        *session = None;
        if self.alongside {
            return plain_error(what);
        }
        let reconnected = match self.connect() {
            Ok(fresh) => {
                *session = Some(fresh);
                "dbdelve reconnected.".to_string()
            }
            Err(error) => format!("Reconnecting failed: {}", error.message),
        };
        plain_error(format!("{what} {RESET} {reconnected}"))
    }

    /// Which table these rows can be written back to, if any, and when the
    /// answer is no for a reason the user can act on, that reason.
    ///
    /// Every step is allowed to answer "no": an undescribable statement, a
    /// join, a computed column, a key the select omitted. A failure answers
    /// "no" too -- this runs after the user's statement already succeeded, and
    /// must not turn that into an error.
    fn edit_target(
        &self,
        sql: &str,
        probed: &[ProbedColumn],
    ) -> (Option<EditTarget>, Option<String>) {
        let Some((schema, table)) = sole_table(probed) else {
            return (None, None);
        };
        // ponytail: one catalog round trip per result set, no cache. A map from
        // table to key held on the connection is the upgrade path if the trip
        // shows up in query timings.
        let Ok(key) = self.internal_query(&structure_sql(PRIMARY_KEY_SQL, &schema, &table)) else {
            return (None, None);
        };
        let Ok(key) = key
            .rows
            .iter()
            .map(|row| required_cell(&key, row, "column_name").map(str::to_string))
            .collect::<Result<Vec<_>, _>>()
        else {
            return (None, None);
        };
        if !key.is_empty() {
            return (resolve_edit_target(probed, &schema, &table, &key), None);
        }
        // No primary key: the table's rows are named by every column, which
        // takes the columns' types.
        if let Some(why) = not_a_plain_read(sql) {
            return (None, Some(why));
        }
        let Ok(catalog) = self.internal_query(&structure_sql(EDIT_COLUMNS_SQL, &schema, &table))
        else {
            return (None, None);
        };
        match table_columns(&catalog) {
            Some(columns) => resolve_keyless_target(probed, &schema, &table, &columns),
            None => (None, None),
        }
    }

    pub fn databases(&self) -> Result<super::Databases, DbError> {
        let listed = self.internal_query(DATABASES_SQL)?;
        assemble_databases(&listed)
    }

    pub fn databases_cancellable(
        &self,
        cancel: &super::CancelToken,
    ) -> Result<super::Databases, DbError> {
        let listed = self.internal_query_cancellable(DATABASES_SQL, cancel)?;
        assemble_databases(&listed)
    }

    pub fn catalog(&self) -> Result<Catalog, DbError> {
        assemble_catalog(self.internal_query(RELATIONS_SQL)?, QueryResult::default())
    }

    pub fn catalog_cancellable(&self, cancel: &super::CancelToken) -> Result<Catalog, DbError> {
        assemble_catalog(
            self.internal_query_cancellable(RELATIONS_SQL, cancel)?,
            QueryResult::default(),
        )
    }

    pub fn routines(&self) -> Result<Catalog, DbError> {
        assemble_catalog(
            QueryResult::default(),
            self.internal_query(&ROUTINES_SQL.replace("{type}", &type_sql(false)))?,
        )
    }

    pub fn routines_cancellable(&self, cancel: &super::CancelToken) -> Result<Catalog, DbError> {
        assemble_catalog(
            QueryResult::default(),
            self.internal_query_cancellable(
                &ROUTINES_SQL.replace("{type}", &type_sql(false)),
                cancel,
            )?,
        )
    }

    pub fn sequences(&self) -> Result<Catalog, DbError> {
        assemble_sequences(self.internal_query(SEQUENCES_SQL)?)
    }

    pub fn sequences_cancellable(&self, cancel: &super::CancelToken) -> Result<Catalog, DbError> {
        assemble_sequences(self.internal_query_cancellable(SEQUENCES_SQL, cancel)?)
    }

    /// `CREATE SEQUENCE` for `schema.name`, composed from `sys.sequences`.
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
                start: cell("start_value")?,
                increment: cell("increment")?,
                minimum: cell("minimum_value")?,
                maximum: cell("maximum_value")?,
                cycle: cell("cycle")? == "yes",
                cache: cell("cache")?,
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

    pub fn references_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &super::CancelToken,
    ) -> Result<Vec<IncomingKey>, DbError> {
        assemble_references(
            &self.internal_query_cancellable(
                &structure_sql(REFERENCES_SQL, schema, relation),
                cancel,
            )?,
        )
    }

    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.structure_for(schema, relation, false, None)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &super::CancelToken,
    ) -> Result<Structure, DbError> {
        self.structure_for(schema, relation, false, Some(cancel))
    }

    /// Cancel stops it only on a connection of its own ([`Self::alongside`]):
    /// there the reset takes no session of the user's with it, while on the
    /// profile's connection it is a catalog load like any other. There it
    /// stops it between its statements too, where nothing is running to stop.
    pub fn schema_graph(&self, schemas: &[String]) -> Result<SchemaGraph, DbError> {
        self.graph.read(|held| {
            let query = |template: &str| {
                self.run(
                    &template
                        .replace("{type}", &type_sql(false))
                        .replace("{schemas}", &schema_literals(Engine::SqlServer, schemas)),
                    Origin::Internal,
                    Fetch {
                        held: Some(held),
                        ..Fetch::default()
                    },
                    self.alongside,
                )
            };
            let columns = query(GRAPH_COLUMNS_SQL)?;
            let unique_keys = query(GRAPH_UNIQUE_KEYS_SQL)?;
            let foreign_keys = query(GRAPH_FOREIGN_KEYS_SQL)?;
            assemble_schema_graph(schemas, &columns, &unique_keys, &foreign_keys)
        })
    }

    fn structure_for(
        &self,
        schema: &str,
        relation: &str,
        ddl: bool,
        cancel: Option<&super::CancelToken>,
    ) -> Result<Structure, DbError> {
        let types = type_sql(ddl);
        let (column, ddl) = match ddl {
            true => ("QUOTENAME(c.name, '\"')", "1"),
            false => ("c.name", "0"),
        };
        let query = |template: &str| {
            let sql = structure_sql(
                &template
                    .replace("{type}", &types)
                    .replace("{column}", column)
                    .replace("{ddl}", ddl),
                schema,
                relation,
            );
            match cancel {
                Some(cancel) => self.internal_query_cancellable(&sql, cancel),
                None => self.internal_query(&sql),
            }
        };
        let columns = query(STRUCTURE_COLUMNS_SQL)?;
        let indexes = query(STRUCTURE_INDEXES_SQL)?;
        let index_columns = query(STRUCTURE_INDEX_COLUMNS_SQL)?;
        let constraints = query(STRUCTURE_CONSTRAINTS_SQL)?;
        let keys = query(STRUCTURE_FOREIGN_KEYS_SQL)?;
        let mut structure = assemble_structure(columns, indexes, constraints)?;
        attach_index_columns(&mut structure.indexes, &index_columns)?;
        structure.foreign_keys = assemble_foreign_keys(&keys)?;
        Ok(structure)
    }

    /// A view's text is the server's, as it was written. A table's is written
    /// back out of its structure, whose index text stops short of a statement
    /// (`UNIQUE NONCLUSTERED INDEX (a) INCLUDE (b)`) and so has its name and
    /// table put in after `INDEX`.
    ///
    /// ponytail: a disabled or untrusted foreign key is written as an ordinary
    /// one, as a schema export's are not ([`Self::export_ddl`]), and an XML or
    /// spatial index's options are not written; a `NOCHECK` statement per such
    /// key and reading `sys.xml_indexes` / `sys.spatial_index_tessellations`
    /// are the upgrade paths.
    pub fn ddl(&self, schema: &str, relation: &str, kind: RelationKind) -> Result<String, DbError> {
        Ok(self.render_ddl(schema, relation, kind, false, None)?.create)
    }

    pub fn ddl_cancellable(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
        cancel: &super::CancelToken,
    ) -> Result<String, DbError> {
        Ok(self
            .render_ddl(schema, relation, kind, false, Some(cancel))?
            .create)
    }

    /// A table's DDL with its foreign keys left to statements of their own,
    /// each as enforced as it is.
    pub fn export_ddl(&self, schema: &str, relation: &str) -> Result<ExportDdl, DbError> {
        self.render_ddl(schema, relation, RelationKind::Table, true, None)
    }

    /// `added`, the `ALTER TABLE … ADD CONSTRAINT` of each of the table's
    /// foreign keys, as enforced as each is: one not trusted is added without
    /// checking the rows already in, which it may not hold, and one disabled
    /// is then disabled again.
    fn as_enforced(
        &self,
        schema: &str,
        relation: &str,
        added: Vec<String>,
    ) -> Result<Vec<String>, DbError> {
        let unchecked = self.internal_query(&structure_sql(
            "SELECT f.name AS name, CAST(f.is_disabled AS int) AS disabled
             FROM sys.foreign_keys AS f
             WHERE f.parent_object_id = {object} AND f.is_not_trusted = 1",
            schema,
            relation,
        ))?;
        let table = Engine::SqlServer.qualified(schema, relation);
        let plain = format!("ALTER TABLE {table} ADD CONSTRAINT ");
        let mut statements = Vec::with_capacity(added.len());
        for statement in added {
            let state = unchecked.rows.iter().find_map(|row| {
                let name = Engine::SqlServer
                    .quote_identifier(required_cell(&unchecked, row, "name").ok()?);
                statement
                    .strip_prefix(&plain)?
                    .starts_with(&format!("{name} "))
                    .then(|| {
                        (
                            name,
                            required_cell(&unchecked, row, "disabled").ok() == Some("1"),
                        )
                    })
            });
            match state {
                Some((name, disabled)) => {
                    statements.push(statement.replacen(
                        &plain,
                        &format!("ALTER TABLE {table} WITH NOCHECK ADD CONSTRAINT "),
                        1,
                    ));
                    if disabled {
                        statements.push(format!("ALTER TABLE {table} NOCHECK CONSTRAINT {name};"));
                    }
                }
                None => statements.push(statement),
            }
        }
        Ok(statements)
    }

    fn render_ddl(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
        keys_apart: bool,
        cancel: Option<&super::CancelToken>,
    ) -> Result<ExportDdl, DbError> {
        let name = Engine::SqlServer.qualified(schema, relation);
        if let RelationKind::View | RelationKind::MaterializedView = kind {
            let sql = structure_sql(
                "SELECT OBJECT_DEFINITION({object}) AS definition",
                schema,
                relation,
            );
            let result = match cancel {
                Some(cancel) => self.internal_query_cancellable(&sql, cancel)?,
                None => self.internal_query(&sql)?,
            };
            return result
                .rows
                .first()
                .and_then(|row| row.get(0))
                .map(|definition| ExportDdl {
                    create: terminated(definition),
                    foreign_keys: Vec::new(),
                })
                .ok_or_else(|| plain_error(format!("{name} has no definition to show.")));
        }

        let structure = self.structure_for(schema, relation, true, cancel)?;
        // Every SQL Server table has a column, so none means no such table.
        if structure.columns.is_empty() {
            return Err(plain_error(format!("{schema} has no relation {relation}.")));
        }
        let (structure, mut foreign_keys) = match keys_apart {
            true => {
                let (rest, added) =
                    split_foreign_keys(Engine::SqlServer, schema, relation, &structure);
                (rest, self.as_enforced(schema, relation, added)?)
            }
            false => (structure, Vec::new()),
        };
        let mut create = create_table(
            Engine::SqlServer,
            &format!("CREATE TABLE {name}"),
            &structure,
            "",
            |index| match index.definition.split_once("INDEX") {
                Some((kind, rest)) => format!(
                    "CREATE {kind}INDEX {} ON {name}{rest}",
                    Engine::SqlServer.quote_identifier(&index.name)
                ),
                None => index.definition.clone(),
            },
        );
        if keys_apart {
            let (before_rows, after_rows) = self.unchecked_checks(schema, relation)?;
            for statement in before_rows {
                create.push('\n');
                create.push_str(&statement);
            }
            foreign_keys.extend(after_rows);
        }
        Ok(ExportDdl {
            create,
            foreign_keys,
        })
    }

    /// The statements that bring back a table's CHECK constraints that do not
    /// check its rows: a disabled one, or one enabled without checking the
    /// rows it already had, which the catalog calls untrusted. Either may
    /// hold rows it would refuse, so it is disabled right after the table is
    /// created, and an untrusted one is enabled again after the rows, still
    /// without checking them. An ordinary CHECK stays in the `CREATE TABLE`.
    fn unchecked_checks(
        &self,
        schema: &str,
        relation: &str,
    ) -> Result<(Vec<String>, Vec<String>), DbError> {
        let unchecked = self.internal_query(&structure_sql(
            "SELECT c.name AS name, CAST(c.is_disabled AS int) AS disabled
             FROM sys.check_constraints AS c
             WHERE c.parent_object_id = {object} AND c.is_not_trusted = 1
             ORDER BY c.name",
            schema,
            relation,
        ))?;
        let table = Engine::SqlServer.qualified(schema, relation);
        let (mut before_rows, mut after_rows) = (Vec::new(), Vec::new());
        for row in &unchecked.rows {
            let name = Engine::SqlServer.quote_identifier(required_cell(&unchecked, row, "name")?);
            before_rows.push(format!("ALTER TABLE {table} NOCHECK CONSTRAINT {name};"));
            if required_cell(&unchecked, row, "disabled")? != "1" {
                after_rows.push(format!(
                    "ALTER TABLE {table} WITH NOCHECK CHECK CONSTRAINT {name};"
                ));
            }
        }
        Ok((before_rows, after_rows))
    }
}

/// A panic inside the driver would poison the session mutex and take the
/// background thread with it. tiberius has a few (`unimplemented` tokens such as
/// a `FOR BROWSE` result's, a trust store with no roots), and each is a failure
/// to report rather than a crash.
fn guarded<T>(call: impl FnOnce() -> T) -> Result<T, DbError> {
    std::panic::catch_unwind(AssertUnwindSafe(call)).map_err(|panic| {
        let detail = panic
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        plain_error(format!("The SQL Server driver failed: {detail}"))
    })
}

/// The TCP connect and the login, both inside one bound, plus a second handle
/// on the socket for Cancel. `dial` is a tunnel's address, dialled in place of
/// the server's while TLS still verifies the server's name.
async fn login(
    server: &ServerConfig,
    dial: Option<SocketAddr>,
    encryption: EncryptionLevel,
) -> Result<(Tds, std::net::TcpStream), tiberius::error::Error> {
    let mut server = server.clone();
    let bound = Duration::from_secs(CONNECT_TIMEOUT_SECONDS);
    tokio::time::timeout(bound, async {
        // Azure SQL answers a login from inside Azure with the address of the
        // node that holds the database, once.
        let mut redirected = false;
        loop {
            let config = config(&server, encryption);
            let tcp = match dial {
                Some(dial) => TcpStream::connect(dial).await?,
                None => TcpStream::connect(config.get_addr()).await?,
            };
            tcp.set_nodelay(true)?;
            let tcp = tcp.into_std()?;
            let socket = tcp.try_clone()?;
            let tcp = TcpStream::from_std(tcp)?;
            let mut client = match Client::connect(config, tcp.compat_write()).await {
                // Not through a tunnel, which reaches only the server it was
                // opened to; the error names where the login was sent.
                Err(tiberius::error::Error::Routing { host, port })
                    if !redirected && dial.is_none() =>
                {
                    redirected = true;
                    server.host = host;
                    server.port = Some(port);
                    continue;
                }
                other => other?,
            };
            // A session default, like the other engines' statement timeouts,
            // for the user's statements; dbdelve's own assert it again, since
            // the user can `SET` it off (see `transaction_outcome`).
            client
                .simple_query("SET XACT_ABORT ON")
                .await?
                .into_results()
                .await?;
            return Ok((client, socket));
        }
    })
    .await
    .map_err(|_| tiberius::error::Error::Io {
        kind: std::io::ErrorKind::TimedOut,
        message: format!(
            "No answer from {} within {CONNECT_TIMEOUT_SECONDS} seconds.",
            server.endpoint()
        ),
    })?
}

/// What one submission returned: its first result set, with any others behind
/// it in `result.rest`, and how many there were.
struct Collected {
    result: QueryResult,
    sets: usize,
    /// When the first set's kept rows reached the limit.
    filled: Option<Instant>,
}

/// A statement that finished, one way or the other, and where its columns
/// came from when that is worth asking the catalog about.
struct Ran {
    result: Result<QueryResult, DbError>,
    probed: Vec<ProbedColumn>,
}

/// A column of a result dbdelve asked for, by name, null or absent alike.
fn named<'a>(result: &QueryResult, row: &'a Row, name: &str) -> Option<&'a str> {
    let index = result
        .columns
        .iter()
        .position(|column| column.name == name)?;
    row.get(index)
}

/// dbdelve's own SQL, run inside `sp_executesql` behind [`SESSION_OPTIONS`]: a
/// `SET` there lasts until the dynamic batch returns, so whatever the user set
/// is theirs again for their next statement.
fn scoped(sql: &str) -> String {
    scoped_under(SESSION_OPTIONS, sql)
}

fn scoped_under(options: &str, sql: &str) -> String {
    format!(
        "EXEC sp_executesql {}",
        Engine::SqlServer.quote_literal(&format!("{options}{sql}"))
    )
}

/// A question dbdelve asks about a statement, compiling it under the options
/// that statement runs under: a user's own, where `SET QUOTED_IDENTIFIER OFF`
/// makes `"position"` a string rather than a column.
fn describing(sql: &str, origin: Origin) -> String {
    match origin {
        Origin::User => scoped_under(USER_DESCRIBE_OPTIONS, sql),
        Origin::Generated | Origin::Internal => scoped(sql),
    }
}

/// The preflight's columns tiberius cannot decode: its `todo!()`s for
/// sql_variant (98) and every CLR type (240), geography, geometry and
/// hierarchyid among them.
fn unreadable_columns(described: &QueryResult) -> Vec<(usize, String, String)> {
    described
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(named(described, row, "system_type_id"), Some("98" | "240")))
        .map(|(index, row)| {
            (
                index,
                named(described, row, "column_name")
                    .unwrap_or_default()
                    .to_string(),
                named(described, row, "system_type_name")
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

fn unreadable_error(columns: &[(usize, String, String)]) -> String {
    let named = columns
        .iter()
        .map(|(index, name, kind)| match name.is_empty() {
            true => format!("column {} ({kind})", index + 1),
            false => format!("{name} ({kind})"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "The statement was not run: its result would hold {named}, which the SQL Server driver \
         cannot read. A CLR type such as geography reads as text through .ToString(), and \
         sql_variant through CAST(… AS nvarchar(4000))."
    )
}

/// A relation tab's `SELECT *` with every column tiberius cannot decode read
/// as text, under its own name. The expressions have no source column, so the
/// describe leaves them uneditable.
///
/// ponytail: rewrites only the one shape `explorer::preview_sql` writes; a
/// user's own statement is refused instead, never rewritten (hard rule 1).
///
/// The rewrite is what is sent, so it passes `sql::is_generated_select` again
/// (read back through `sql::unpaged`, as the preview was read before paging)
/// rather than riding on the approval the preview it replaced was given (hard
/// rule 2); one that does not is `None`, and the preview is refused.
fn readable_preview(sql: &str, described: &QueryResult) -> Option<String> {
    let rest = sql.strip_prefix("SELECT * FROM ")?;
    let columns = described
        .rows
        .iter()
        .map(|row| {
            let name = Engine::SqlServer.quote_identifier(named(described, row, "column_name")?);
            Some(match named(described, row, "system_type_id")? {
                // Not `.ToString()` or `CAST(… AS nvarchar(max))`, which the
                // gate's grammar cannot read.
                "240" => format!("CONVERT(nvarchar(max), {name}) AS {name}"),
                "98" => format!("CAST({name} AS nvarchar(4000)) AS {name}"),
                _ => name,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("SELECT {} FROM {rest}", columns.join(", "))).filter(|projected| {
        crate::sql::is_generated_select(super::Engine::SqlServer, &crate::sql::unpaged(projected))
    })
}

fn before_2012(version: &str) -> Option<bool> {
    version
        .split_once('.')
        .and_then(|(major, _)| major.parse::<u32>().ok())
        .map(|major| major < 11)
}

/// SQL Server 2008 R2 and earlier cannot parse OFFSET. Ask for at most the
/// ordered prefix through this page and discard earlier rows as they arrive.
/// This trades wire traffic on deep pages for keeping every column as is,
/// without introducing a synthetic row number that can clash with a real one.
/// Like `sql::paged`, only re-spell the limit after the SELECT gate: the
/// grammar has neither TOP nor FETCH.
fn legacy_page(
    sql: &str,
    origin: Origin,
    needs_top: impl FnOnce() -> bool,
) -> Option<(String, usize)> {
    if origin != Origin::Generated {
        return None;
    }
    let (head, offset, rows) = crate::sql::offset_fetch(sql)?;
    let rest = head.strip_prefix("SELECT ")?;
    let end = offset.checked_add(rows)?;
    if !needs_top() || !crate::sql::is_generated_select(Engine::SqlServer, head) {
        return None;
    }
    Some((format!("SELECT TOP ({end}) {rest}"), offset))
}

/// Every set of a submission, each kept to the limit and counted past it. The
/// first set alone is fed, since it is the one the grid shows; the sets behind
/// it are results of their own, kept here until the batch is done.
///
/// `past_limit` is set while the current set's kept rows are at the limit.
async fn collect(
    client: &mut Tds,
    sql: &str,
    fetch: Fetch<'_>,
    past_limit: &std::cell::Cell<bool>,
    mut skip: usize,
) -> Result<Collected, tiberius::error::Error> {
    let mut stream = client.simple_query(sql).await?;
    let mut collected: Vec<QueryResult> = Vec::new();
    let mut types = Vec::new();
    // The current set's rows, kept or not, and kept: a fed row is not in its
    // `rows` to be counted.
    let (mut returned, mut kept) = (0, 0);
    let mut filled = None;

    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(meta) => {
                cap(collected.last_mut(), returned, kept);
                (returned, kept) = (0, 0);
                past_limit.set(false);
                types = meta.columns().iter().map(|c| c.column_type()).collect();
                let columns: Vec<Column> = meta
                    .columns()
                    .iter()
                    .map(|column| Column {
                        name: column.name().to_string(),
                        data_type: Some(type_name(column.column_type()).to_string()),
                    })
                    .collect();
                if collected.is_empty()
                    && let Some(feed) = fetch.feed
                {
                    feed.begin(columns.clone());
                }
                open_set(&mut collected, columns);
            }
            QueryItem::Row(row) => {
                // Earlier rows of a pre-2012 page never reach the grid or
                // count against its cap, whether fed or collected here.
                if skip != 0 {
                    skip -= 1;
                    continue;
                }
                let fed = collected.len() == 1;
                let Some(result) = collected.last_mut() else {
                    continue;
                };
                returned += 1;
                if fetch.full(kept, result.bytes, result.columns.len()) {
                    continue;
                }
                kept += 1;
                if fetch.limit == Some(kept) {
                    past_limit.set(true);
                }
                if fed && fetch.limit == Some(kept) {
                    filled = Some(Instant::now());
                    if let Some(feed) = fetch.feed {
                        feed.fill();
                    }
                }
                // The wire names `datetime` and `smalldatetime` alike; the
                // value says which.
                let mut retyped = false;
                for (column, (_, value)) in result.columns.iter_mut().zip(row.cells()) {
                    if let ColumnData::SmallDateTime(Some(_)) = value
                        && column.data_type.as_deref() != Some("smalldatetime")
                    {
                        column.data_type = Some("smalldatetime".into());
                        retyped = true;
                    }
                }
                let cells = Row::new(
                    row.into_iter()
                        .zip(&types)
                        .map(|(value, kind)| render(&value, *kind)),
                )
                .map_err(|error| tiberius::error::Error::Conversion(error.message.into()))?;
                result.bytes += cells.text_len();
                match fetch.feed.filter(|_| fed) {
                    Some(feed) => {
                        if retyped {
                            feed.retype(result.columns.clone());
                        }
                        feed.push(cells);
                    }
                    None => result.rows.push(cells),
                }
            }
        }
    }
    cap(collected.last_mut(), returned, kept);

    let mut collected = collected_sets(collected);
    collected.filled = filled;
    Ok(collected)
}

/// A set's own count, when the limit kept fewer of its rows than it had.
fn cap(set: Option<&mut QueryResult>, returned: usize, kept: usize) {
    if let Some(set) = set {
        set.capped_from = (returned > kept).then_some(returned);
        set.rows_affected = Some(returned as u64);
    }
}

/// A description opens a result set of its own, where it once started the one
/// kept set over and the last statement of a batch won. Split out of `collect`,
/// with [`collected_sets`], because that is the decision worth a check and
/// `QueryItem` cannot be built outside tiberius.
fn open_set(sets: &mut Vec<QueryResult>, columns: Vec<Column>) {
    sets.push(QueryResult {
        columns,
        ..QueryResult::default()
    });
}

/// One submission's sets as the first of them carrying the rest.
fn collected_sets(mut sets: Vec<QueryResult>) -> Collected {
    // A query's count is the rows it returned, per set, which `cap` has
    // written where it saw the rows. A write's is in the protocol's done
    // tokens, which tiberius keeps to itself, so `execute` asks for it.
    for set in &mut sets {
        set.rows_affected.get_or_insert(set.rows.len() as u64);
    }
    let count = sets.len();
    let mut sets = sets.into_iter();
    let mut result = sets.next().unwrap_or_default();
    result.rest = sets.collect();
    Collected {
        result,
        sets: count,
        filled: None,
    }
}

/// The server's own name for a type, as far as the wire says it. Lengths and
/// precisions are the Structure tab's to show.
fn type_name(kind: ColumnType) -> &'static str {
    match kind {
        ColumnType::Null => "null",
        ColumnType::Bit | ColumnType::Bitn => "bit",
        ColumnType::Int1 => "tinyint",
        ColumnType::Int2 => "smallint",
        ColumnType::Int4 => "int",
        ColumnType::Int8 => "bigint",
        ColumnType::Intn => "int",
        ColumnType::Float4 => "real",
        ColumnType::Float8 | ColumnType::Floatn => "float",
        ColumnType::Money => "money",
        ColumnType::Money4 => "smallmoney",
        ColumnType::Datetime | ColumnType::Datetimen => "datetime",
        ColumnType::Datetime4 => "smalldatetime",
        ColumnType::Daten => "date",
        ColumnType::Timen => "time",
        ColumnType::Datetime2 => "datetime2",
        ColumnType::DatetimeOffsetn => "datetimeoffset",
        ColumnType::Decimaln => "decimal",
        ColumnType::Numericn => "numeric",
        ColumnType::Guid => "uniqueidentifier",
        ColumnType::BigVarBin => "varbinary",
        ColumnType::BigBinary => "binary",
        ColumnType::BigVarChar => "varchar",
        ColumnType::BigChar => "char",
        ColumnType::NVarchar => "nvarchar",
        ColumnType::NChar => "nchar",
        ColumnType::Xml => "xml",
        ColumnType::Udt => "udt",
        ColumnType::Text => "text",
        ColumnType::Image => "image",
        ColumnType::NText => "ntext",
        ColumnType::SSVariant => "sql_variant",
    }
}

/// A value as the server would print it.
///
/// Money is the one value that arrives already lossy: tiberius decodes it to an
/// `f64`, which holds its four decimal places exactly below about 9 × 10¹¹.
fn render(value: &ColumnData<'_>, kind: ColumnType) -> Cell {
    Some(match value {
        ColumnData::U8(value) => value.as_ref()?.to_string(),
        ColumnData::I16(value) => value.as_ref()?.to_string(),
        ColumnData::I32(value) => value.as_ref()?.to_string(),
        ColumnData::I64(value) => value.as_ref()?.to_string(),
        ColumnData::F32(value) => float(*value.as_ref()?),
        ColumnData::F64(value) if matches!(kind, ColumnType::Money | ColumnType::Money4) => {
            format!("{:.4}", value.as_ref()?)
        }
        ColumnData::F64(value) => float(*value.as_ref()?),
        ColumnData::Bit(value) => u8::from(*value.as_ref()?).to_string(),
        ColumnData::String(value) => value.as_ref()?.to_string(),
        ColumnData::Guid(value) => value.as_ref()?.to_string().to_uppercase(),
        // T-SQL's own literal for bytes, so a value copied out of the grid can
        // be pasted into a statement.
        ColumnData::Binary(value) => format!("0x{}", hex::encode_upper(value.as_ref()?)),
        ColumnData::Numeric(value) => {
            let value = value.as_ref()?;
            decimal(value.value(), value.scale())
        }
        ColumnData::Xml(value) => value.as_ref()?.to_string(),
        ColumnData::DateTime(value) => {
            let value = value.as_ref()?;
            // 1/300 s ticks, shown to the millisecond the way the server rounds
            // them: .000, .003, .007.
            let milliseconds = (u64::from(value.seconds_fragments()) * 10 + 1) / 3;
            format!(
                "{} {}",
                date_from_1900(value.days().into()),
                fraction_of_day(milliseconds, 3)
            )
        }
        ColumnData::SmallDateTime(value) => {
            let value = value.as_ref()?;
            format!(
                "{} {}",
                date_from_1900(value.days().into()),
                fraction_of_day(u64::from(value.seconds_fragments()) * 60, 0)
            )
        }
        ColumnData::Time(value) => time(value.as_ref()?),
        ColumnData::Date(value) => date(value.as_ref()?.days().into()),
        ColumnData::DateTime2(value) => datetime2(value.as_ref()?),
        ColumnData::DateTimeOffset(value) => {
            let value = value.as_ref()?;
            let offset = i64::from(value.offset());
            // The wire carries the instant in UTC and the offset beside it;
            // the server prints the local time at that offset.
            let utc = value.datetime2();
            let scale = u32::from(utc.time().scale());
            let per_minute = 60 * 10i64.pow(scale);
            let per_day = 1_440 * per_minute;
            let increments = i64::from(utc.date().days()) * per_day
                + utc.time().increments() as i64
                + offset * per_minute;
            let (days, increments) = (
                increments.div_euclid(per_day),
                increments.rem_euclid(per_day),
            );
            let sign = if offset < 0 { '-' } else { '+' };
            format!(
                "{} {} {sign}{:02}:{:02}",
                date(days),
                fraction_of_day(increments as u64, scale),
                offset.abs() / 60,
                offset.abs() % 60
            )
        }
    })
}

/// The shortest digits that read back as the same value, in exponent form at
/// the magnitudes where `Display` would spell out hundreds of zeros. `1E+308`,
/// the way the server prints it, is also a literal T-SQL reads.
fn float<T: Copy + Into<f64> + std::fmt::Display + std::fmt::UpperExp>(value: T) -> String {
    let magnitude = value.into().abs();
    if magnitude != 0.0 && !(1e-4..1e15).contains(&magnitude) {
        let text = format!("{value:E}");
        match text.contains("E-") {
            true => text,
            false => text.replacen('E', "E+", 1),
        }
    } else {
        value.to_string()
    }
}

/// Days from 0001-01-01, the epoch of every TDS 7.3 date.
fn date(days: i64) -> String {
    // Howard Hinnant's `civil_from_days`, shifted from 1970 to year 1.
    let z = days - 719_162 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The legacy `datetime` and `smalldatetime` count from 1900-01-01.
fn date_from_1900(days: i64) -> String {
    date(days + 693_595)
}

fn time(value: &Time) -> String {
    fraction_of_day(value.increments(), value.scale().into())
}

fn datetime2(value: &DateTime2) -> String {
    format!(
        "{} {}",
        date(value.date().days().into()),
        time(&value.time())
    )
}

/// `HH:MM:SS` plus `scale` digits of fraction, from units of 10^-scale seconds.
fn fraction_of_day(increments: u64, scale: u32) -> String {
    let per_second = 10u64.pow(scale);
    let seconds = increments / per_second;
    let clock = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60
    );
    match scale {
        0 => clock,
        _ => format!(
            "{clock}.{:0width$}",
            increments % per_second,
            width = scale as usize
        ),
    }
}

/// An exact decimal from its unscaled integer, so `decimal(38,10)` keeps every
/// digit a float would drop.
fn decimal(value: i128, scale: u8) -> String {
    let digits = value.unsigned_abs().to_string();
    let scale = usize::from(scale);
    let sign = if value < 0 { "-" } else { "" };
    if scale == 0 {
        return format!("{sign}{digits}");
    }
    let digits = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    format!("{sign}{whole}.{fraction}")
}

/// One result column as the describe names it: where it was read from, if it
/// was read from anywhere. Plumbing between the describe and
/// [`resolve_edit_target`], and it stops in this module.
struct ProbedColumn {
    name: String,
    /// Database, schema and table. Absent for a computed column.
    table: Option<(String, String, String)>,
    column: Option<String>,
    /// Whether the table is in the database this connection is using. An
    /// edit target names a schema and a table and nothing above them.
    local: bool,
    /// Whether the server would accept a positioned `UPDATE` of this column:
    /// false for a computed, identity or rowversion column. It still names its
    /// row's key when it is one -- see [`resolve_edit_target`].
    writable: bool,
}

/// What each column the statement returned was read from, in order.
///
/// Asked after the statement ran, and only of a submission that returned one
/// result set: the describe answers for the *first* result set, which is the
/// one the grid shows only when there is one. It compiles the statement and
/// executes nothing. A column list that disagrees with what came back is
/// nothing known, since everything here is positional.
fn describe_columns(
    session: &mut Session,
    sql: &str,
    columns: &[Column],
    origin: Origin,
) -> Vec<ProbedColumn> {
    let describe = DESCRIBE_SQL.replace("{statement}", &Engine::SqlServer.quote_literal(sql));
    let Some(Ok(collected)) = session.trip(&describing(&describe, origin)) else {
        return Vec::new();
    };
    let described = &collected.result;
    let cell = |row: &Row, name: &str| -> Option<String> {
        let index = described.columns.iter().position(|c| c.name == name)?;
        row.get(index).map(str::to_string)
    };

    let probed: Vec<ProbedColumn> = described
        .rows
        .iter()
        .map(|row| {
            let table = match (
                cell(row, "source_database"),
                cell(row, "source_schema"),
                cell(row, "source_table"),
            ) {
                (Some(database), Some(schema), Some(table)) => Some((database, schema, table)),
                _ => None,
            };
            ProbedColumn {
                name: cell(row, "column_name").unwrap_or_default(),
                local: cell(row, "source_server").is_none()
                    && table.as_ref().map(|(database, ..)| database)
                        == cell(row, "current_database").as_ref(),
                column: table.as_ref().and(cell(row, "source_column")),
                table,
                writable: cell(row, "is_updateable").as_deref() == Some("1"),
            }
        })
        .collect();

    let agrees = probed.len() == columns.len()
        && probed
            .iter()
            .zip(columns)
            .all(|(probed, column)| probed.name == column.name);
    if agrees { probed } else { Vec::new() }
}

/// The one table every column that came from a table came from, when it is in
/// this database. A join is two tables and a row of it is a row of neither.
fn sole_table(probed: &[ProbedColumn]) -> Option<(String, String)> {
    let mut tables = probed
        .iter()
        .filter_map(|column| Some((column.table.as_ref()?, column.local)));
    let (first, local) = tables.next()?;
    let (_, schema, table) = first;
    (local && tables.all(|(other, _)| other == first)).then(|| (schema.clone(), table.clone()))
}

/// The describe decided against the table's key.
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
    let column_of = |column: &ProbedColumn| column.table.as_ref().and(column.column.clone());
    // Two result columns reading the same table column are the two sides of a
    // self-join, and the key located by position would resolve to whichever
    // came first and write the edit at the other row's key.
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
        // A computed, identity or rowversion column is never a `SET` target --
        // the server refuses the `UPDATE` -- but one still names its row's key
        // above, so it is only cleared here, once `keys` no longer needs it.
        columns: probed
            .iter()
            .enumerate()
            .map(|(index, column)| {
                column_of(column).filter(|_| column.writable || keys.contains(&index))
            })
            .collect(),
        keys,
        ..Default::default()
    })
}

/// Why `sql`'s rows are not edited by their values, `None` when they may be.
/// Provenance names a column's table, never which instance of it: the two
/// sides of a self-join each read `t`, and every-column matching would then
/// name a row that is neither. Only a plain read of one table qualifies, read
/// in the `LIMIT` spelling a preview was paged from ([`crate::sql::unpaged`]).
fn not_a_plain_read(sql: &str) -> Option<String> {
    crate::sql::table_read_or_why(Engine::SqlServer, &crate::sql::unpaged(sql))
        .err()
        .map(|why| why.reason().into())
}

/// One column of a table as [`EDIT_COLUMNS_SQL`] describes it.
struct TableColumn {
    name: String,
    /// The catalog's type name, which [`is_matchable`] is asked about.
    data_type: String,
}

/// The table's columns in order, or `None` where the catalog said none (a view,
/// or a table that is not there) or an answer was malformed.
fn table_columns(result: &QueryResult) -> Option<Vec<TableColumn>> {
    let columns = result
        .rows
        .iter()
        .map(|row| {
            Some(TableColumn {
                name: required_cell(result, row, "column_name").ok()?.to_string(),
                data_type: required_cell(result, row, "data_type").ok()?.to_string(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (!columns.is_empty()).then_some(columns)
}

/// Whether `=` against a column's value rendered as text finds it, for the
/// type [`EDIT_COLUMNS_SQL`] names. Fail closed: only types the compose server
/// was seen to match are listed.
///
/// ponytail: a type is added when
/// `tests::live_every_listed_type_matches_its_row_by_its_rendered_text`
/// exercises it. Left off: `xml`, `text`, `ntext` and `image`, which have no `=`
/// (the server answers a comparison with an error, mid-transaction); `geography`,
/// `geometry`, `hierarchyid` and `sql_variant`, which this driver cannot read;
/// `money` and `smallmoney`, which the driver hands over as an `f64`, so two
/// amounts past about 1e12 render alike and one's literal names the other's
/// row; and any alias type, never exercised. `timestamp` is rowversion's
/// `TYPE_NAME`, matched by its bare hex as `live_a_rowversion_filters_by_its_bare_hex`
/// shows, and never set: the server writes it.
fn is_matchable(data_type: &str) -> bool {
    matches!(
        data_type,
        "tinyint"
            | "smallint"
            | "int"
            | "bigint"
            | "decimal"
            | "numeric"
            | "real"
            | "float"
            | "bit"
            | "char"
            | "varchar"
            | "nchar"
            | "nvarchar"
            | "date"
            | "time"
            | "datetime"
            | "datetime2"
            | "smalldatetime"
            | "datetimeoffset"
            | "uniqueidentifier"
            | "binary"
            | "varbinary"
            | "timestamp"
    )
}

/// The target of a result set over a table with no primary key: every column
/// of the table names the row, a NULL as `IS NULL`, the computed, identity and
/// rowversion columns matched but never set. Or the reason it cannot be, when
/// the user can do something about it.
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
    let refusal = |what: String| {
        Some(format!(
            "A table without a primary key is edited by matching every column, and {what}."
        ))
    };
    // Before the shape of the result: a column the driver cannot read is sent
    // as an expression, and the table is still the one it is a column of.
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
        if !probed[at].writable {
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

/// Names are unique per table, so an index's rows are found by its name.
fn attach_index_columns(indexes: &mut [Index], rows: &QueryResult) -> Result<(), DbError> {
    for row in &rows.rows {
        let name = required_cell(rows, row, "object_name")?;
        if let Some(index) = indexes.iter_mut().find(|index| index.name == name) {
            index
                .columns
                .push(required_cell(rows, row, "column_name")?.to_string());
        }
    }
    Ok(())
}

/// A relation name is user data and can contain a quote. `QUOTENAME` brackets
/// it for `OBJECT_ID`, which reads brackets whatever `QUOTED_IDENTIFIER` says.
fn structure_sql(template: &str, schema: &str, relation: &str) -> String {
    let object = format!(
        "OBJECT_ID(QUOTENAME({}) + N'.' + QUOTENAME({}))",
        Engine::SqlServer.quote_literal(schema),
        Engine::SqlServer.quote_literal(relation)
    );
    template.replace("{object}", &object)
}

/// What `sys.sequences` says of a sequence's definition, each as text.
struct SequenceParts<'a> {
    data_type: &'a str,
    start: &'a str,
    increment: &'a str,
    minimum: &'a str,
    maximum: &'a str,
    cycle: bool,
    /// `NO CACHE`, `CACHE`, or `CACHE n`.
    cache: &'a str,
}

/// SQL Server has no function that writes a sequence out, so the statement is
/// composed from `sys.sequences`, every name quoted.
fn compose_sequence(schema: &str, name: &str, parts: &SequenceParts) -> String {
    format!(
        "CREATE SEQUENCE {} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} {} {};",
        Engine::SqlServer.qualified(schema, name),
        parts.data_type,
        parts.start,
        parts.increment,
        parts.minimum,
        parts.maximum,
        if parts.cycle { "CYCLE" } else { "NO CYCLE" },
        parts.cache,
    )
}

/// A literal for a value bound for a column of `data_type`, where the type
/// changes how it is spelled, or `None` for the plain literal.
///
/// A binary value is its hex literal, bare: quoted, it is a string, compared
/// by its UTF-16 bytes, and matches no row. Bare only when it is exactly such
/// a literal, because this is the one way a value enters a statement
/// unquoted. And `N` only where a column needs it: an `nvarchar` literal
/// against a `varchar` key converts the column rather than itself, so the edit
/// scans the index. An ASCII value reads the same in every code page, which is
/// what makes dropping the `N` safe.
pub(super) fn typed_literal(value: &str, data_type: &str) -> Option<String> {
    let lowered = data_type.to_ascii_lowercase();
    let name = lowered.split('(').next().unwrap_or_default().trim();
    let hex = value
        .get(..2)
        .filter(|prefix| prefix.eq_ignore_ascii_case("0x"))
        .and_then(|_| value.get(2..))
        .filter(|digits| {
            digits.len() % 2 == 0 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
    let narrow = matches!(
        name,
        "char"
            | "varchar"
            | "text"
            | "bit"
            | "tinyint"
            | "smallint"
            | "int"
            | "bigint"
            | "decimal"
            | "numeric"
            | "real"
            | "float"
            | "money"
            | "smallmoney"
            | "date"
            | "time"
            | "datetime"
            | "datetime2"
            | "smalldatetime"
            | "datetimeoffset"
            | "uniqueidentifier"
    );
    if let Some(digits) = hex.filter(|_| Engine::SqlServer.is_binary_type(name)) {
        Some(format!("0x{digits}"))
    } else if matches!(name, "datetime" | "smalldatetime")
        && let Some(iso) = iso_datetime(value)
    {
        Some(iso)
    } else if narrow && value.is_ascii() {
        Some(format!("'{}'", value.replace('\'', "''")))
    } else {
        None
    }
}

/// A `datetime` value as `'YYYY-MM-DDThh:mm:ss…'`, the one spelling of it
/// `DATEFORMAT` and `SET LANGUAGE` never reorder: with a space instead of the
/// `T`, or as a bare date, `british` reads `2024-01-02` as the first of
/// February. `None` for anything not shaped like the grid's own rendering.
fn iso_datetime(value: &str) -> Option<String> {
    // Every byte of the shape is ASCII, so matching bytes also keeps the
    // slices below on character boundaries.
    let shaped = |text: &[u8], shape: &[u8]| {
        text.len() == shape.len()
            && text.iter().zip(shape).all(|(byte, want)| match want {
                b'9' => byte.is_ascii_digit(),
                _ => byte == want,
            })
    };
    let bytes = value.as_bytes();
    if bytes.len() < 10 || !shaped(&bytes[..10], b"9999-99-99") {
        return None;
    }
    let time = match &bytes[10..] {
        [] => b" 00:00:00".as_slice(),
        rest => rest,
    };
    let clock = time.len() >= 9 && shaped(&time[..9], b" 99:99:99");
    let fraction = &time[time.len().min(9)..];
    let fraction_ok = match fraction {
        [] => true,
        [b'.', digits @ ..] => !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    let time = value
        .get(11..)
        .filter(|time| !time.is_empty())
        .unwrap_or("00:00:00");
    (clock && fraction_ok).then(|| format!("'{}T{time}'", &value[..10]))
}

fn connect_error(error: &tiberius::error::Error, server: &ServerConfig) -> DbError {
    // A refused connection is the most common failure by a wide margin, and the
    // driver's own wording buries the endpoint. Say what happened, and nothing
    // about what the user should do -- we cannot see their machine.
    if let tiberius::error::Error::Io { kind, .. } = error
        && *kind == std::io::ErrorKind::ConnectionRefused
    {
        return plain_error(format!(
            "Connection refused: nothing is listening on {}",
            server.endpoint()
        ));
    }
    plain_error(describe(error))
}

fn query_error(error: &tiberius::error::Error, sql: &str) -> DbError {
    // The socket broke before the server answered: the batch may have run.
    if matches!(error, tiberius::error::Error::Io { .. }) {
        return super::lost_reply(&describe(error));
    }
    DbError {
        message: describe(error),
        // SQL Server names a line rather than a character, so the offset is
        // where that line starts: true, if less precise than Postgres's.
        // Inside a procedure, trigger or function the line is the module's,
        // which says nothing about the batch; the message names the module.
        position: match error {
            tiberius::error::Error::Server(token) if token.procedure().is_empty() => {
                line_start(sql, token.line())
            }
            _ => None,
        },
    }
}

fn line_start(sql: &str, line: u32) -> Option<usize> {
    match line.checked_sub(1)? {
        0 => Some(0),
        skipped => sql
            .match_indices('\n')
            .nth(skipped as usize - 1)
            .map(|(offset, _)| offset + 1),
    }
}

/// Prefer the server's own message; the driver's wrapper adds the server name,
/// the line and three numbers that mostly repeat it.
fn describe(error: &tiberius::error::Error) -> String {
    match error {
        tiberius::error::Error::Server(token) => token.message().to_string(),
        other => other.to_string(),
    }
}

/// A profile is bound to one database, as on Postgres, and T-SQL is the one
/// dialect here where a statement can move the session to another: the explorer
/// and every statement dbdelve writes name objects by schema alone, so after a
/// `USE` a generated `DELETE` would find the same name in the wrong database.
/// So the session is moved back, and the run reports it.
///
/// ponytail: a word scan for `USE`, not a parse, so a comment or a literal
/// holding the word costs one `DB_NAME()` round trip and nothing else.
fn mentions_use(sql: &str) -> bool {
    sql.split(|character: char| !character.is_alphanumeric() && character != '_')
        .any(|word| word.eq_ignore_ascii_case("use"))
}

/// Whether `sql` leaves a `SET ROWCOUNT` of its own in force: `Some(false)`
/// when its last one is `0`, `None` when it has none.
///
/// ponytail: a word scan, like [`mentions_use`], so one in a comment or a
/// literal counts too; a parse if that ever costs more than a drained read.
fn sets_rowcount(sql: &str) -> Option<bool> {
    let words: Vec<&str> = sql
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|word| !word.is_empty())
        .collect();
    words
        .windows(3)
        .rev()
        .find(|window| {
            window[0].eq_ignore_ascii_case("set") && window[1].eq_ignore_ascii_case("rowcount")
        })
        .map(|window| window[2].parse::<u64>() != Ok(0))
}

/// The startup `statements` on `session`, the first error stopping the rest,
/// kept as a user's own run is: a `SET ROWCOUNT` they leave in force is
/// theirs, so no read caps over it, and a script that leaves the session on
/// another database than the one it started on, `database`, is moved back and
/// refused, since the explorer and every statement dbdelve writes name
/// `database`'s objects. Told apart by `DB_ID()`, not by name: on a
/// case-sensitive server `Sales` and `sales` are two databases.
fn run_startup(
    session: &mut Session,
    statements: &[String],
    database: &str,
) -> Result<(), DbError> {
    let home = match statements.iter().any(|statement| mentions_use(statement)) {
        true => Some(database_id(session)?),
        false => None,
    };
    for statement in statements {
        ask(session, statement).map_err(|error| startup_error(session, error))?;
        if let Some(set) = sets_rowcount(statement) {
            session.rowcount = set;
        }
    }
    let Some(home) = home else {
        return Ok(());
    };
    if database_id(session)? == home {
        return Ok(());
    }
    // Refused either way; moved back so a session kept after the refusal is
    // not left elsewhere.
    let _ = ask(session, &format!("USE [{}]", database.replace(']', "]]")));
    Err(plain_error(format!(
        "The startup script was refused: it moved the session off database {database}, whose \
         objects this connection's explorer and every statement dbdelve writes name."
    )))
}

/// What a startup statement failed with, said where the session was lost and
/// [`ask`] has no words for it: no `run_held` reports that here.
fn startup_error(session: &Session, error: DbError) -> DbError {
    if !error.message.is_empty() {
        return error;
    }
    plain_error(match &session.lost {
        Some(Lost::TimedOut) => format!(
            "A startup statement ran past the {}-second statement timeout and was stopped by \
             closing its connection.",
            session.timeout
        ),
        Some(Lost::Panicked(message)) => message.clone(),
        _ => "The connection was lost while the startup script ran.".into(),
    })
}

/// The server's id of the database the session is on.
fn database_id(session: &mut Session) -> Result<String, DbError> {
    Ok(ask(session, "SELECT DB_ID()")?
        .result
        .rows
        .first()
        .and_then(|row| row.get(0))
        .map(str::to_string)
        .unwrap_or_default())
}

fn ask(session: &mut Session, statement: &str) -> Result<Collected, DbError> {
    match session.trip(statement) {
        Some(result) => result.map_err(|error| plain_error(describe(&error))),
        // The session is lost, which `run` reports in place of this.
        None => Err(plain_error(String::new())),
    }
}

fn current_database(session: &mut Session) -> Result<String, DbError> {
    Ok(first_value(session, "SELECT DB_NAME()")?.unwrap_or_default())
}

fn first_value(session: &mut Session, sql: &str) -> Result<Option<String>, DbError> {
    Ok(ask(session, sql)?
        .result
        .rows
        .first()
        .and_then(|row| row.get(0))
        .map(str::to_string))
}

fn held_to_database(session: &mut Session, database: &str) -> Result<(), DbError> {
    let current = current_database(session)?;
    if current.eq_ignore_ascii_case(database) {
        return Ok(());
    }
    if let Err(error) = ask(session, &format!("USE [{}]", database.replace(']', "]]"))) {
        // Lost, so the run closes it and logs in again on `database`.
        if session.lost.is_none() {
            session.lost = Some(Lost::Unmoved(format!(
                "it moved the session to database {current}, and moving it back to {database} \
                 failed: {}",
                error.message
            )));
        }
        return Err(error);
    }
    Err(plain_error(format!(
        "The statement moved the session to database {current}, and dbdelve moved it back to \
         {database}: this connection's explorer, and every statement dbdelve writes, name \
         {database}'s objects."
    )))
}

/// What a reset session says of itself, in the error [`Connection::stop`]
/// returns.
const RESET: &str = "The connection was reset: the server rolled back any transaction that was \
                     open, and temporary tables and SET options are gone with the session.";

/// Whether `session` is outside any transaction, as a verified apply needs it
/// before its `BEGIN TRANSACTION`: one already open would be nested, and the
/// apply's `COMMIT` would leave its writes uncommitted inside it. So would
/// `IMPLICIT_TRANSACTIONS` on, which opens one at the `BEGIN` itself. Asked
/// bare, not under [`SESSION_OPTIONS`], which turn implicit transactions off
/// inside the batch they scope.
fn outside_transaction(session: &mut Session) -> Result<(), DbError> {
    const PROBE: &str = "SELECT @@TRANCOUNT, @@OPTIONS & 2";
    let collected = match session.trip(PROBE) {
        Some(Ok(collected)) => collected,
        Some(Err(error)) => return Err(query_error(&error, PROBE)),
        None => {
            return Err(plain_error(
                "Whether a transaction is open on this connection could not be read; the \
                 edits were not applied."
                    .into(),
            ));
        }
    };
    let row = collected.result.rows.first();
    let set = |at: usize| row.and_then(|row| row.get(at)).map(|value| value != "0");
    match (set(0), set(1)) {
        (Some(false), Some(false)) => Ok(()),
        (Some(false), Some(true)) => Err(plain_error(IMPLICIT_TRANSACTIONS.into())),
        _ => Err(super::in_a_transaction()),
    }
}

/// What an apply says when the session opens a transaction at each statement.
const IMPLICIT_TRANSACTIONS: &str = "Implicit transactions are on for this connection \
     (SET IMPLICIT_TRANSACTIONS ON); the edits were not applied.";

/// Whether `error` is [`Connection::stop`]'s: the session the statement ran on
/// was closed and replaced, so whether a `COMMIT` that was on its way landed is
/// not known. A [`Connection`] opened beside one ([`Connection::alongside`])
/// says no such thing, and never runs a verified apply.
fn lost_session(error: &DbError) -> bool {
    error.message.contains(RESET)
}

/// `result` of `sql` as a verified sequence may take it. A statement that
/// finished but whose count round trip then reset the session returns whole,
/// with the reset said in its notice, and the server has rolled the
/// transaction back with the session: whatever the sequence sends next would
/// run on its own, so it is an error, not a write. A `COMMIT` that finished
/// stands whatever came after it.
/// A write of a verified apply that came back with rows: a trigger's result
/// set, which `execute` takes as the batch's answer in place of the outer
/// statement's `@@ROWCOUNT`, so the count would be the trigger's rows. Refused,
/// which rolls the apply back, rather than read as a count.
fn counted_alone(sending: Sending, result: QueryResult) -> Result<QueryResult, DbError> {
    match sending {
        Sending::Write(_) if !result.columns.is_empty() || !result.rest.is_empty() => {
            Err(plain_error(
                "A trigger on the table returned rows, so the rows the edit wrote could not be \
                 counted. Nothing was saved."
                    .into(),
            ))
        }
        _ => Ok(result),
    }
}

fn kept_transaction(sql: &str, result: QueryResult) -> Result<QueryResult, DbError> {
    match &result.notice {
        Some(notice) if sql != "COMMIT" && notice.contains(RESET) => {
            Err(plain_error(notice.clone()))
        }
        _ => Ok(result),
    }
}

/// Says so in `result`'s notice when `sql`, which ran whole and ends the
/// transaction, left the one it ended open ([`outlived_end`]): a `COMMIT`
/// takes one level off `@@TRANCOUNT`, so inside a nested `BEGIN
/// TRANSACTION` it commits nothing. Manual's Commit, which opens the next
/// transaction behind its end, is asked too. `before` is the depth the
/// batch started at.
fn still_open(session: &mut Session, sql: &str, before: u64, result: &mut QueryResult) {
    if !ends(sql) {
        return;
    }
    let read = session
        .trip("SELECT @@TRANCOUNT, @@OPTIONS & 2")
        .and_then(Result::ok);
    let row = read
        .as_ref()
        .and_then(|collected| collected.result.rows.first());
    let depth = row.and_then(|row| row.get(0)?.parse::<u64>().ok());
    let implicit = row
        .and_then(|row| row.get(1)?.parse::<u64>().ok())
        .is_some_and(|bit| bit != 0);
    if depth.is_some_and(|depth| outlived_end(sql, before, depth, implicit)) {
        result.notice = Some(match result.notice.take() {
            Some(notice) => format!("{notice}\n\n{}", super::TRANSACTION_STILL_OPEN),
            None => super::TRANSACTION_STILL_OPEN.to_string(),
        });
    }
}

/// Whether `sql` ends a transaction, where it lands or before a `BEGIN
/// TRANSACTION` behind it.
fn ends(sql: &str) -> bool {
    crate::sql::leaves(Engine::SqlServer, sql).transaction == Some(false)
        || crate::sql::ends_transaction(Engine::SqlServer, sql)
}

/// Whether the transaction `sql` ended is still open, `before` being what
/// `@@TRANCOUNT` read as the batch started and `depth` what it reads once
/// it ran, with `implicit` transactions on or not. Nothing is open at depth
/// zero, whatever the option read after the batch says about one before.
///
/// A batch whose only end is a `COMMIT` is told by `before` and the levels
/// opened ahead of it: the `COMMIT` takes one level off, so the old
/// transaction is left when more than one was open as it ran. The final depth
/// cannot say it with `IMPLICIT_TRANSACTIONS` on, where the statements behind
/// a `COMMIT` that ended the old one may open a new level, and a `BEGIN
/// TRANSACTION` two. Ahead of it the depth leaves zero only where the batch
/// starts at zero, and the `COMMIT` that then ran whole found the one level
/// implicit transactions opened, beside the ones `BEGIN TRANSACTION` did.
///
/// Any other batch is read off `depth`: one that ended the outermost level
/// is left with only the levels it opened after its last end, so any deeper
/// is the old transaction still there. With implicit transactions on, the
/// statements after an end that left no level, counted from `before`, may
/// also have opened one more implicitly, and only a depth beyond that says
/// the old one is left.
fn outlived_end(sql: &str, before: u64, depth: u64, implicit: bool) -> bool {
    if depth == 0 || !ends(sql) {
        return false;
    }
    let after = crate::sql::after_last_end(Engine::SqlServer, sql);
    let (whole, rest) = (
        crate::sql::Buffer::for_engine(Engine::SqlServer, sql),
        crate::sql::Buffer::for_engine(Engine::SqlServer, after),
    );
    let (statements, behind) = (whole.statements(), rest.statements());
    let opened_in = |text: &str, ranges: &[std::ops::Range<usize>]| -> u64 {
        (ranges.iter())
            .map(|range| crate::sql::levels_opened(Engine::SqlServer, &text[range.clone()]))
            .fold(0, u64::saturating_add)
    };
    let last_end = (statements.len().checked_sub(behind.len()))
        .and_then(|upto| statements[..upto].split_last());
    if let Some((end, ahead)) = last_end
        && is_commit(&sql[end.clone()])
        && !(ahead.iter()).any(|range| {
            crate::sql::ends_transaction_at_any_depth(Engine::SqlServer, &sql[range.clone()])
        })
    {
        let opened = opened_in(sql, ahead);
        return before
            .saturating_add(opened)
            .saturating_add(u64::from(implicit && before == 0))
            > 1;
    }
    let opened = opened_in(after, behind);
    let zeroed = last_end.is_some_and(|(end, _)| {
        is_bare(&sql[end.clone()], "ROLLBACK")
            || crate::sql::trancount_after(Engine::SqlServer, &sql[..end.end], before, implicit)
                == Some(0)
    });
    let implicitly = u64::from(implicit && zeroed && !behind.is_empty());
    depth > opened.saturating_add(implicitly)
}

/// Whether `statement` is a plain `COMMIT`, which takes one level off
/// `@@TRANCOUNT` at any depth.
fn is_commit(statement: &str) -> bool {
    is_bare(statement, "COMMIT")
}

/// Whether `statement` is `keyword` alone or with `TRAN`, `TRANSACTION` or
/// `WORK`, naming no transaction or savepoint.
fn is_bare(statement: &str, keyword: &str) -> bool {
    let words: Vec<String> = (statement.split_whitespace())
        .map(|word| word.trim_end_matches(';').to_ascii_uppercase())
        .filter(|word| !word.is_empty())
        .collect();
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [first] => *first == keyword,
        [first, "TRAN" | "TRANSACTION" | "WORK"] => *first == keyword,
        _ => false,
    }
}

fn transaction_outcome(
    session: &mut Session,
    sql: &str,
    origin: Origin,
    before: Option<u64>,
    error: DbError,
) -> DbError {
    let Some(before) = before else {
        return error;
    };
    let mut ask = |statement: &str| session.trip(statement).and_then(Result::ok);
    let Some(after) = ask("SELECT @@TRANCOUNT")
        .and_then(|collected| collected.result.rows.first()?.get(0)?.parse::<u64>().ok())
    else {
        return error;
    };
    // Only a batch dbdelve wrote is known to end at its own `COMMIT`.
    let bracketed = origin == Origin::Generated
        && Engine::SqlServer.transaction_start().is_some_and(|start| {
            sql.trim_start()
                .get(..start.len())
                .is_some_and(|word| word.eq_ignore_ascii_case(start))
        });
    let outcome = if after > before {
        // A `ROLLBACK` takes every level, so it is sent only when the batch
        // opened all of them.
        match bracketed && before == 0 {
            true => match ask("ROLLBACK") {
                Some(_) => "The transaction was rolled back: nothing the batch wrote remains.",
                None => "The transaction the batch opened is still open: the rollback failed too.",
            },
            false => "The transaction the batch began is still open.",
        }
    } else if after == 0 && before > 0 {
        ended_outcome(sql, bracketed)
    } else if after > 0
        && !bracketed
        && crate::sql::ends_transaction_at_any_depth(Engine::SqlServer, sql)
    {
        // A compile error stops the batch before its `COMMIT` or `ROLLBACK`
        // runs, and `XACT_ABORT` rolls back only on a runtime one.
        super::TRANSACTION_KEPT_OPEN
    } else if bracketed {
        match before {
            0 => "The transaction did not commit: nothing the batch wrote remains.",
            _ => "Nothing the batch wrote remains, and the transaction open before it still is.",
        }
    } else {
        return error;
    };
    DbError {
        message: format!("{}\n\n{outcome}", error.message),
        position: error.position,
    }
}

/// What a failed batch did to the transaction open before it, now that none
/// is: `XACT_ABORT` rolled it back, unless the batch may have committed it
/// first (`COMMIT; SELECT 1/0`), which leaves the depth at zero just the same.
/// So may a procedure, whose body is not in the text: one that commits and
/// returns raises error 266 with nothing rolled back (`sql::runs_unseen`).
/// A batch dbdelve brackets commits only the level it opened.
fn ended_outcome(sql: &str, bracketed: bool) -> &'static str {
    let may_commit = crate::sql::may_commit(Engine::SqlServer, sql)
        || crate::sql::runs_unseen(Engine::SqlServer, sql);
    match !bracketed && may_commit {
        true => super::TRANSACTION_ENDED,
        false => super::TRANSACTION_ROLLED_BACK,
    }
}

/// Whether a failed connect may have failed at the encryption handshake, the
/// one failure a second attempt without encryption can get past. A refused
/// login or an unreachable host would fail the same way twice, and a second
/// failed login counts against a lockout policy.
fn negotiation_failed(error: &tiberius::error::Error) -> bool {
    match error {
        tiberius::error::Error::Tls(_) => true,
        tiberius::error::Error::Io { kind, .. } => !matches!(
            kind,
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ColumnDefinition, ForeignKey, IndexKind, RelationKind, RoutineKind};
    use crate::filter::{FilterBar, Operator, derived_filter, filter_predicate, relation_sql};
    use crate::result_grid::{NewValue, PendingRow};
    use crate::sql::{self, SortKey};
    use tiberius::numeric::Numeric;
    use tiberius::time::{Date, DateTime, DateTimeOffset, SmallDateTime};

    #[test]
    fn only_generated_pages_on_pre_2012_servers_need_top() {
        assert_eq!(before_2012("10.50.6000.34"), Some(true));
        assert_eq!(before_2012("11.0.2100.60"), Some(false));
        assert_eq!(before_2012("16.0.1000.6"), Some(false));
        assert_eq!(before_2012("unknown"), None);
        let engine = Engine::SqlServer;
        let raw = relation_sql(engine, "dbo", "sales", "", &[], Some(10), 0);
        let paged = sql::paged(engine, &raw, &["id".into()]).unwrap();
        for origin in [Origin::User, Origin::Internal] {
            assert!(legacy_page(&paged, origin, || unreachable!()).is_none());
        }
        assert!(legacy_page(&paged, Origin::Generated, || false).is_none());
        assert_eq!(
            legacy_page(&paged, Origin::Generated, || true),
            Some((
                r#"SELECT TOP (10) * FROM "dbo"."sales" ORDER BY (SELECT NULL), "id""#.into(),
                0
            ))
        );
        let probe = crate::explorer::probe_sql(engine, "dbo", "sales", "");
        let probe = sql::paged(engine, &probe, &[]).unwrap();
        assert_eq!(
            legacy_page(&probe, Origin::Generated, || true),
            Some((
                r#"SELECT TOP (1) 1 FROM "dbo"."sales" ORDER BY (SELECT NULL)"#.into(),
                0
            ))
        );
    }

    #[test]
    fn legacy_page_preserves_filter_and_order_and_bounds_the_prefix() {
        let engine = Engine::SqlServer;
        let raw = relation_sql(
            engine,
            "dbo",
            "sales",
            r#""name" = N' OFFSET 2 ROWS FETCH NEXT 1 ROWS ONLY'"#,
            &[SortKey::new("\"id\"", false)],
            Some(10),
            20,
        );
        let paged = sql::paged(engine, &raw, &[]).unwrap();
        assert_eq!(
            legacy_page(&paged, Origin::Generated, || true),
            Some((r#"SELECT TOP (30) * FROM "dbo"."sales" WHERE "name" = N' OFFSET 2 ROWS FETCH NEXT 1 ROWS ONLY' ORDER BY "id" DESC"#.into(), 20))
        );
        for invalid in [
            "SELECT * FROM t",
            "SELECT * FROM t; DELETE FROM t OFFSET 0 ROWS FETCH NEXT 1 ROWS ONLY",
            "SELECT * FROM t OFFSET 0 ROWS FETCH NEXT 1 ROWS ONLY; DELETE FROM t",
            &format!(
                "SELECT * FROM t OFFSET {} ROWS FETCH NEXT 1 ROWS ONLY",
                usize::MAX
            ),
        ] {
            assert!(legacy_page(invalid, Origin::Generated, || true).is_none());
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_legacy_page_skips_before_counting_the_cap() {
        let connection = live();
        // Exercise the older syntax on the current development server too.
        connection
            .session
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .legacy_paging = Some(true);
        let engine = Engine::SqlServer;
        let raw = relation_sql(engine, "dbo", "measurements", "", &[], Some(10), 10);
        assert!(sql::is_generated_select(engine, &raw));
        let page = sql::paged(engine, &raw, &["id".into()]).unwrap();
        let rows = connection.generated(&page, stoppable(2)).unwrap();
        assert_eq!(rows.capped_from, Some(10));
        assert_eq!(rows.rows.len(), 2);
        assert_eq!(rows.rows[0].get(0), Some("11"));
        assert_eq!(rows.rows[1].get(0), Some("12"));
    }

    /// The server the `live_` tests talk to, from `dbdelve_MSSQL_URL`.
    fn live_config() -> ServerConfig {
        let url = std::env::var("dbdelve_MSSQL_URL").expect("dbdelve_MSSQL_URL is required");
        // The URL's own `sslmode`, `prefer` when it names none: the compose
        // server speaks TLS with a certificate signed by nobody, which `prefer`
        // encrypts to without checking.
        config_from_url(&url).expect("dbdelve_MSSQL_URL should parse")
    }

    #[test]
    fn a_cancel_that_arrived_during_the_login_stops_the_startup_script() {
        let mut waiting = InFlight {
            queued: 1,
            ..InFlight::default()
        };
        assert!(waiting.replaying(None), "no Cancel: the script replays");
        let mut cancelled = InFlight {
            queued: 1,
            cancel_queued: true,
            ..InFlight::default()
        };
        assert!(!cancelled.replaying(None), "the login is dropped instead");
        // Kept for `acquire`, which answers the waiting statement with it.
        assert!(cancelled.cancel_queued);
    }

    #[test]
    fn an_end_inside_a_nested_transaction_is_told_by_the_depth_left() {
        let manual_commit = "COMMIT;\n\nBEGIN TRANSACTION;";
        // Manual's Commit at depth 2 takes one level off and opens one more:
        // nothing committed, and the outer transaction is still open.
        assert!(outlived_end(manual_commit, 2, 2, false));
        assert!(!outlived_end(manual_commit, 1, 1, false));
        assert!(outlived_end("COMMIT", 2, 1, false));
        assert!(!outlived_end("COMMIT", 1, 0, false));
        assert!(outlived_end("COMMIT; BEGIN TRAN; BEGIN TRAN", 2, 3, false));
        assert!(!outlived_end("COMMIT; BEGIN TRAN; BEGIN TRAN", 1, 2, false));
        assert!(!outlived_end(
            "BEGIN TRAN; UPDATE t SET a = 1; COMMIT",
            0,
            0,
            false
        ));
        // A SET in a block opens no level, but the block's BEGIN TRAN does.
        let block = "BEGIN SET NOCOUNT ON; BEGIN TRAN; END; COMMIT;";
        assert!(outlived_end(block, 1, 1, false));
        assert!(!outlived_end(block, 0, 0, false));
        // The block opened two levels, so the COMMIT left one of them open.
        let nested = "BEGIN BEGIN TRAN; BEGIN TRAN; END; COMMIT;";
        assert!(outlived_end(nested, 0, 1, false));
        assert!(outlived_end(nested, 1, 2, false));
        assert!(!outlived_end(
            "COMMIT; BEGIN BEGIN TRAN; BEGIN TRAN; END",
            1,
            2,
            false
        ));
        // The block's ROLLBACK ended the old transaction before its BEGIN TRAN.
        assert!(!outlived_end(
            "BEGIN ROLLBACK; BEGIN TRAN; END; COMMIT; BEGIN TRAN;",
            1,
            1,
            false
        ));
        // A batch that ends nothing is not asked about.
        assert!(!outlived_end("SELECT 1", 3, 3, false));
        assert!(!outlived_end("BEGIN TRANSACTION", 2, 2, false));
    }

    /// With `IMPLICIT_TRANSACTIONS` on, the `BEGIN TRANSACTION` behind a
    /// `COMMIT` that ended the old transaction opens two levels: the depth
    /// after reads as the old one left, and only the depth before can say.
    #[test]
    fn an_implicit_transaction_opened_behind_a_commit_is_not_the_old_one() {
        let manual_commit = "COMMIT;\n\nBEGIN TRANSACTION;";
        assert!(!outlived_end(manual_commit, 1, 2, true), "committed");
        assert!(
            outlived_end(manual_commit, 2, 2, true),
            "nested: one level left"
        );
        assert!(!outlived_end("ROLLBACK; UPDATE t SET a = 1", 3, 1, true));
        assert!(outlived_end("ROLLBACK; UPDATE t SET a = 1", 3, 2, true));
        // Two COMMITs from two levels end the old transaction, and the BEGIN
        // behind them opens two; from three, one level of it is left.
        assert!(!outlived_end("COMMIT; COMMIT; BEGIN TRAN", 2, 2, true));
        assert!(outlived_end("COMMIT; COMMIT; BEGIN TRAN", 3, 2, true));
        // The BEGIN at depth 0 opened two levels, so the COMMIT left one.
        assert!(outlived_end(
            "BEGIN TRAN; UPDATE t SET a = 1; COMMIT; SELECT @@TRANCOUNT",
            0,
            1,
            true
        ));
        // Implicit transactions turned on after the BEGIN opened no level
        // under it, and nothing is open at depth 0.
        assert!(!outlived_end(
            "BEGIN TRANSACTION; SET IMPLICIT_TRANSACTIONS ON; COMMIT",
            0,
            0,
            true
        ));
        // Turning implicit transactions on opens no level of its own.
        assert!(!outlived_end(
            "SET IMPLICIT_TRANSACTIONS ON; COMMIT",
            1,
            0,
            true
        ));
        // Each ends at the same depth from one level as from two: only the
        // depth before says whether the COMMIT ended the old transaction.
        for (batch, depth) in [
            ("COMMIT; BEGIN TRAN; UPDATE t SET a = 1", 2),
            (
                "UPDATE t SET a = 1; COMMIT; BEGIN TRAN; UPDATE t SET a = 1",
                2,
            ),
            ("UPDATE t SET a = 1; COMMIT; UPDATE t SET a = 1", 1),
        ] {
            assert!(!outlived_end(batch, 1, depth, true), "{batch}");
            assert!(outlived_end(batch, 2, depth, true), "{batch}");
        }
        assert!(is_bare("rollback tran", "ROLLBACK") && !is_bare("ROLLBACK TRAN sp", "ROLLBACK"));
        assert!(is_commit("COMMIT") && is_commit("commit tran;") && is_commit("COMMIT WORK"));
        assert!(!is_commit("COMMIT TRAN named") && !is_commit("ROLLBACK"));
    }

    #[test]
    fn a_procedure_that_ended_the_transaction_is_never_said_to_have_rolled_back() {
        // A procedure that commits and returns raises error 266; its body is
        // not in the text, so how the transaction ended is not known.
        for sql in [
            "EXEC dbo.p",
            "EXECUTE dbo.p @a = 1",
            "UPDATE t SET a = 1; EXEC dbo.p",
        ] {
            assert_eq!(
                ended_outcome(sql, false),
                crate::db::TRANSACTION_ENDED,
                "{sql}"
            );
        }
    }

    #[test]
    fn a_failed_batch_that_may_have_committed_never_says_it_rolled_back() {
        for sql in [
            "COMMIT; SELECT 1/0",
            "COMMIT TRANSACTION; SELECT 1/0",
            "UPDATE t SET a = 1; COMMIT; EXEC dbo.p",
            // Text the grammar cannot read, which may still commit.
            "COMMIT TRAN; SELECT TOP 1 x FROM t ORDER BY x OFFSET",
            // A `COMMIT` inside a block or a branch.
            "BEGIN COMMIT; THROW 50000, 'stop', 1; END;",
            "IF 1 = 1 BEGIN COMMIT END; SELECT 1/0",
        ] {
            assert_eq!(
                ended_outcome(sql, false),
                crate::db::TRANSACTION_ENDED,
                "{sql}"
            );
        }
        for sql in ["SELECT 1/0; ROLLBACK", "UPDATE t SET a = 1/0"] {
            assert_eq!(
                ended_outcome(sql, false),
                crate::db::TRANSACTION_ROLLED_BACK,
                "{sql}"
            );
        }
        // dbdelve's own batch commits only the level it opened.
        assert_eq!(
            ended_outcome("BEGIN TRANSACTION; UPDATE t SET a = 1; COMMIT", true),
            crate::db::TRANSACTION_ROLLED_BACK
        );
    }

    #[test]
    fn a_blank_application_name_keeps_dbdelve() {
        let named = |application_name: Option<&str>| {
            application_name_of(&ServerConfig {
                properties: crate::db::Properties {
                    application_name: application_name.map(str::to_string),
                    connect_timeout: None,
                },
                ..ServerConfig::default()
            })
            .to_string()
        };
        assert_eq!(named(None), "DBDelve");
        assert_eq!(named(Some("billing")), "billing");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_driver_properties_reach_the_server() {
        let name = |connection: &Connection| {
            let result = connection
                .query("SELECT APP_NAME()", Fetch::default())
                .expect("the name reads");
            result.rows[0].get(0).map(str::to_string)
        };
        assert_eq!(name(&live()).as_deref(), Some("DBDelve"));
        let config = ServerConfig {
            properties: crate::db::Properties {
                application_name: Some("billing app".into()),
                connect_timeout: None,
            },
            ..live_config()
        };
        let main = Connection::open(&config).expect("the connection opens");
        assert_eq!(name(&main).as_deref(), Some("billing app"));
        assert_eq!(name(&main.alongside()).as_deref(), Some("billing app"));
    }

    fn live() -> Connection {
        Connection::open(&live_config()).expect("connection should open")
    }

    /// A default-schema lookup that loses its session, as one that times out
    /// does, hands back a new login rather than the lost session, which
    /// would fail its first statement without sending it.
    #[test]
    fn a_broken_socket_is_a_lost_reply_and_a_server_error_is_not() {
        let reset = tiberius::error::Error::Io {
            kind: std::io::ErrorKind::ConnectionReset,
            message: "connection reset by peer".into(),
        };
        assert!(query_error(&reset, "UPDATE t SET a = 1").lost_reply());
        let conversion = tiberius::error::Error::Conversion("bad value".into());
        assert!(!query_error(&conversion, "UPDATE t SET a = 1").lost_reply());
    }

    #[test]
    #[ignore = "needs a live SQL Server: set dbdelve_MSSQL_URL"]
    fn live_a_session_the_schema_lookup_lost_is_replaced() {
        let mut connection = live();
        let mut session = connection.connect().expect("a second login");
        session.lost = Some(Lost::TimedOut);
        let mut session = connection
            .read_default_schema(session)
            .expect("the lost session is replaced");
        assert!(session.lost.is_none());
        assert_eq!(
            first_value(&mut session, "SELECT 1").expect("it reaches the server"),
            Some("1".to_string())
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_keep_alive_ping_answers_and_never_waits_on_a_busy_session() {
        let connection = live();
        assert!(connection.ping(&|| true).is_ok(), "an idle session answers");

        // A statement holds the session for as long as it runs; the round
        // skips it rather than queue behind it.
        let busy = connection.session.lock().expect("nothing else holds it");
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

        let unopened = connection.alongside();
        assert!(
            unopened.ping(&|| true).is_ok(),
            "a session never logged in is left alone"
        );
        assert!(
            unopened
                .session
                .lock()
                .expect("nothing else holds it")
                .is_none(),
            "and the ping did not log it in"
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_commit_inside_a_nested_transaction_says_one_is_still_open() {
        let connection = live();
        let run = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .unwrap_or_else(|error| panic!("{sql}: {}", error.message))
        };
        run("BEGIN TRANSACTION");
        run("BEGIN TRANSACTION");
        assert!(crate::db::transaction_still_open(&run("COMMIT")));
        assert!(!crate::db::transaction_still_open(&run("COMMIT")));
        assert!(!crate::db::transaction_still_open(&run("SELECT 1")));
        // Manual's Commit at depth 2 commits nothing either.
        run("BEGIN TRANSACTION");
        run("BEGIN TRANSACTION");
        let manual_commit = "COMMIT;\n\nBEGIN TRANSACTION;";
        assert!(crate::db::transaction_still_open(&run(manual_commit)));
        run("ROLLBACK");
        run("BEGIN TRANSACTION");
        assert!(!crate::db::transaction_still_open(&run(manual_commit)));
        run("ROLLBACK");
        // Under implicit transactions the BEGIN opens two levels, so the
        // COMMIT behind it leaves one.
        run("SET IMPLICIT_TRANSACTIONS ON");
        assert!(crate::db::transaction_still_open(&run(
            "BEGIN TRAN; SELECT 1; COMMIT; SELECT @@TRANCOUNT"
        )));
        run("ROLLBACK");
        // From one level the COMMIT ends it, and the two behind are new.
        run("CREATE TABLE #implicit (a INT)");
        assert!(!crate::db::transaction_still_open(&run(
            "INSERT INTO #implicit VALUES (0); COMMIT; BEGIN TRAN; INSERT INTO #implicit VALUES (1)"
        )));
        run("ROLLBACK");
        run("SET IMPLICIT_TRANSACTIONS OFF");
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_cancel_drops_a_reconnect_stuck_in_its_startup_script() {
        let mut connection = live();
        connection.startup = vec!["WAITFOR DELAY '00:01:00'".to_string()].into();
        *connection.session.lock().unwrap() = None;
        let user = connection.clone();
        let started = Instant::now();
        let run = std::thread::spawn(move || user.query("SELECT 1", Fetch::default()));
        while connection.in_flight().signing_in.is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the login replays"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        connection.cancel().unwrap();

        let error = run
            .join()
            .unwrap()
            .expect_err("the statement was cancelled");
        assert!(
            error.message.starts_with("Cancelled before it started"),
            "{}",
            error.message
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "without the script's wait"
        );
        assert!(
            connection.session.lock().unwrap().is_none(),
            "the login is not kept"
        );
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_the_startup_script_holds_on_every_login() {
        let first_day = |connection: &Connection| {
            let result = connection
                .query("SELECT @@DATEFIRST", Fetch::default())
                .expect("the option reads");
            result.rows[0].get(0).map(str::to_string)
        };
        let plain = live();
        let default = first_day(&plain);
        assert_ne!(default.as_deref(), Some("3"));
        let scripted = live()
            .with_startup(vec!["SET DATEFIRST 3".into()])
            .expect("the script runs");
        assert_eq!(first_day(&scripted).as_deref(), Some("3"));
        // The lazy first login of a session beside it.
        let beside = scripted.alongside();
        assert_eq!(first_day(&beside).as_deref(), Some("3"));
        let database = scripted.current_database().to_string();
        let other = scripted.on_database(&database).expect("a session opens");
        assert_eq!(first_day(&other).as_deref(), Some("3"));
        assert_eq!(
            first_day(&plain),
            default,
            "the script is the session's own"
        );
    }

    #[test]
    fn a_composed_sequence_quotes_names_whatever_they_hold() {
        let parts = SequenceParts {
            data_type: "bigint",
            start: "5",
            increment: "2",
            minimum: "1",
            maximum: "1000",
            cycle: true,
            cache: "NO CACHE",
        };
        assert_eq!(
            compose_sequence("we\"ird]", "t\u{ef}cket no", &parts),
            // As `quote_identifier` spells a name: double quotes, which the
            // server reads under its default `QUOTED_IDENTIFIER ON`, as the
            // table statements do.
            "CREATE SEQUENCE \"we\"\"ird]\".\"t\u{ef}cket no\" AS bigint START WITH 5 \
             INCREMENT BY 2 MINVALUE 1 MAXVALUE 1000 CYCLE NO CACHE;"
        );
        let parts = SequenceParts {
            cycle: false,
            cache: "CACHE 50",
            ..parts
        };
        assert!(compose_sequence("s", "n", &parts).ends_with(" NO CYCLE CACHE 50;"));
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_composed_sequence_recreates_it() {
        const SCHEMA: &str = "dbdelve_sequence_probe";
        let connection = live();
        // A plain sequence, whose cache the server leaves null, a cached one and
        // a decimal one, whose precision the type's name alone drops.
        let probes = [
            ("t\u{ef}cket no", "AS int INCREMENT BY 3 START WITH 7"),
            ("cached", "AS bigint CACHE 25"),
            ("wide", "AS decimal(9, 0) NO CACHE CYCLE"),
        ];
        let drop = |connection: &Connection| {
            let sequences: String = probes
                .iter()
                .map(|(name, _)| {
                    format!(
                        "DROP SEQUENCE IF EXISTS {SCHEMA}.{}; ",
                        Engine::SqlServer.quote_identifier(name)
                    )
                })
                .collect();
            connection
                .query(
                    &format!("{sequences}DROP SCHEMA IF EXISTS {SCHEMA}"),
                    Fetch::default(),
                )
                .expect("the probes should drop");
        };
        let row = |connection: &Connection, name: &str| {
            connection
                .internal_query(&structure_sql(SEQUENCE_PARTS_SQL, SCHEMA, name))
                .expect("the sequence row is read")
                .rows
        };
        drop(&connection);
        // `CREATE SCHEMA` must open its own batch.
        connection
            .query(&format!("CREATE SCHEMA {SCHEMA}"), Fetch::default())
            .expect("the probe schema should be created");
        for (name, options) in probes {
            connection
                .query(
                    &format!(
                        "CREATE SEQUENCE {SCHEMA}.{} {options}",
                        Engine::SqlServer.quote_identifier(name)
                    ),
                    Fetch::default(),
                )
                .expect("the probe sequence should be created");
            let before = row(&connection, name);
            let ddl = connection
                .sequence_ddl(SCHEMA, name)
                .expect("the definition is read");
            connection
                .query(
                    &format!(
                        "DROP SEQUENCE {SCHEMA}.{}",
                        Engine::SqlServer.quote_identifier(name)
                    ),
                    Fetch::default(),
                )
                .expect("the probe sequence should drop");
            let recreated = connection.query(&ddl, Fetch::default());
            let after = row(&connection, name);
            if recreated.is_err() || after != before {
                drop(&connection);
            }
            recreated.expect(&ddl);
            assert_eq!(before.len(), 1, "{name} exists");
            assert_eq!(after, before, "{ddl}");
        }
        drop(&connection);
    }

    /// The compose server as the bastion sees it, by service name and the port
    /// inside the network.
    fn live_tunnelled() -> ServerConfig {
        ServerConfig {
            host: "mssql".into(),
            port: Some(1433),
            ssm: None,
            ssh: crate::db::ssh::live_bastion("dbdelve-bastion"),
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

    fn first(result: &QueryResult) -> Vec<Option<&str>> {
        result.rows[0].iter().collect()
    }

    fn probed(columns: &[(Option<&str>, Option<&str>)]) -> Vec<ProbedColumn> {
        columns
            .iter()
            .map(|(table, column)| ProbedColumn {
                name: column.unwrap_or("?").to_string(),
                table: table.map(|table| ("dbdelve_dev".into(), "dbo".into(), table.into())),
                column: column.map(str::to_string),
                local: true,
                writable: true,
            })
            .collect()
    }

    #[test]
    fn a_url_fills_the_fields_without_inventing_a_port() {
        let config =
            config_from_url("mssql://person%40example.com:pa%20ss@db.example.test/dbdelve_test")
                .unwrap();
        assert_eq!(
            config,
            ServerConfig {
                host: "db.example.test".into(),
                port: None,
                database: "dbdelve_test".into(),
                user: "person@example.com".into(),
                password: "pa ss".into(),
                ..ServerConfig::default()
            }
        );
        let error = config_from_url("mssql://someone@db.example.test/db?encrypt=true").unwrap_err();
        assert!(
            error.contains("encrypt") && error.contains("SQL Server"),
            "{error}"
        );
    }

    #[test]
    fn every_rung_gets_the_encryption_and_trust_it_asked_for() {
        // Hard rule 6 in code. tiberius keeps both settings private, so its
        // own `Debug` is what there is to read them from.
        let settings = |sslmode, root: Option<&str>| {
            let server = ServerConfig {
                sslmode,
                root_certificate: root.map(str::to_string),
                ..ServerConfig::default()
            };
            format!("{:?}", config(&server, encryption(sslmode)))
        };
        let disable = settings(SslMode::Disable, None);
        assert!(disable.contains("encryption: Off") && disable.contains("TrustAll"));
        for mode in [SslMode::Prefer, SslMode::Require] {
            let text = settings(mode, None);
            assert!(
                text.contains("encryption: Required") && text.contains("TrustAll"),
                "{text}"
            );
        }
        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let platform = settings(mode, None);
            assert!(platform.contains("Required") && platform.contains("trust: Default"));
            let pinned = settings(mode, Some("/tmp/ca.pem"));
            assert!(pinned.contains("CaCertificateLocation"), "{pinned}");
            assert!(!pinned.contains("TrustAll"), "{pinned}");
        }
    }

    #[test]
    fn a_float_far_from_one_renders_in_exponent_form() {
        let text = |value: ColumnData<'static>| super::render(&value, ColumnType::Floatn).unwrap();
        assert_eq!(text(ColumnData::F64(Some(1.5))), "1.5");
        assert_eq!(text(ColumnData::F64(Some(3.0))), "3");
        assert_eq!(text(ColumnData::F64(Some(0.0))), "0");
        assert_eq!(text(ColumnData::F64(Some(-0.25))), "-0.25");
        assert_eq!(text(ColumnData::F64(Some(123_456.789))), "123456.789");
        assert_eq!(text(ColumnData::F64(Some(1e308))), "1E+308");
        assert_eq!(text(ColumnData::F64(Some(-1.5e15))), "-1.5E+15");
        assert_eq!(text(ColumnData::F64(Some(1e-300))), "1E-300");
        assert_eq!(text(ColumnData::F64(Some(2.5e-5))), "2.5E-5");
        assert_eq!(text(ColumnData::F32(Some(3.4e38))), "3.4E+38");
        assert_eq!(text(ColumnData::F32(Some(0.1))), "0.1");
        for value in [1e308, -1.5e15, 1e-300, 2.5e-5, f64::MIN_POSITIVE, f64::MAX] {
            let shown = text(ColumnData::F64(Some(value)));
            assert_eq!(shown.parse::<f64>(), Ok(value), "{shown}");
        }
    }

    #[test]
    fn values_render_the_way_the_server_prints_them() {
        let render = |value: ColumnData<'static>| super::render(&value, ColumnType::Null);
        let text = |value: ColumnData<'static>| render(value).expect("not null");

        assert_eq!(render(ColumnData::I32(None)), None);
        assert_eq!(text(ColumnData::Date(Some(Date::new(0)))), "0001-01-01");
        assert_eq!(
            text(ColumnData::Date(Some(Date::new(738_944)))),
            "2024-02-29"
        );
        assert_eq!(
            text(ColumnData::Date(Some(Date::new(3_652_058)))),
            "9999-12-31"
        );
        assert_eq!(
            text(ColumnData::Time(Some(Time::new(452_961_234_567, 7)))),
            "12:34:56.1234567"
        );
        assert_eq!(
            text(ColumnData::Time(Some(Time::new(45_296, 0)))),
            "12:34:56"
        );
        assert_eq!(
            text(ColumnData::DateTime2(Some(DateTime2::new(
                Date::new(738_944),
                Time::new(45_296_123_456, 6)
            )))),
            "2024-02-29 12:34:56.123456"
        );
        // 1/300 s ticks, rounded the way the server prints them.
        let legacy = |days, seconds: u32, ticks| {
            text(ColumnData::DateTime(Some(DateTime::new(
                days,
                seconds * 300 + ticks,
            ))))
        };
        assert_eq!(legacy(45_290, 45_296, 236), "2024-01-01 12:34:56.787");
        assert_eq!(legacy(45_290, 0, 1), "2024-01-01 00:00:00.003");
        assert_eq!(legacy(45_290, 0, 2), "2024-01-01 00:00:00.007");
        assert_eq!(legacy(-53_690, 0, 0), "1753-01-01 00:00:00.000");
        assert_eq!(
            text(ColumnData::SmallDateTime(Some(SmallDateTime::new(
                45_290, 754
            )))),
            "2024-01-01 12:34:00"
        );
        // The instant travels in UTC; the server prints the local time.
        let offset = |seconds, minutes| {
            text(ColumnData::DateTimeOffset(Some(DateTimeOffset::new(
                DateTime2::new(Date::new(739_037), Time::new(seconds, 0)),
                minutes,
            ))))
        };
        assert_eq!(offset(28_800, 120), "2024-06-01 10:00:00 +02:00");
        assert_eq!(offset(84_600, 60), "2024-06-02 00:30:00 +01:00");
        assert_eq!(offset(7_200, -330), "2024-05-31 20:30:00 -05:30");

        let numeric = |value, scale| {
            text(ColumnData::Numeric(Some(Numeric::new_with_scale(
                value, scale,
            ))))
        };
        assert_eq!(numeric(12_500_050, 2), "125000.50");
        assert_eq!(numeric(-1, 2), "-0.01");
        assert_eq!(numeric(0, 2), "0.00");
        assert_eq!(numeric(42, 0), "42");
        assert_eq!(
            super::render(&ColumnData::F64(Some(12.5)), ColumnType::Money).as_deref(),
            Some("12.5000")
        );
        assert_eq!(text(ColumnData::F64(Some(12.5))), "12.5");
        assert_eq!(text(ColumnData::Bit(Some(true))), "1");
        assert_eq!(
            text(ColumnData::Binary(Some(vec![0x00, 0xff].into()))),
            "0x00FF"
        );
        assert_eq!(
            text(ColumnData::Guid(Some(
                tiberius::Uuid::parse_str("018f1f6e-7c2a-7000-8000-00000000000a").unwrap()
            ))),
            "018F1F6E-7C2A-7000-8000-00000000000A"
        );
    }

    #[test]
    fn structure_sql_quotes_a_name_containing_a_quote() {
        assert_eq!(
            structure_sql("WHERE x = {object}", "dbo", "odd'name"),
            "WHERE x = OBJECT_ID(QUOTENAME(N'dbo') + N'.' + QUOTENAME(N'odd''name'))"
        );
    }

    #[test]
    fn index_columns_attach_to_their_index_in_row_order() {
        let index = |name: &str| Index {
            name: name.into(),
            kind: IndexKind::Plain,
            columns: Vec::new(),
            predicate: None,
            definition: String::new(),
        };
        let mut indexes = vec![index("ix_a"), index("ix_b"), index("ix_none")];
        let rows = crate::db::result(
            &["object_name", "column_name"],
            &[
                &[Some("ix_a"), Some("x, y")],
                &[Some("ix_b"), Some("z DESC")],
                &[Some("ix_a"), Some("w")],
            ],
        );
        attach_index_columns(&mut indexes, &rows).unwrap();
        assert_eq!(indexes[0].columns, ["x, y", "w"]);
        assert_eq!(indexes[1].columns, ["z DESC"]);
        assert!(indexes[2].columns.is_empty());
    }

    /// The compose server's database is at level 160, where `STRING_AGG`
    /// works, so no live test would see it come back.
    #[test]
    fn catalog_queries_work_before_concat_and_string_agg() {
        for sql in [
            ROUTINES_SQL,
            TYPE_SQL,
            STRUCTURE_COLUMNS_SQL,
            STRUCTURE_FOREIGN_KEYS_SQL,
            STRUCTURE_INDEXES_SQL,
            STRUCTURE_INDEX_COLUMNS_SQL,
            STRUCTURE_CONSTRAINTS_SQL,
        ] {
            assert!(!sql.contains("STRING_AGG"), "{sql}");
            assert!(!sql.to_ascii_uppercase().contains("CONCAT("), "{sql}");
        }
    }

    #[test]
    fn a_server_line_number_points_at_the_start_of_that_line() {
        let sql = "SELECT 1;\nSELECT nope;\nSELECT 3";
        assert_eq!(line_start(sql, 1), Some(0));
        assert_eq!(line_start(sql, 2), Some(10));
        assert_eq!(&sql[line_start(sql, 3).unwrap()..], "SELECT 3");
        assert_eq!(line_start(sql, 0), None);
        assert_eq!(line_start(sql, 9), None);
    }

    #[test]
    fn only_a_failed_handshake_is_retried_without_encryption() {
        use std::io::ErrorKind;
        use tiberius::error::Error;
        let io = |kind| Error::Io {
            kind,
            message: String::new(),
        };
        assert!(negotiation_failed(&Error::Tls("handshake".into())));
        assert!(negotiation_failed(&io(ErrorKind::UnexpectedEof)));
        assert!(!negotiation_failed(&io(ErrorKind::ConnectionRefused)));
        assert!(!negotiation_failed(&io(ErrorKind::TimedOut)));
        assert!(!negotiation_failed(&Error::Protocol("login".into())));
    }

    #[test]
    fn every_result_set_of_a_batch_is_kept_in_the_order_the_batch_returned_them() {
        let mut sets = Vec::new();
        open_set(&mut sets, vec![named_column("a")]);
        sets.last_mut()
            .unwrap()
            .rows
            .push(Row::new([Some("1")]).unwrap());
        open_set(&mut sets, vec![named_column("b")]);
        sets.last_mut()
            .unwrap()
            .rows
            .push(Row::new([Some("2")]).unwrap());
        sets.last_mut()
            .unwrap()
            .rows
            .push(Row::new([Some("3")]).unwrap());

        let collected = collected_sets(sets);
        assert_eq!(collected.sets, 2);
        assert_eq!(collected.result.columns[0].name, "a");
        assert_eq!(collected.result.rows_affected, Some(1));
        assert_eq!(collected.result.rest.len(), 1);
        let second = &collected.result.rest[0];
        assert_eq!(second.columns[0].name, "b");
        assert_eq!(second.rows.len(), 2);
        assert_eq!(second.rows_affected, Some(2));
        // One level deep, never a tree.
        assert!(second.rest.is_empty());
    }

    fn named_column(name: &str) -> Column {
        Column {
            name: name.into(),
            data_type: None,
        }
    }

    #[test]
    fn a_sql_server_batch_reports_sets_that_have_no_grid() {
        use super::super::RESULT_GRID_LIMIT;

        let mut sets = Vec::new();
        for n in 1..=RESULT_GRID_LIMIT + 2 {
            open_set(&mut sets, vec![named_column(&format!("set_{n}"))]);
        }
        let mut result = collected_sets(sets).result;
        result.notice = Some("Existing notice.".into());
        assert_eq!(result.limit_result_grids(), RESULT_GRID_LIMIT - 1);
        assert_eq!(result.columns[0].name, "set_1");
        assert_eq!(result.rest.last().unwrap().columns[0].name, "set_16");
        result.keep_sets_with_grids(0);
        assert!(result.rest.is_empty());
        assert_eq!(result.columns[0].name, "set_1");
        let messages = [
            "The display limit is 16 result sets. Omitted 2 additional sets.",
            "Could not display 15 additional result sets because no window was available.",
        ];
        assert_eq!(result.messages, messages);
        assert_eq!(
            result.notice.unwrap(),
            ["Existing notice.", messages[0], messages[1]].join("\n\n")
        );
    }

    #[test]
    fn a_preview_reads_unreadable_columns_as_text_and_nothing_else_is_rewritten() {
        let described = QueryResult {
            columns: ["column_name", "system_type_id"]
                .map(|name| Column {
                    name: name.into(),
                    data_type: None,
                })
                .to_vec(),
            rows: [("id", "56"), ("place", "240"), ("extra", "98")]
                .map(|(name, kind)| Row::new([Some(name), Some(kind)]).unwrap())
                .to_vec(),
            ..QueryResult::default()
        };
        assert_eq!(
            readable_preview("SELECT * FROM \"dbo\".\"t\" ORDER BY 1", &described).as_deref(),
            Some(
                "SELECT \"id\", CONVERT(nvarchar(max), \"place\") AS \"place\", \
                 CAST(\"extra\" AS nvarchar(4000)) AS \"extra\" \
                 FROM \"dbo\".\"t\" ORDER BY 1"
            )
        );
        assert_eq!(readable_preview("SELECT id FROM t", &described), None);
        // What is sent is gated again, not only the preview it replaced.
        let paged = "SELECT * FROM \"dbo\".\"t\" ORDER BY (SELECT NULL), \"id\" \
                     OFFSET 0 ROWS FETCH NEXT 100 ROWS ONLY";
        assert!(readable_preview(paged, &described).is_some());
        let smuggled = "SELECT * FROM \"dbo\".\"t\"; DROP TABLE \"dbo\".\"t\"";
        assert_eq!(readable_preview(smuggled, &described), None);
        // The grammar does not read a doubled quote inside a name, so neither
        // does the gate: refused, as a preview of such a table already is.
        let mut odd = described.clone();
        odd.rows[2].replace(&[(0, Some("any\"thing"))]);
        assert_eq!(readable_preview(paged, &odd), None);
        assert_eq!(
            unreadable_columns(&described)
                .iter()
                .map(|(index, ..)| *index)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn scoped_sql_keeps_the_statement_on_its_own_line_numbers() {
        assert!(!SESSION_OPTIONS.contains('\n'));
        assert_eq!(
            scoped("SELECT 'a'"),
            format!("EXEC sp_executesql N'{SESSION_OPTIONS}SELECT ''a'''")
        );
    }

    #[test]
    fn only_a_use_as_a_word_asks_where_the_session_is() {
        assert!(mentions_use("USE master; SELECT 1"));
        assert!(mentions_use("select 1;\nuse [x]"));
        assert!(!mentions_use("SELECT used, user_id FROM reuse"));
    }

    #[test]
    fn the_last_set_rowcount_says_whether_the_users_is_in_force() {
        assert_eq!(sets_rowcount("SELECT 1"), None);
        assert_eq!(sets_rowcount("SET ROWCOUNT 5"), Some(true));
        assert_eq!(sets_rowcount("set rowcount @n; SELECT 1"), Some(true));
        assert_eq!(sets_rowcount("SET ROWCOUNT 5; SET ROWCOUNT 0"), Some(false));
        assert_eq!(sets_rowcount("SET NOCOUNT ON"), None);
    }

    /// A self-join reads one table twice, so a row of it is no row of the
    /// table; a preview, paged or not, and a plain read of it are.
    #[test]
    fn only_a_plain_read_of_a_keyless_table_is_edited_by_its_values() {
        for read in [
            "SELECT * FROM \"dbo\".\"t\" ORDER BY (SELECT NULL) \
             OFFSET 0 ROWS FETCH NEXT 1000 ROWS ONLY",
            "SELECT * FROM \"dbo\".\"t\" WHERE \"bird\" = N'wren' ORDER BY \"bird\" DESC \
             OFFSET 20 ROWS FETCH NEXT 10 ROWS ONLY",
            "SELECT bird, place FROM dbo.t",
        ] {
            assert_eq!(not_a_plain_read(read), None, "{read}");
        }
        for joined in [
            "SELECT a.bird, b.place FROM dbo.t a CROSS JOIN dbo.t b",
            "SELECT a.bird, b.place FROM dbo.t AS a JOIN dbo.t AS b ON a.bird = b.bird",
        ] {
            assert!(not_a_plain_read(joined).is_some(), "{joined}");
        }
    }

    #[test]
    fn sole_table_needs_one_local_table_and_at_least_one() {
        assert_eq!(
            sole_table(&probed(&[(Some("accounts"), Some("id")), (None, None)])),
            Some(("dbo".into(), "accounts".into()))
        );
        assert_eq!(
            sole_table(&probed(&[
                (Some("accounts"), Some("id")),
                (Some("locations"), Some("id")),
            ])),
            None
        );
        assert_eq!(sole_table(&probed(&[(None, None)])), None);
        // A three-part name reads another database, and an edit target has no
        // room to say which.
        let mut elsewhere = probed(&[(Some("accounts"), Some("id"))]);
        elsewhere[0].local = false;
        assert_eq!(sole_table(&elsewhere), None);
    }

    #[test]
    fn an_edit_target_names_real_columns_and_locates_the_whole_key() {
        let target = resolve_edit_target(
            &probed(&[
                (Some("orders"), Some("total")),
                (None, None),
                (Some("orders"), Some("number")),
                (Some("orders"), Some("account_id")),
            ]),
            "dbo",
            "orders",
            &["account_id".to_string(), "number".to_string()],
        )
        .expect("the whole key is present");
        assert_eq!(target.keys, vec![3, 2]);
        assert_eq!(target.columns[1], None);

        // Half a key, and a self-join, are both refused.
        assert!(
            resolve_edit_target(
                &probed(&[(Some("orders"), Some("number"))]),
                "dbo",
                "orders",
                &["account_id".to_string(), "number".to_string()],
            )
            .is_none()
        );
        assert!(
            resolve_edit_target(
                &probed(&[
                    (Some("accounts"), Some("id")),
                    (Some("accounts"), Some("name")),
                    (Some("accounts"), Some("name")),
                ]),
                "dbo",
                "accounts",
                &["id".to_string()],
            )
            .is_none()
        );
    }

    fn keyless(columns: &[(&str, &str)]) -> Vec<TableColumn> {
        columns
            .iter()
            .map(|(name, data_type)| TableColumn {
                name: (*name).to_string(),
                data_type: (*data_type).to_string(),
            })
            .collect()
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
            ("bird", "nvarchar"),
            ("place", "varchar"),
            ("seen", "int"),
            ("weight", "float"),
            ("at", "datetime2"),
        ]);
        let whole = sightings(&["bird", "place", "seen", "weight", "at"]);
        let (target, reason) = resolve_keyless_target(&whole, "dbo", "sightings", &table);
        let target = target.expect("every column is of a listed type");
        assert_eq!(target.schema, "dbo");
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
            "dbo",
            "sightings",
            &table,
        );
        assert_eq!(reordered.expect("reordered").keys, [1, 0, 2, 3, 4]);

        // A computed, identity or rowversion column is matched and never set.
        let mut columns = sightings(&["bird", "label", "n"]);
        columns[1].writable = false;
        let (computed, _) = resolve_keyless_target(
            &columns,
            "dbo",
            "sightings",
            &keyless(&[("bird", "nvarchar"), ("label", "nvarchar"), ("n", "int")]),
        );
        let computed = computed.expect("a computed column is matched");
        assert_eq!(computed.row_match, RowMatch::EveryColumn { fixed: vec![1] });
        assert_eq!(computed.keys, [0, 1, 2]);

        let refused = |column: &str| {
            Some(format!(
                "A table without a primary key is edited by matching every column, \
                 and {column} cannot be matched by its value."
            ))
        };
        // The types `=` errors on, the CLR ones the driver cannot read at all,
        // and the money types the driver reads lossily.
        for data_type in [
            "money",
            "smallmoney",
            "xml",
            "text",
            "ntext",
            "image",
            "geography",
            "geometry",
            "hierarchyid",
            "sql_variant",
            "sysname",
            "",
        ] {
            let (target, reason) = resolve_keyless_target(
                &sightings(&["bird", "shape"]),
                "dbo",
                "sightings",
                &keyless(&[("bird", "nvarchar"), ("shape", data_type)]),
            );
            assert!(target.is_none(), "{data_type}");
            assert_eq!(
                reason,
                refused(&format!("shape ({data_type})")),
                "{data_type}"
            );
        }
        // A column the preview reads as text for the driver is computed beside
        // the real ones, and the table's own type is still what is said.
        let (target, reason) = resolve_keyless_target(
            &probed(&[(Some("sightings"), Some("bird")), (None, None)]),
            "dbo",
            "sightings",
            &keyless(&[("bird", "nvarchar"), ("shape", "geography")]),
        );
        assert!(target.is_none());
        assert_eq!(reason, refused("shape (geography)"));
        for data_type in [
            "tinyint",
            "smallint",
            "int",
            "bigint",
            "decimal",
            "numeric",
            "real",
            "float",
            "bit",
            "char",
            "varchar",
            "nchar",
            "nvarchar",
            "date",
            "time",
            "datetime",
            "datetime2",
            "smalldatetime",
            "datetimeoffset",
            "uniqueidentifier",
            "binary",
            "varbinary",
            "timestamp",
        ] {
            let (target, reason) = resolve_keyless_target(
                &sightings(&["one"]),
                "dbo",
                "sightings",
                &keyless(&[("one", data_type)]),
            );
            assert!(target.is_some(), "{data_type}");
            assert_eq!(reason, None, "{data_type}");
        }

        // A column the result leaves out would be left out of the WHERE.
        let (target, reason) =
            resolve_keyless_target(&sightings(&["bird"]), "dbo", "sightings", &table);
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
        let one = keyless(&[("bird", "nvarchar")]);
        assert_eq!(
            resolve_keyless_target(
                &probed(&[(Some("sightings"), Some("bird")), (None, None)]),
                "dbo",
                "sightings",
                &one,
            ),
            (None, None)
        );
        assert_eq!(
            resolve_keyless_target(&sightings(&["bird", "bird"]), "dbo", "sightings", &one),
            (None, None)
        );
    }

    #[test]
    fn a_computed_or_identity_column_is_not_a_set_target_but_still_locates_its_row() {
        // `id` is the key and not writable (an identity column); `total` is an
        // ordinary column; `label` is a computed column, never part of the key.
        let mut columns = probed(&[
            (Some("orders"), Some("id")),
            (Some("orders"), Some("total")),
            (Some("orders"), Some("label")),
        ]);
        columns[0].writable = false;
        columns[2].writable = false;

        let target = resolve_edit_target(&columns, "dbo", "orders", &["id".to_string()])
            .expect("the key is present");
        assert_eq!(target.keys, vec![0]);
        assert_eq!(
            target.columns[0],
            Some("id".to_string()),
            "a key still names its row"
        );
        assert_eq!(target.columns[1], Some("total".to_string()));
        assert_eq!(
            target.columns[2], None,
            "a computed column is never a SET target"
        );
    }

    #[test]
    #[ignore = "requires the dev bastions and SQL Server configured through dbdelve_SSH_CONFIG and dbdelve_MSSQL_URL"]
    fn live_ssh_a_query_runs_through_the_bastion_and_after_a_reconnect() {
        let connection = Connection::open(&live_tunnelled()).expect("connection should open");
        let result = connection
            .query("SELECT 1 AS one", Fetch::default())
            .expect("query should succeed");
        assert_eq!(result.rows, vec![vec![Some("1".into())]]);

        // Cancel closes the session, so the run reconnects: through the same
        // tunnel, or not at all.
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel should send");
        });
        let error = connection
            .query("WAITFOR DELAY '00:00:30'", Fetch::default())
            .expect_err("the statement should be stopped");
        assert!(error.message.contains("reconnected"), "{}", error.message);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_development_database_is_fully_seeded() {
        let result = live()
            .query(
                "SELECT count(*) AS rows_seeded FROM measurements",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(first(&result), vec![Some("5000")]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_schema_graph_reads_the_seeds_keys_back() {
        use crate::db::graph::seed;

        let graph = live()
            .schema_graph(&["dbo".into()])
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

        let archive = live()
            .schema_graph(&["archive".into()])
            .expect("the graph should read");
        seed::assert_archive_points_at_accounts(&archive, "dbo");
        let both = live()
            .schema_graph(&["dbo".into(), "archive".into()])
            .expect("the graph should read");
        seed::assert_archive_resolves_to_accounts(&both, "dbo", "archive");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_connection_knows_the_logins_default_schema() {
        assert_eq!(live().current_schema(), Some("dbo"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_databases_list_flags_the_one_connected_to() {
        let databases = live().databases().expect("databases should list");

        assert!(databases.names.contains(&"dbdelve_dev".to_string()));
        assert_eq!(databases.current.as_deref(), Some("dbdelve_dev"));
    }

    #[test]
    #[ignore = "requires the compose databases"]
    fn live_a_sequence_is_listed_in_its_own_kind() {
        let connection = live();
        let drop = |connection: &Connection| {
            connection
                .query(
                    "DROP SEQUENCE IF EXISTS dbdelve_sequence_probe.ticket; \
                     DROP SCHEMA IF EXISTS dbdelve_sequence_probe",
                    Fetch::default(),
                )
                .expect("the probe should drop");
        };
        drop(&connection);
        // `CREATE SCHEMA` must open its own batch.
        connection
            .query("CREATE SCHEMA dbdelve_sequence_probe", Fetch::default())
            .expect("the probe schema should be created");
        connection
            .query(
                "CREATE SEQUENCE dbdelve_sequence_probe.ticket",
                Fetch::default(),
            )
            .expect("the probe sequence should be created");

        let second = crate::db::Connection::SqlServer(live())
            .routines(&crate::db::Shown::everything())
            .expect("the second half should read");
        let listed: Vec<_> = second
            .schemas
            .iter()
            .filter(|schema| schema.name == "dbdelve_sequence_probe")
            .map(|schema| schema.sequences.clone())
            .collect();

        drop(&connection);
        assert_eq!(listed, vec![vec!["ticket".to_string()]]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_database_named_in_another_case_is_held_as_the_server_spells_it() {
        let named = live_config().database;
        let connection = Connection::open(&ServerConfig {
            database: named.to_uppercase(),
            ..live_config()
        })
        .expect("a database name is read in any case");

        assert_eq!(connection.current_database(), named);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_session_on_another_database_is_on_it() {
        let profile = live();
        let named = |connection: &Connection| {
            let here = connection
                .query("SELECT DB_NAME()", Fetch::default())
                .unwrap();
            first(&here).first().copied().flatten().map(str::to_string)
        };
        let session = profile
            .on_database("master")
            .expect("a session on another database should open");
        assert_eq!(named(&session).as_deref(), Some("master"));

        let error = session
            .query("USE dbdelve_dev; SELECT 1", Fetch::default())
            .expect_err("leaving the session's database is reported");
        assert!(error.message.contains("moved it back"), "{}", error.message);
        assert_eq!(
            named(&session).as_deref(),
            Some("master"),
            "the hold restores the session's own database, not the profile's"
        );
        assert_eq!(
            named(&profile).as_deref(),
            Some("dbdelve_dev"),
            "the profile's own connection is where it was"
        );
    }

    /// The bound entry points of [`crate::db::Connection`] are what a bound
    /// tab and an object tab of that database run through, so this drives them
    /// rather than the driver: a `USE` through `query_bound` must not carry a
    /// later `generated_bound` statement, which names its schema and no
    /// database, to another database.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_bound_session_is_put_back_by_the_server_after_a_use() {
        let session = crate::db::Connection::SqlServer(
            live()
                .on_database("master")
                .expect("a session on another database should open"),
        );
        let cancel = crate::db::CancelToken::alongside();
        let named = |session: &crate::db::Connection| {
            let read = session
                .generated_bound(None, "SELECT DB_NAME()", &cancel, None, None)
                .expect("the read runs");
            first(&read).first().copied().flatten().map(str::to_string)
        };
        assert_eq!(named(&session).as_deref(), Some("master"));

        let moved = session
            .query_bound(None, "USE dbdelve_dev", &cancel, Fetch::default())
            .expect_err("a statement that moves the session says it was moved back");
        assert!(moved.message.contains("moved it back"), "{}", moved.message);
        assert_eq!(
            named(&session).as_deref(),
            Some("master"),
            "an edit applied from a bound tab's grid is not carried to the database a USE named"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_blank_database_holds_a_use_to_where_the_login_landed() {
        let connection = Connection::open(&ServerConfig {
            database: String::new(),
            ..live_config()
        })
        .expect("a blank database should connect");
        let landed = connection
            .databases()
            .unwrap()
            .current
            .expect("a login lands somewhere");
        assert_eq!(connection.current_database(), landed);

        let elsewhere = if landed == "master" {
            "tempdb"
        } else {
            "master"
        };
        let error = connection
            .query(&format!("USE {elsewhere}; SELECT 1"), Fetch::default())
            .expect_err("leaving the database the login landed in is reported");
        assert!(error.message.contains("moved it back"), "{}", error.message);
        let here = connection
            .query("SELECT DB_NAME()", Fetch::default())
            .unwrap();
        assert_eq!(first(&here), vec![Some(landed.as_str())]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_row_limit_keeps_each_sets_first_rows_and_counts_the_rest() {
        let connection = live();
        let feed = crate::db::Feed::default();
        let result = connection
            .query(
                "SELECT TOP 10 id FROM measurements ORDER BY id; \
                 SELECT TOP 5 id FROM measurements ORDER BY id",
                Fetch {
                    limit: Some(3),
                    feed: Some(&feed),
                    ..Fetch::default()
                },
            )
            .expect("query should succeed");
        let fed = feed.take();

        // The first set is the grid's, fed with its types as it arrives.
        assert!(result.rows.is_empty());
        assert_eq!(fed.rows.len(), 3);
        assert_eq!(fed.columns[0].data_type.as_deref(), Some("bigint"));
        assert_eq!(result.capped_from, Some(10));
        // The set behind it is a result of its own, kept and capped here.
        assert_eq!(result.rest.len(), 1);
        assert_eq!(result.rest[0].rows.len(), 3);
        assert_eq!(result.rest[0].capped_from, Some(5));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_query_round_trip() {
        let result = live()
            .query(
                "SELECT 1 AS id, N'alpha' AS label UNION ALL SELECT 2, NULL",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(names(&result), vec!["id", "label"]);
        assert_eq!(types(&result), vec![Some("int"), Some("nvarchar")]);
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

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_every_result_set_of_a_batch_comes_back_in_order() {
        let connection = live();
        // The batch is the unit here, so a selection holding two statements is
        // one submission -- and both its sets are kept, the first in the
        // result and the rest behind it, each becoming its own chip. Splitting
        // is what gets the other engines the same thing.
        let result = connection
            .query("SELECT 1 AS a, 2 AS b; SELECT 4 AS d", Fetch::default())
            .expect("query should succeed");
        assert_eq!(names(&result), vec!["a", "b"]);
        assert_eq!(result.rows, vec![vec![Some("1".into()), Some("2".into())]]);
        assert_eq!(result.rest.len(), 1);
        assert_eq!(names(&result.rest[0]), vec!["d"]);
        assert_eq!(result.rest[0].rows, vec![vec![Some("4".into())]]);
        // More than one result set, so the describe cannot say which it
        // described and none of this is editable.
        assert!(result.edit.is_none());

        let empty = connection
            .query(
                "SELECT 1 AS id, N'x' AS label WHERE 1 = 0",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(names(&empty), vec!["id", "label"]);
        assert!(empty.rows.is_empty());
        assert!(empty.rest.is_empty());

        // A write returns no rows, and its count. No result set, so nothing
        // trails it either.
        let write = connection
            .query(
                "DECLARE @t TABLE (id int); INSERT INTO @t VALUES (1)",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert!(write.columns.is_empty());
        assert_eq!(write.rows_affected, Some(1));
        assert!(write.rest.is_empty());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_sql_server_batch_can_return_more_sets_than_the_grid_limit() {
        use super::super::RESULT_GRID_LIMIT;

        let batch = format!(
            "DECLARE @n int = 1;
             WHILE @n <= {} BEGIN
                 SELECT @n AS item;
                 SET @n += 1;
             END",
            RESULT_GRID_LIMIT + 2
        );
        let mut result = live().query(&batch, Fetch::default()).unwrap();
        assert_eq!(result.rest.len(), RESULT_GRID_LIMIT + 1);
        assert_eq!(result.limit_result_grids(), RESULT_GRID_LIMIT - 1);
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
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_every_seeded_type_renders_as_the_server_prints_it() {
        let result = live()
            .query(
                "SELECT
                    CAST('2024-02-29' AS date) AS a_date,
                    CAST('12:34:56.1234567' AS time(7)) AS a_time,
                    CAST('2024-03-10 18:45:12.123456' AS datetime2(6)) AS a_datetime2,
                    CAST('2024-01-01 12:34:56.787' AS datetime) AS a_datetime,
                    CAST('2024-01-01 12:34:29' AS smalldatetime) AS a_smalldatetime,
                    CAST('2024-06-01 10:00:00 +02:00' AS datetimeoffset(0)) AS a_offset,
                    CAST(-0.01 AS decimal(14, 2)) AS a_decimal,
                    CAST(12.5 AS money) AS a_money,
                    CAST(1 AS bit) AS a_bit,
                    CAST('018f1f6e-7c2a-7000-8000-000000000001' AS uniqueidentifier) AS a_guid,
                    CONVERT(varbinary(6), '00010203feff', 2) AS a_binary,
                    CAST(N'<a>b</a>' AS xml) AS a_xml,
                    CAST(1.5 AS float) AS a_float,
                    CAST(2.5 AS real) AS a_real,
                    CAST(7 AS tinyint) AS a_tinyint,
                    CAST(9007199254740993 AS bigint) AS a_bigint,
                    N'李小龍 🐉' AS a_unicode",
                Fetch::default(),
            )
            .expect("query should succeed");

        assert_eq!(
            first(&result),
            vec![
                Some("2024-02-29"),
                Some("12:34:56.1234567"),
                Some("2024-03-10 18:45:12.123456"),
                Some("2024-01-01 12:34:56.787"),
                Some("2024-01-01 12:34:00"),
                Some("2024-06-01 10:00:00 +02:00"),
                Some("-0.01"),
                Some("12.5000"),
                Some("1"),
                Some("018F1F6E-7C2A-7000-8000-000000000001"),
                Some("0x00010203FEFF"),
                Some("<a>b</a>"),
                Some("1.5"),
                Some("2.5"),
                Some("7"),
                Some("9007199254740993"),
                Some("李小龍 🐉"),
            ]
        );
        assert_eq!(
            types(&result),
            [
                "date",
                "time",
                "datetime2",
                "datetime",
                "smalldatetime",
                "datetimeoffset",
                "decimal",
                "money",
                "bit",
                "uniqueidentifier",
                "varbinary",
                "xml",
                "float",
                "real",
                "tinyint",
                "bigint",
                "nvarchar",
            ]
            .map(Some)
        );

        // And seeded rows, read back as stored.
        let seeded = live()
            .query(
                "SELECT a.external_id, a.balance, a.created_at, o.placed_at
                 FROM accounts AS a JOIN orders AS o ON o.account_id = a.id
                 WHERE o.number = 2001",
                Fetch::default(),
            )
            .expect("query should succeed");
        assert_eq!(
            first(&seeded),
            vec![
                Some("018F1F6E-7C2A-7000-8000-000000000002"),
                Some("8192.00"),
                Some("2024-02-29 12:00:00.000000"),
                Some("2024-06-12 16:15:00 +00:00"),
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_catalog_round_trip() {
        let connection = live();
        let mut catalog = connection.catalog().expect("catalog should load");
        catalog.merge(connection.routines().expect("routines should load"));
        let dbo = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == "dbo")
            .expect("dbo should exist");

        assert!(dbo.relations.iter().any(|relation| {
            relation.name == "accounts" && relation.kind == RelationKind::Table
        }));
        assert!(dbo.relations.iter().any(|relation| {
            relation.name == "account_overview" && relation.kind == RelationKind::View
        }));
        assert!(
            dbo.relations
                .iter()
                .any(|relation| { relation.name == "accounts" && relation.size.is_some() })
        );
        assert!(
            dbo.relations
                .iter()
                .any(|relation| { relation.name == "account_overview" && relation.size.is_none() })
        );
        let label = dbo
            .routines
            .iter()
            .find(|routine| routine.name == "account_label")
            .expect("the seeded function is listed");
        assert_eq!(label.kind, RoutineKind::Function);
        assert_eq!(label.identity_arguments, "@account_id bigint");
        assert_eq!(label.result_type, "nvarchar(400)");
        assert!(label.definition.contains("RETURNS nvarchar(400)"));
        assert!(dbo.routines.iter().any(|routine| {
            routine.name == "deactivate_account" && routine.kind == RoutineKind::Procedure
        }));
        assert!(
            catalog
                .schemas
                .iter()
                .any(|schema| schema.name == "archive")
        );
        // The server's own schemas are not the user's.
        assert!(
            !catalog
                .schemas
                .iter()
                .any(|schema| schema.name == "sys" || schema.name == "INFORMATION_SCHEMA")
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_export_ddl_adds_foreign_keys_after_the_rows() {
        let connection = live();
        let setup = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .expect("the fixture statements should run");
        };
        setup(
            "DROP TABLE IF EXISTS dbdelve_test_export_child; \
             DROP TABLE IF EXISTS dbdelve_test_export_parent; \
             CREATE TABLE dbdelve_test_export_parent (id bigint NOT NULL PRIMARY KEY); \
             CREATE TABLE dbdelve_test_export_child (id bigint NOT NULL PRIMARY KEY, \
                 parent_id bigint NULL, \
                 CONSTRAINT dbdelve_test_export_fk FOREIGN KEY (parent_id) \
                     REFERENCES dbdelve_test_export_parent (id))",
        );
        let exported = connection.export_ddl("dbo", "dbdelve_test_export_child");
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
            "ALTER TABLE \"dbo\".\"dbdelve_test_export_child\" \
             ADD CONSTRAINT \"dbdelve_test_export_fk\" FOREIGN KEY"
        ));
        setup("CREATE TABLE dbdelve_test_export_parent (id bigint NOT NULL PRIMARY KEY)");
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
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_ddl_of_a_table_and_a_view_reads_back_as_their_create_statements() {
        let connection = live();
        connection
            .query(
                "DROP TABLE IF EXISTS dbdelve_test_ddl; \
                 CREATE TABLE dbdelve_test_ddl (id int NOT NULL, note nvarchar(40) NULL); \
                 CREATE INDEX dbdelve_test_ddl_note ON dbdelve_test_ddl (note DESC) INCLUDE (id)",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let indexed = connection.ddl("dbo", "dbdelve_test_ddl", RelationKind::Table);
        connection
            .query("DROP TABLE dbdelve_test_ddl", Fetch::default())
            .expect("the fixture table should be cleaned up");
        let table = connection
            .ddl("dbo", "accounts", RelationKind::Table)
            .expect("the table's DDL should load");
        let view = connection
            .ddl("dbo", "account_overview", RelationKind::View)
            .expect("the view's DDL should load");

        assert!(
            table.starts_with(
                "CREATE TABLE \"dbo\".\"accounts\" (\n    \
                 \"id\" bigint IDENTITY(1,1) NOT NULL,"
            ),
            "{table}"
        );
        assert!(table.contains("PRIMARY KEY CLUSTERED (\"id\")"), "{table}");
        assert!(table.contains("CHECK ("), "{table}");
        assert_eq!(
            indexed.expect("the indexed table's DDL should load"),
            "CREATE TABLE \"dbo\".\"dbdelve_test_ddl\" (\n    \"id\" int NOT NULL,\n    \
             \"note\" nvarchar(40)\n);\nCREATE NONCLUSTERED INDEX \"dbdelve_test_ddl_note\" \
             ON \"dbo\".\"dbdelve_test_ddl\" (\"note\" DESC) INCLUDE (\"id\");"
        );
        assert!(
            view.starts_with("CREATE VIEW account_overview AS"),
            "{view}"
        );
        assert!(view.ends_with(';'), "{view}");
        let missing = |kind| {
            connection
                .ddl("dbo", "dbdelve_test_ddl_missing", kind)
                .unwrap_err()
                .message
        };
        assert_eq!(
            missing(RelationKind::Table),
            "dbo has no relation dbdelve_test_ddl_missing."
        );
        assert_eq!(
            missing(RelationKind::View),
            "\"dbo\".\"dbdelve_test_ddl_missing\" has no definition to show."
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_ddl_of_a_nonclustered_descending_key_and_quoted_columns_runs_again() {
        let connection = live();
        let ddl = || connection.ddl("dbo", "dbdelve_test_ddl_keys", RelationKind::Table);
        let drop = "DROP TABLE IF EXISTS dbdelve_test_ddl_keys";
        connection
            .query(
                &format!(
                    "{drop}; \
                 CREATE TABLE dbdelve_test_ddl_keys ( \
                     id int NOT NULL, \
                     [order] int NULL, \
                     [my col] int NULL, \
                     twice AS (id * 2) PERSISTED, \
                     CONSTRAINT dbdelve_test_ddl_keys_pk PRIMARY KEY NONCLUSTERED (id DESC), \
                     CONSTRAINT dbdelve_test_ddl_keys_uq UNIQUE ([my col]), \
                     CONSTRAINT dbdelve_test_ddl_keys_fk FOREIGN KEY ([my col]) \
                         REFERENCES dbdelve_test_ddl_keys (id)); \
                 CREATE CLUSTERED INDEX dbdelve_test_ddl_keys_order \
                     ON dbdelve_test_ddl_keys ([order])"
                ),
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        // The Structure tab's key text is unchanged by what the DDL spells.
        let key = connection
            .structure("dbo", "dbdelve_test_ddl_keys")
            .map(|structure| structure.row_key());
        let written = ddl();
        let rerun = written.as_ref().map_err(Clone::clone).and_then(|written| {
            connection.query(drop, Fetch::default())?;
            connection.query(written, Fetch::default())?;
            ddl()
        });
        connection
            .query(drop, Fetch::default())
            .expect("the fixture table should be cleaned up");

        assert_eq!(key, Ok(vec!["id".to_string()]));
        let written = written.expect("the DDL should load");
        assert_eq!(rerun.as_ref(), Ok(&written));
        for expected in [
            "\"twice\" AS ([id]*(2)) PERSISTED,",
            "CONSTRAINT \"dbdelve_test_ddl_keys_pk\" PRIMARY KEY NONCLUSTERED (\"id\" DESC),",
            "CONSTRAINT \"dbdelve_test_ddl_keys_uq\" UNIQUE NONCLUSTERED (\"my col\")",
            "FOREIGN KEY (\"my col\") REFERENCES",
            "CREATE CLUSTERED INDEX \"dbdelve_test_ddl_keys_order\" ON \
             \"dbo\".\"dbdelve_test_ddl_keys\" (\"order\");",
        ] {
            assert!(written.contains(expected), "{expected} in {written}");
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_structure_round_trip() {
        let structure = live()
            .structure("dbo", "accounts")
            .expect("structure should load");

        assert!(structure.columns.contains(&ColumnDefinition {
            choices: Vec::new(),
            name: "id".into(),
            data_type: "bigint".into(),
            nullable: false,
            // The server supplies it, and no default constraint says so.
            default: Some("IDENTITY(1,1)".into()),
            comment: None,
        }));
        assert!(structure.columns.iter().any(|column| {
            column.name == "email" && column.nullable && column.data_type == "nvarchar(200)"
        }));
        assert!(
            structure
                .columns
                .iter()
                .any(|column| column.name == "balance" && column.data_type == "decimal(14,2)")
        );
        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.definition == "PRIMARY KEY (id)")
        );
        assert!(
            structure
                .constraints
                .iter()
                .any(|constraint| constraint.name == "CK_accounts_plan"
                    && constraint.definition.starts_with("CHECK "))
        );
        assert!(
            structure
                .indexes
                .iter()
                .any(|index| index.kind == IndexKind::Primary && index.columns == ["id"]),
            "the primary key is an index: {:?}",
            structure.indexes
        );
        assert!(structure.foreign_keys.is_empty());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_foreign_keys_arrive_one_column_per_key_position_across_schemas() {
        let connection = live();
        let items = connection
            .structure("dbo", "order_items")
            .expect("structure should load");
        assert_eq!(
            items.foreign_keys,
            vec![
                ForeignKey {
                    column: "order_account_id".into(),
                    referenced_schema: "dbo".into(),
                    referenced_table: "orders".into(),
                    referenced_column: "account_id".into(),
                },
                ForeignKey {
                    column: "order_number".into(),
                    referenced_schema: "dbo".into(),
                    referenced_table: "orders".into(),
                    referenced_column: "number".into(),
                },
            ]
        );
        assert!(
            items
                .constraints
                .iter()
                .any(|constraint| constraint.definition
                    == "FOREIGN KEY (order_account_id, order_number) \
                    REFERENCES \"dbo\".\"orders\" (\"account_id\", \"number\")"),
            "{:?}",
            items.constraints
        );

        let closed = connection
            .structure("archive", "closed_accounts")
            .expect("structure should load");
        assert_eq!(
            closed.foreign_keys,
            vec![ForeignKey {
                column: "account_id".into(),
                referenced_schema: "dbo".into(),
                referenced_table: "accounts".into(),
                referenced_column: "id".into(),
            }]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_column_comment_reads_back_and_an_uncommented_column_has_none() {
        let connection = live();
        connection
            .query(
                "IF OBJECT_ID('dbo.dbdelve_test_comments') IS NOT NULL \
                     DROP TABLE dbo.dbdelve_test_comments; \
                 CREATE TABLE dbo.dbdelve_test_comments (id bigint, note nvarchar(20)); \
                 EXEC sys.sp_addextendedproperty N'MS_Description', N'The row''s key', \
                     N'SCHEMA', N'dbo', N'TABLE', N'dbdelve_test_comments', N'COLUMN', N'id'; \
                 EXEC sys.sp_addextendedproperty N'Owner', N'not a comment', \
                     N'SCHEMA', N'dbo', N'TABLE', N'dbdelve_test_comments', N'COLUMN', N'note';",
                Fetch::default(),
            )
            .expect("the fixture table should be created");
        let structure = connection.structure("dbo", "dbdelve_test_comments");
        connection
            .query("DROP TABLE dbo.dbdelve_test_comments", Fetch::default())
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
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_columns_a_star_leaves_out_are_named_as_hidden() {
        let connection = live();
        for (columns, hidden) in [
            (
                "since datetime2 GENERATED ALWAYS AS ROW START HIDDEN NOT NULL, \
                 until datetime2 GENERATED ALWAYS AS ROW END NOT NULL, \
                 PERIOD FOR SYSTEM_TIME (since, until)",
                vec!["since"],
            ),
            ("note int SPARSE", vec![]),
            (
                "note int SPARSE, notes xml COLUMN_SET FOR ALL_SPARSE_COLUMNS",
                vec!["note"],
            ),
        ] {
            connection
                .query(
                    &format!(
                        "DROP TABLE IF EXISTS dbo.dbdelve_test_hidden; \
                         CREATE TABLE dbo.dbdelve_test_hidden (id int, {columns})"
                    ),
                    Fetch::default(),
                )
                .expect("the fixture table should be created");
            let structure = connection.structure("dbo", "dbdelve_test_hidden");
            connection
                .query("DROP TABLE dbo.dbdelve_test_hidden", Fetch::default())
                .expect("the fixture table should be cleaned up");
            let structure = structure.expect("structure should load");
            assert_eq!(structure.hidden, hidden, "{columns}");
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_low_privilege_login_reads_structure_without_a_null_type_or_definition() {
        let connection = live();
        // `EXECUTE AS USER` impersonates a user with none of the permissions a
        // real low-privilege login would lack, on the one connection already in
        // hand -- no server-level login to create and drop.
        connection
            .query(
                "IF EXISTS (SELECT 1 FROM sys.database_principals WHERE name = 'fix_cat_lowpriv')
                     DROP USER fix_cat_lowpriv;
                 IF OBJECT_ID('dbo.fix_cat_people') IS NOT NULL DROP TABLE dbo.fix_cat_people;",
                Fetch::default(),
            )
            .expect("stale scratch objects should drop");
        connection
            .query(
                "IF TYPE_ID('dbo.fix_cat_email') IS NOT NULL DROP TYPE dbo.fix_cat_email",
                Fetch::default(),
            )
            .expect("a stale scratch type should drop");
        connection
            .query(
                "CREATE TYPE dbo.fix_cat_email FROM NVARCHAR(50) NOT NULL",
                Fetch::default(),
            )
            .expect("the scratch type should be created");
        connection
            .query(
                "CREATE TABLE dbo.fix_cat_people (
                     id INT IDENTITY(1,1) PRIMARY KEY,
                     email dbo.fix_cat_email,
                     tag AS ('t' + CAST(id AS VARCHAR(10))) PERSISTED
                 );
                 CREATE USER fix_cat_lowpriv WITHOUT LOGIN;
                 GRANT SELECT ON dbo.fix_cat_people TO fix_cat_lowpriv;",
                Fetch::default(),
            )
            .expect("the scratch table and user should be created");

        connection
            .query("EXECUTE AS USER = 'fix_cat_lowpriv'", Fetch::default())
            .expect("impersonation should start");
        let structure = connection.structure("dbo", "fix_cat_people");
        let ddl = connection.ddl("dbo", "fix_cat_people", RelationKind::Table);
        connection
            .query("REVERT", Fetch::default())
            .expect("impersonation should end");
        // Written to be run, the base type keeps its length: a bare `nvarchar`
        // would declare one character.
        let ddl = ddl.expect("the DDL should load despite the withheld permissions");
        assert!(ddl.contains("\"email\" nvarchar(50)"), "{ddl}");
        let structure = structure.expect("structure should load despite the withheld permissions");

        let email = structure
            .columns
            .iter()
            .find(|column| column.name == "email")
            .expect("the email column should be reported");
        assert_eq!(
            email.data_type, "nvarchar",
            "an alias type the login cannot see falls back to its base type"
        );
        let tag = structure
            .columns
            .iter()
            .find(|column| column.name == "tag")
            .expect("the tag column should be reported");
        assert_eq!(tag.default.as_deref(), Some("AS <hidden> PERSISTED"));

        connection
            .query(
                "DROP USER fix_cat_lowpriv;
                 DROP TABLE dbo.fix_cat_people;",
                Fetch::default(),
            )
            .expect("cleanup should succeed");
        connection
            .query("DROP TYPE dbo.fix_cat_email", Fetch::default())
            .expect("cleanup should succeed");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_indexes_show_included_columns_a_filter_and_columnstore_indexes() {
        let connection = live();
        connection
            .query(
                "IF OBJECT_ID('dbo.fix_cat_indexed') IS NOT NULL DROP TABLE dbo.fix_cat_indexed;
                 IF OBJECT_ID('dbo.fix_cat_columnstore') IS NOT NULL
                     DROP TABLE dbo.fix_cat_columnstore;",
                Fetch::default(),
            )
            .expect("stale scratch tables should drop");
        connection
            .query(
                "CREATE TABLE dbo.fix_cat_indexed (id INT PRIMARY KEY, a INT, b INT, c INT);
                 CREATE UNIQUE NONCLUSTERED INDEX fix_cat_ix_filtered
                     ON dbo.fix_cat_indexed (a, b DESC) INCLUDE (c) WHERE a IS NOT NULL;
                 CREATE NONCLUSTERED COLUMNSTORE INDEX fix_cat_ix_ncc
                     ON dbo.fix_cat_indexed (a, b, c);
                 CREATE TABLE dbo.fix_cat_columnstore (x INT NOT NULL, y INT NOT NULL);
                 CREATE CLUSTERED COLUMNSTORE INDEX fix_cat_ix_ccs ON dbo.fix_cat_columnstore;",
                Fetch::default(),
            )
            .expect("the scratch indexes should be created");

        let indexed = connection
            .structure("dbo", "fix_cat_indexed")
            .expect("structure should load");
        let named = |name: &str| {
            indexed
                .indexes
                .iter()
                .find(|index| index.name.starts_with(name))
                .unwrap_or_else(|| panic!("{name}: {:?}", indexed.indexes))
        };
        let primary = named("PK__fix_cat");
        assert_eq!(primary.kind, IndexKind::Primary);
        assert_eq!(primary.columns, ["id"]);
        let filtered = named("fix_cat_ix_filtered");
        assert_eq!(
            filtered.definition,
            "UNIQUE NONCLUSTERED INDEX (a, b DESC) INCLUDE (c) WHERE ([a] IS NOT NULL)"
        );
        assert_eq!(filtered.kind, IndexKind::Unique);
        assert_eq!(filtered.columns, ["a", "b DESC"]);
        assert_eq!(filtered.predicate.as_deref(), Some("([a] IS NOT NULL)"));
        let stored = named("fix_cat_ix_ncc");
        assert_eq!(
            stored.definition,
            "NONCLUSTERED COLUMNSTORE INDEX (a, b, c)"
        );
        assert_eq!(stored.kind, IndexKind::Plain);
        assert_eq!(stored.columns, ["a", "b", "c"]);

        let columnstore = connection
            .structure("dbo", "fix_cat_columnstore")
            .expect("structure should load");
        assert!(
            columnstore
                .indexes
                .iter()
                .any(|index| index.name == "fix_cat_ix_ccs"
                    && index.definition == "CLUSTERED COLUMNSTORE INDEX"
                    && index.columns.is_empty()),
            "{:?}",
            columnstore.indexes
        );

        connection
            .query(
                "DROP TABLE dbo.fix_cat_indexed;
                 DROP TABLE dbo.fix_cat_columnstore;",
                Fetch::default(),
            )
            .expect("cleanup should succeed");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_foreign_keys_show_actions_and_disabled_state() {
        let connection = live();
        connection
            .query(
                "IF OBJECT_ID('dbo.fix_cat_child') IS NOT NULL DROP TABLE dbo.fix_cat_child;
                 IF OBJECT_ID('dbo.fix_cat_parent') IS NOT NULL DROP TABLE dbo.fix_cat_parent;",
                Fetch::default(),
            )
            .expect("stale scratch tables should drop");
        connection
            .query(
                "CREATE TABLE dbo.fix_cat_parent (id INT PRIMARY KEY);
                 CREATE TABLE dbo.fix_cat_child (
                     id INT PRIMARY KEY,
                     parent_id INT,
                     CONSTRAINT fix_cat_fk_child_parent FOREIGN KEY (parent_id)
                         REFERENCES dbo.fix_cat_parent(id)
                         ON DELETE CASCADE ON UPDATE SET NULL
                 );
                 ALTER TABLE dbo.fix_cat_child NOCHECK CONSTRAINT fix_cat_fk_child_parent;",
                Fetch::default(),
            )
            .expect("the scratch foreign key should be created");

        let child = connection
            .structure("dbo", "fix_cat_child")
            .expect("structure should load");
        assert!(
            child
                .constraints
                .iter()
                .any(|constraint| constraint.name == "fix_cat_fk_child_parent"
                    && constraint.definition
                        == "FOREIGN KEY (parent_id) REFERENCES \"dbo\".\"fix_cat_parent\" (\"id\") \
                        ON DELETE CASCADE ON UPDATE SET NULL DISABLED NOT TRUSTED"),
            "{:?}",
            child.constraints
        );

        connection
            .query(
                "DROP TABLE dbo.fix_cat_child;
                 DROP TABLE dbo.fix_cat_parent;",
                Fetch::default(),
            )
            .expect("cleanup should succeed");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_computed_or_identity_column_is_not_editable_but_still_keys_the_row() {
        let connection = live();
        connection
            .query(
                "IF OBJECT_ID('dbo.fix_cat_widgets') IS NOT NULL DROP TABLE dbo.fix_cat_widgets",
                Fetch::default(),
            )
            .expect("a stale scratch table should drop");
        connection
            .query(
                "CREATE TABLE dbo.fix_cat_widgets (
                     id INT IDENTITY(1,1) PRIMARY KEY,
                     name NVARCHAR(50) NOT NULL,
                     double_id AS (id * 2) PERSISTED
                 );
                 INSERT INTO dbo.fix_cat_widgets (name) VALUES ('a');",
                Fetch::default(),
            )
            .expect("the scratch table should be created and seeded");

        let edit = connection
            .query(
                "SELECT id, name, double_id FROM dbo.fix_cat_widgets",
                Fetch::default(),
            )
            .expect("query should succeed")
            .edit
            .expect("fix_cat_widgets has a primary key");
        assert_eq!(edit.keys, vec![0], "the identity column is the key");
        assert_eq!(
            edit.columns,
            vec![Some("id".into()), Some("name".into()), None],
            "the identity column still keys the row, but neither it nor the \
             computed column is a SET target"
        );

        connection
            .query("DROP TABLE dbo.fix_cat_widgets", Fetch::default())
            .expect("cleanup should succeed");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_paged_sorted_filtered_preview_runs_as_generated() {
        let connection = live();
        let preview = |filter: &str, offset| {
            let sql = relation_sql(
                Engine::SqlServer,
                "dbo",
                "measurements",
                filter,
                &[SortKey::new("\"id\"", false)],
                Some(10),
                offset,
            );
            assert!(sql::is_generated_select(Engine::SqlServer, &sql), "{sql}");
            let paged = sql::paged(Engine::SqlServer, &sql, &[]).expect("a preview has a page");
            connection
                .generated(&paged, Fetch::default())
                .expect("the preview should run")
        };

        // Rows whose sensor is `sensor-03` are ids 3, 27, 51 … 4995; sorted
        // down, page three of ten starts twenty rows below the top.
        let equals = filter_predicate(
            Engine::SqlServer,
            "sensor",
            None,
            Operator::Equals,
            "sensor-03",
        )
        .unwrap();
        let page = preview(&equals, 20);
        assert_eq!(page.rows.len(), 10);
        assert_eq!(page.rows[0].get(0), Some("4515"));
        assert_eq!(page.rows[9].get(0), Some("4299"));
        // An object tab's rows are editable by their key, like any single
        // table's.
        assert_eq!(
            page.edit.as_ref().map(|edit| edit.keys.clone()),
            Some(vec![0])
        );

        // `_` matches itself, not any character: no sensor is `sensor_03`.
        let literal = filter_predicate(
            Engine::SqlServer,
            "sensor",
            None,
            Operator::Contains,
            "sensor_03",
        )
        .unwrap();
        assert!(preview(&literal, 0).rows.is_empty());
        // No limit is every matching row on one page, with no order to page by.
        let every = relation_sql(
            Engine::SqlServer,
            "dbo",
            "measurements",
            &equals,
            &[],
            None,
            0,
        );
        let every = sql::paged(Engine::SqlServer, &every, &[]).unwrap();
        assert_eq!(
            connection
                .generated(&every, Fetch::default())
                .unwrap()
                .rows
                .len(),
            209
        );
        let unsorted = relation_sql(Engine::SqlServer, "dbo", "orders", "", &[], Some(100), 0);
        let unsorted = sql::paged(Engine::SqlServer, &unsorted, &[]).unwrap();
        assert_eq!(
            connection
                .generated(&unsorted, Fetch::default())
                .unwrap()
                .rows
                .len(),
            3
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_single_table_select_is_editable_by_its_primary_key() {
        let connection = live();
        let edit = connection
            .query("SELECT name, id FROM accounts", Fetch::default())
            .expect("query should succeed")
            .edit
            .expect("accounts has a primary key");
        assert_eq!(edit.schema, "dbo");
        assert_eq!(edit.table, "accounts");
        assert_eq!(edit.columns, vec![Some("name".into()), Some("id".into())]);
        assert_eq!(edit.keys, vec![1]);

        let aliased = connection
            .query(
                "SELECT id AS ident, upper(name) AS shouted, name FROM accounts",
                Fetch::default(),
            )
            .expect("query should succeed")
            .edit
            .expect("accounts has a primary key");
        assert_eq!(
            aliased.columns,
            vec![Some("id".into()), None, Some("name".into())]
        );
        assert_eq!(aliased.keys, vec![0]);

        let composite = connection
            .query(
                "SELECT total, number, account_id FROM orders",
                Fetch::default(),
            )
            .expect("query should succeed")
            .edit
            .expect("both key columns are present");
        assert_eq!(composite.keys, vec![2, 1]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_join_an_aggregate_a_view_or_a_missing_key_is_not_editable() {
        let connection = live();
        for sql in [
            "SELECT accounts.id, locations.name
             FROM accounts JOIN locations ON locations.id = accounts.id",
            "SELECT [plan], count(*) FROM accounts GROUP BY [plan]",
            "SELECT 1 AS one",
            "SELECT name, email FROM accounts",
            "SELECT * FROM account_overview",
            // A join reaching into another database is still a join.
            "SELECT a.id, o.name FROM accounts AS a JOIN master.sys.objects AS o ON o.object_id = a.id",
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
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_describing_a_result_leaves_an_open_transaction_alone() {
        let connection = live();
        connection
            .query("BEGIN TRANSACTION", Fetch::default())
            .expect("BEGIN TRANSACTION should succeed");
        assert!(
            connection
                .query("SELECT id FROM accounts", Fetch::default())
                .expect("query should succeed")
                .edit
                .is_some()
        );
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);
        let error = connection
            .query("SELECT * FROM no_such_relation", Fetch::default())
            .unwrap_err();
        assert!(
            error.message.contains("no_such_relation"),
            "{}",
            error.message
        );
        // `XACT_ABORT` ends the transaction on that error, as it would a
        // batch's, and the error says so.
        assert!(
            error
                .message
                .contains("open before this statement was rolled back"),
            "{}",
            error.message
        );
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("0")]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_an_edit_round_trips_by_primary_key() {
        let connection = live();
        let run = |sql: &str| {
            assert!(sql::is_generated_write(sql), "the gate refused {sql}");
            connection.generated(sql, Fetch::default())
        };
        let name_of = |id: &str| {
            connection
                .query(
                    &format!("SELECT name FROM locations WHERE id = {id}"),
                    Fetch::default(),
                )
                .unwrap()
                .rows
                .first()
                .and_then(|row| row.get(0).map(str::to_string))
        };
        let row = |id: &str, name: &str| PendingRow {
            schema: "dbo".into(),
            table: "locations".into(),
            sets: vec![("name".into(), NewValue::Value(name.to_string().into()))],
            keys: vec![("id".into(), id.into())],
            types: Vec::new(),
            held: Vec::new(),
            ..Default::default()
        };
        for id in ["901", "902"] {
            let _ = connection.query(
                &format!("DELETE FROM locations WHERE id = {id}"),
                Fetch::default(),
            );
            run(&sql::insert_row(
                Engine::SqlServer,
                "dbo",
                "locations",
                &[("id", Some(id)), ("name", Some("placeholder"))],
                &[],
            )
            .unwrap())
            .expect("the insert should run");
        }

        run(&sql::update_row(
            Engine::SqlServer,
            "dbo",
            "locations",
            &[("name", NewValue::Value("Zoë 李 🐉 'quoted'".into()))],
            &[("id", "901")],
            &[],
        )
        .unwrap())
        .expect("the update should run");
        // Outside the code page and through the quote: the `N` prefix.
        assert_eq!(name_of("901").as_deref(), Some("Zoë 李 🐉 'quoted'"));

        let batch = sql::update_batch(
            Engine::SqlServer,
            &[row("901", "first"), row("902", "second")],
        )
        .unwrap();
        run(&batch).expect("the batch should run");
        assert_eq!(name_of("901").as_deref(), Some("first"));
        assert_eq!(name_of("902").as_deref(), Some("second"));

        // The second statement breaks `NOT NULL`. Without `XACT_ABORT` the
        // batch would carry on and commit the first.
        let failing = sql::update_batch(
            Engine::SqlServer,
            &[
                row("901", "changed"),
                PendingRow {
                    sets: vec![("name".into(), NewValue::Null)],
                    ..row("902", "")
                },
            ],
        )
        .unwrap();
        let error = run(&failing).expect_err("NULL into a NOT NULL column fails");
        assert!(
            error.message.contains("nothing the batch wrote remains"),
            "{}",
            error.message
        );
        assert_eq!(name_of("901").as_deref(), Some("first"));
        assert_eq!(
            first(
                &connection
                    .query("SELECT @@TRANCOUNT", Fetch::default())
                    .unwrap()
            ),
            vec![Some("0")]
        );

        for id in ["901", "902"] {
            let delete =
                sql::delete_row(Engine::SqlServer, "dbo", "locations", &[("id", id)], &[]).unwrap();
            assert!(sql::delete_matches_key(&delete, &["id"]));
            run(&delete).expect("the delete should run");
            assert_eq!(name_of(id), None);
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_binary_or_varchar_key_names_its_row() {
        // Through the grid, as an edit and a delete travel: the key is the
        // value the grid shows, its literal spelled by the column's type.
        let connection = live();
        let tables = [
            (
                "fix_vals_binary_key",
                "binary(16)",
                "0x000102030405060708090A0B0C0D0EFF",
            ),
            ("fix_vals_varchar_key", "varchar(20)", "'k-1'"),
        ];
        let drop = || {
            for (table, _, _) in tables {
                let _ = connection.query(
                    &format!("DROP TABLE IF EXISTS dbo.{table}"),
                    Fetch::default(),
                );
            }
        };
        drop();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for (table, key, id) in tables {
                connection
                    .query(
                        &format!(
                            "CREATE TABLE dbo.{table} \
                         (id {key} NOT NULL PRIMARY KEY, name nvarchar(20) NOT NULL); \
                         INSERT INTO dbo.{table} VALUES ({id}, N'before')"
                        ),
                        Fetch::default(),
                    )
                    .unwrap();
                let select = format!("SELECT id, name FROM dbo.{table}");
                let name = || {
                    let rows = connection.query(&select, Fetch::default()).unwrap().rows;
                    rows.first().and_then(|row| row.get(1).map(str::to_string))
                };
                let run = |sql: &str| {
                    assert!(sql::is_generated_write(sql), "the gate refused {sql}");
                    connection
                        .query(sql, Fetch::default())
                        .expect("the write should run");
                };

                let mut grid = crate::result_grid::ResultGrid::new(
                    connection.query(&select, Fetch::default()).unwrap(),
                    crate::sql::Mode::ReadWrite,
                )
                .with_engine(Engine::SqlServer);
                assert!(grid.set_pending(0, 1, NewValue::Value("after".into())));
                let batch = sql::update_batch(Engine::SqlServer, &grid.pending_updates()).unwrap();
                run(&batch);
                assert_eq!(name().as_deref(), Some("after"), "{batch}");

                let (schema, relation, keys, _) = grid.row_key(0).expect("a key names the row");
                let keys: Vec<(&str, &str)> = keys
                    .iter()
                    .map(|(column, value)| (column.as_str(), value.as_str()))
                    .collect();
                let delete = sql::delete_row(
                    Engine::SqlServer,
                    &schema,
                    &relation,
                    &keys,
                    &grid.row_types(0),
                )
                .unwrap();
                assert!(sql::delete_matches_key(&delete, &["id"]));
                run(&delete);
                assert!(
                    connection
                        .query(&select, Fetch::default())
                        .unwrap()
                        .rows
                        .is_empty(),
                    "{delete}"
                );
            }
        }));
        drop();
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_seeded_binary_or_datetime_key_edits_and_filters_only_its_own_row() {
        // Under `british` a `datetime` literal reads year-day-month, so the
        // first row's key, misread, names the second row.
        let connection = live();
        let reset = || {
            connection
                .query(
                    "UPDATE dbo.blobs_by_hash SET label = N'first' \
                     WHERE hash = 0x000102030405060708090A0B0C0D0EFF; \
                     UPDATE dbo.readings_by_time SET reading = 1.00 \
                     WHERE taken_at = '2024-01-02T03:04:05'",
                    Fetch::default(),
                )
                .expect("the seeded rows should reset");
        };
        reset();
        connection
            .query("SET LANGUAGE british", Fetch::default())
            .unwrap();
        for (table, key, after, untouched) in [
            ("blobs_by_hash", "hash", "edited", "second"),
            ("readings_by_time", "taken_at", "9.50", "2.00"),
        ] {
            let select = format!("SELECT * FROM dbo.{table} ORDER BY {key}");
            let mut grid = crate::result_grid::ResultGrid::new(
                connection.query(&select, Fetch::default()).unwrap(),
                crate::sql::Mode::ReadWrite,
            )
            .with_engine(Engine::SqlServer);
            assert!(grid.set_pending(0, 1, NewValue::Value(after.into())));
            let batch = sql::update_batch(Engine::SqlServer, &grid.pending_updates()).unwrap();
            assert!(sql::is_generated_write(&batch), "the gate refused {batch}");
            connection
                .generated(&batch, Fetch::default())
                .expect("the edit should run");
            let rows = connection.query(&select, Fetch::default()).unwrap().rows;
            assert_eq!(rows[0].get(1), Some(after), "{batch}");
            assert_eq!(rows[1].get(1), Some(untouched), "{batch}");

            // The filter bar names the same row by the same literal.
            let structure = connection.structure("dbo", table).unwrap();
            let bar = FilterBar {
                column: Some(key.into()),
                value: rows[0].get(0).unwrap().to_string(),
                ..FilterBar::default()
            };
            let filter = derived_filter(Engine::SqlServer, &[bar], &structure.columns);
            let preview = relation_sql(Engine::SqlServer, "dbo", table, &filter, &[], Some(10), 0);
            assert!(
                sql::is_generated_select(Engine::SqlServer, &preview),
                "{preview}"
            );
            let paged = sql::paged(Engine::SqlServer, &preview, &structure.row_key()).unwrap();
            let found = connection
                .generated(&paged, Fetch::default())
                .expect("the preview should run");
            assert_eq!(found.rows.len(), 1, "{paged}");
            assert_eq!(found.rows[0].get(1), Some(after), "{paged}");
        }
        reset();
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_seeded_spatial_preview_reads_as_text_inside_the_users_transaction() {
        let connection = live();
        let structure = connection.structure("dbo", "places").unwrap();
        let preview = relation_sql(Engine::SqlServer, "dbo", "places", "", &[], Some(10), 0);
        let paged = sql::paged(Engine::SqlServer, &preview, &structure.row_key()).unwrap();
        connection
            .query("BEGIN TRANSACTION", Fetch::default())
            .unwrap();
        let page = connection
            .generated(&paged, Fetch::default())
            .expect("the preview should run");
        let rows: Vec<Vec<Option<&str>>> =
            page.rows.iter().map(|row| row.iter().collect()).collect();
        assert_eq!(
            rows,
            vec![
                vec![
                    Some("1"),
                    Some("POINT (-0.125 51.5)"),
                    Some("/1/"),
                    Some("42")
                ],
                vec![Some("2"), Some("POINT (0 0)"), Some("/1/2/"), Some("text")],
                vec![Some("3"), Some("POINT (151.25 -33.5)"), None, None],
            ]
        );
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    // No timing check here as on the other engines: a slow plain read is CPU
    // on this server, which shares an emulated CPU with every other test, so
    // in turn and at once measured each other's load rather than the overlap.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_cancel_stops_every_read_run_at_once() {
        super::super::at_once::a_cancel_stops_them_all(
            &super::super::Connection::SqlServer(live()),
            Engine::SqlServer,
            // Work through, not waited out: `WAITFOR` is no plain read.
            "SELECT MAX(CHECKSUM(a.name, b.name, c.name)) FROM sys.all_objects a \
             CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c",
        );
    }

    /// A batch of plain reads is cut into its statements and each runs on a
    /// lane of its own, so each lands as a result of its own rather than as a
    /// second set behind the first.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_batch_of_plain_reads_runs_a_statement_per_lane() {
        let sql = "SELECT 1 AS a, 2 AS b; SELECT 4 AS d";
        let batches = crate::sql::queued_statements(Engine::SqlServer, sql, Some(0..sql.len()));
        assert_eq!(batches.len(), 1);
        let reads = crate::sql::split_reads(Engine::SqlServer, sql, &batches, 0..sql.len());
        let texts: Vec<&str> = reads.iter().map(|range| &sql[range.clone()]).collect();
        assert_eq!(texts, vec!["SELECT 1 AS a, 2 AS b", "SELECT 4 AS d"]);

        let (_, outcomes) = super::super::at_once::run(
            &super::super::Connection::SqlServer(live()),
            &texts,
            &super::super::CancelToken::alongside(),
        );
        let results: Vec<_> = outcomes
            .into_iter()
            .map(|outcome| outcome.expect("each read should run on its lane"))
            .collect();
        assert_eq!(names(&results[0]), vec!["a", "b"]);
        assert_eq!(
            results[0].rows,
            vec![vec![Some("1".into()), Some("2".into())]]
        );
        assert_eq!(names(&results[1]), vec!["d"]);
        assert_eq!(results[1].rows, vec![vec![Some("4".into())]]);
        assert!(results.iter().all(|result| result.rest.is_empty()));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_cancel_stops_the_statement_on_the_server_and_reconnects() {
        // The probe outlives the session it is checked from only as a global
        // temporary table, which lives as long as the session that made it.
        let observer = live();
        observer
            .query(
                "CREATE TABLE ##dbdelve_cancel_probe (id int)",
                Fetch::default(),
            )
            .expect("the probe should be created");

        let connection = live();
        let canceller = connection.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            canceller.cancel().expect("the cancel should send");
        });
        let started = Instant::now();
        let error = connection
            .query(
                "WAITFOR DELAY '00:00:03'; INSERT INTO ##dbdelve_cancel_probe VALUES (1)",
                Fetch::default(),
            )
            .expect_err("the statement should be cancelled");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(
            crate::db::is_cancel(crate::db::Target::built_in(Engine::SqlServer), &error),
            "{}",
            error.message
        );
        assert!(error.message.contains("reconnected"), "{}", error.message);

        // Honest only if the server stopped too: past the delay, the insert
        // behind it never ran.
        std::thread::sleep(Duration::from_secs(4));
        let count = observer
            .query(
                "SELECT count(*) FROM ##dbdelve_cancel_probe",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(first(&count), vec![Some("0")]);
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
        // A cancel with nothing running stops nothing.
        connection.cancel().unwrap();
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_statement_timeout_stops_a_statement_that_outlasts_it() {
        let connection = Connection::open(&ServerConfig {
            statement_timeout: 1,
            ..live_config()
        })
        .expect("connection should open");
        let error = connection
            .query("WAITFOR DELAY '00:00:30'", Fetch::default())
            .expect_err("the statement should time out");
        assert!(
            error.message.contains("1-second statement timeout"),
            "{}",
            error.message
        );
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    /// Rows of a probe table, numbered from one, in this session alone.
    fn probe_table(connection: &Connection, name: &str, rows: usize) {
        connection
            .query(
                &format!(
                    "CREATE TABLE {name} (id int, touched bit DEFAULT 0); \
                     INSERT INTO {name} (id) SELECT TOP {rows} \
                     ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) FROM sys.all_columns"
                ),
                Fetch::default(),
            )
            .unwrap();
    }

    /// Every row of the probe table, touched: what a session left capped by
    /// `SET ROWCOUNT` would stop short of.
    fn touches_every_row(connection: &Connection, name: &str, rows: usize) {
        let updated = connection
            .query(&format!("UPDATE {name} SET touched = 1"), Fetch::default())
            .unwrap();
        assert_eq!(updated.rows_affected, Some(rows as u64));
        let touched = connection
            .query(
                &format!("SELECT count(*) FROM {name} WHERE touched = 1"),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(first(&touched), vec![Some(rows.to_string().as_str())]);
    }

    fn stoppable(limit: usize) -> Fetch<'static> {
        Fetch {
            limit: Some(limit),
            reads_only: true,
            ..Fetch::default()
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_lone_read_is_stopped_at_the_limit_by_the_server_and_the_cap_taken_back() {
        let connection = live();
        probe_table(&connection, "#dbdelve_rowcount_probe", 50);
        let started = Instant::now();
        let result = connection
            .query(
                "SELECT a.name FROM sys.all_columns a CROSS JOIN sys.all_columns b",
                stoppable(10),
            )
            .expect("a stopped read is not an error");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(result.stopped, Some(Stopped::AtLimit));
        assert_eq!(result.capped_from, None);
        assert_eq!(result.rows.len(), 10);
        touches_every_row(&connection, "#dbdelve_rowcount_probe", 50);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_read_under_the_users_own_rowcount_is_drained_and_the_rowcount_kept() {
        let connection = live();
        connection
            .query("SET ROWCOUNT 20", Fetch::default())
            .unwrap();
        let read = "SELECT name FROM sys.all_columns";
        let drained = connection.query(read, stoppable(10)).unwrap();
        assert_eq!(drained.stopped, None);
        assert_eq!(drained.capped_from, Some(20));
        let kept = connection.query(read, Fetch::default()).unwrap();
        assert_eq!(kept.rows.len(), 20);
        connection
            .query("SET ROWCOUNT 0", Fetch::default())
            .unwrap();
        let stopped = connection.query(read, stoppable(10)).unwrap();
        assert_eq!(stopped.stopped, Some(Stopped::AtLimit));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_startup_rowcount_is_the_users_own_and_kept() {
        let connection = live()
            .with_startup(vec!["SET ROWCOUNT 20".into()])
            .expect("the script runs");
        let read = "SELECT name FROM sys.all_columns";
        let drained = connection.query(read, stoppable(10)).unwrap();
        assert_eq!(drained.stopped, None);
        assert_eq!(drained.capped_from, Some(20));
        let kept = connection.query(read, Fetch::default()).unwrap();
        assert_eq!(kept.rows.len(), 20, "no capped read reset it");
        let database = connection.current_database().to_string();
        let other = connection.on_database(&database).expect("a session opens");
        let kept = other.query(read, stoppable(10)).unwrap();
        assert_eq!(kept.capped_from, Some(20), "a replay keeps it too");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_startup_script_that_leaves_the_database_is_refused() {
        let connection = live();
        let database = connection.current_database().to_string();
        let error = live()
            .with_startup(vec!["USE master".into()])
            .err()
            .expect("the script is refused");
        assert!(
            error.message.contains("startup script"),
            "{}",
            error.message
        );
        // Told by id, not by a name in another case.
        let error = live()
            .with_startup(vec![format!(
                "USE [{}]",
                database.to_uppercase().replace(']', "]]")
            )])
            .err()
            .map(|error| error.message);
        let case_sensitive = live()
            .query(
                "SELECT CASE WHEN 'a' = 'A' THEN 0 ELSE 1 END",
                Fetch::default(),
            )
            .unwrap()
            .rows[0]
            .get(0)
            == Some("1");
        if !case_sensitive {
            assert_eq!(error, None, "the same database, spelled in another case");
        }
        // One that comes back where it started is its own business.
        let scripted = connection
            .with_startup(vec![
                "USE master".into(),
                format!("USE [{}]", database.replace(']', "]]")),
            ])
            .expect("the script runs");
        let here = scripted
            .query("SELECT DB_NAME()", Fetch::default())
            .unwrap();
        assert_eq!(here.rows[0].get(0), Some(database.as_str()));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_startup_statement_past_the_timeout_says_so() {
        // SQL Server can end WAITFOR early under load. Hold an exclusive
        // lock on another session, with a longer server-side bound in case
        // the client's timer stops working.
        let locker = live();
        let lock = format!(
            "DECLARE @rc int; \
             EXEC @rc = sys.sp_getapplock @Resource = N'dbdelve_startup_timeout_{}', \
                 @LockMode = 'Exclusive', @LockOwner = 'Session', @LockTimeout = 10000; \
             IF @rc < 0 THROW 50000, 'Could not acquire the startup test lock', 1;",
            std::process::id()
        );
        locker.query(&lock, Fetch::default()).unwrap();

        let connection = Connection::open(&ServerConfig {
            statement_timeout: 1,
            ..live_config()
        })
        .expect("connection should open");
        let error = connection
            .with_startup(vec![lock])
            .err()
            .expect("the timeout stops it");
        assert!(
            error
                .message
                .contains("A startup statement ran past the 1-second statement timeout"),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_read_that_fails_still_takes_its_cap_back() {
        let connection = live();
        probe_table(&connection, "#dbdelve_rowcount_probe", 50);
        let error = connection
            .query("SELECT 1 / 0 AS x FROM sys.all_columns", stoppable(10))
            .expect_err("the division fails");
        assert!(error.message.contains("zero"), "{}", error.message);
        touches_every_row(&connection, "#dbdelve_rowcount_probe", 50);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_read_stopped_at_the_limit_leaves_the_users_transaction_open() {
        let connection = live();
        probe_table(&connection, "#dbdelve_rowcount_probe", 50);
        connection
            .query(
                "BEGIN TRANSACTION; UPDATE #dbdelve_rowcount_probe SET touched = 1 WHERE id = 1",
                Fetch::default(),
            )
            .unwrap();
        let result = connection
            .query("SELECT id FROM #dbdelve_rowcount_probe", stoppable(10))
            .unwrap();
        assert_eq!(result.stopped, Some(Stopped::AtLimit));
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);
        let kept = connection
            .query(
                "SELECT count(*) FROM #dbdelve_rowcount_probe WHERE touched = 1",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(first(&kept), vec![Some("1")]);
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_timeout_leaves_a_capped_read_to_drain_inside_an_open_transaction() {
        let connection = Connection::open(&ServerConfig {
            statement_timeout: 1,
            ..live_config()
        })
        .expect("connection should open");
        connection
            .query("BEGIN TRANSACTION", Fetch::default())
            .unwrap();
        let started = Instant::now();
        let capped = connection
            .query(
                "SELECT TOP 3000000 a.name, b.name FROM sys.all_columns a \
                 CROSS JOIN sys.all_columns b",
                Fetch {
                    limit: Some(10),
                    ..Fetch::default()
                },
            )
            .expect("rows past the limit are drained, not timed out");
        assert!(
            started.elapsed() > Duration::from_secs(1),
            "the drain has to outlast the timeout to prove anything: {:?}",
            started.elapsed()
        );
        assert_eq!(capped.capped_from, Some(3_000_000));
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_the_timeout_applies_again_to_the_set_after_one_past_the_limit() {
        let connection = Connection::open(&ServerConfig {
            statement_timeout: 1,
            ..live_config()
        })
        .expect("connection should open");
        // Each set fills a packet, which is when the server sends it: the
        // first so it passes the limit, the second's wide row so its
        // description arrives before the slow rows behind it.
        let error = connection
            .query(
                "SELECT TOP 5000 a.name FROM sys.all_columns a CROSS JOIN sys.all_columns b; \
                 SELECT REPLICATE('x', 8000) AS w UNION ALL \
                 SELECT a.name FROM (SELECT TOP 500 name FROM sys.all_columns) a \
                 CROSS JOIN (SELECT TOP 500 name FROM sys.all_columns) b \
                 CROSS JOIN (SELECT TOP 500 name FROM sys.all_columns) c \
                 WHERE CHECKSUM(a.name, b.name, c.name) = 7",
                Fetch {
                    limit: Some(10),
                    ..Fetch::default()
                },
            )
            .expect_err("the second set outlasts the timeout");
        assert!(error.message.contains("1-second"), "{}", error.message);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_print_and_informational_messages_come_back_in_order_without_transaction_changes() {
        let result = live()
            .query(
                "CREATE TABLE #t163 (id int); PRINT 'made it'; BEGIN TRAN; \
                 INSERT #t163 VALUES (1); ROLLBACK; SELECT 1 AS a; PRINT 'after select'; \
                 RAISERROR('sev ten', 10, 1);",
                Fetch::default(),
            )
            .expect("the batch should succeed");

        assert_eq!(first(&result), vec![Some("1")]);
        assert_eq!(result.messages, vec!["made it", "after select", "sev ten"]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_use_that_returns_reports_each_change_of_database() {
        let database = live_config().database;
        let result = live()
            .query(
                &format!("USE master; SELECT DB_NAME() AS here; USE [{database}]"),
                Fetch::default(),
            )
            .expect("a batch that ends where it began is not moved back");

        assert_eq!(first(&result), vec![Some("master")]);
        assert_eq!(
            result.messages,
            vec![
                "Changed database context to 'master'.".to_string(),
                format!("Changed database context to '{database}'."),
            ]
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_only_the_submission_itself_carries_messages() {
        let connection = live();
        let plain = connection.query("SELECT 1 AS a", Fetch::default()).unwrap();
        assert!(plain.messages.is_empty(), "{:?}", plain.messages);

        let sets = connection
            .query(
                "PRINT 'one'; SELECT 1 AS a; PRINT 'two'; SELECT 2 AS b",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(sets.messages, vec!["one", "two"]);
        assert!(sets.rest.iter().all(|set| set.messages.is_empty()));

        // The `USE` that moves the session back is dbdelve's, and its change
        // of database is nobody's message.
        connection
            .query("USE master", Fetch::default())
            .expect_err("leaving the profile's database is reported");
        let after = connection.query("SELECT 1 AS a", Fetch::default()).unwrap();
        assert!(after.messages.is_empty(), "{:?}", after.messages);

        let internal = connection.internal_query("PRINT 'internal'").unwrap();
        assert!(internal.messages.is_empty(), "{:?}", internal.messages);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_use_is_moved_back_and_said() {
        let connection = live();
        let error = connection
            .query("USE master; SELECT 1", Fetch::default())
            .expect_err("leaving the profile's database is reported");
        assert!(error.message.contains("moved it back"), "{}", error.message);
        let here = connection
            .query("SELECT DB_NAME()", Fetch::default())
            .unwrap();
        assert_eq!(first(&here), vec![Some(live_config().database.as_str())]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_use_is_moved_back_when_the_batch_fails_too() {
        let connection = live();
        let error = connection
            .query(
                "USE master; SELECT * FROM no_such_relation",
                Fetch::default(),
            )
            .expect_err("the relation does not exist");
        assert!(
            error.message.contains("no_such_relation"),
            "{}",
            error.message
        );
        assert!(error.message.contains("moved it back"), "{}", error.message);
        let here = connection
            .query("SELECT DB_NAME()", Fetch::default())
            .unwrap();
        assert_eq!(first(&here), vec![Some(live_config().database.as_str())]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_type_the_driver_cannot_read_is_refused_without_losing_the_session() {
        let connection = live();
        connection
            .query("CREATE TABLE #shapes (id int PRIMARY KEY, place geography, node hierarchyid, anything sql_variant)", Fetch::default())
            .unwrap();
        connection
            .query(
                "INSERT INTO #shapes VALUES \
                 (1, geography::Point(1, 2, 4326), hierarchyid::Parse('/1/2/'), CAST(5 AS int))",
                Fetch::default(),
            )
            .unwrap();
        connection
            .query("BEGIN TRANSACTION", Fetch::default())
            .unwrap();
        for sql in [
            "SELECT SERVERPROPERTY('ProductVersion')",
            "SELECT * FROM #shapes",
        ] {
            let error = connection
                .query(sql, Fetch::default())
                .expect_err("the driver cannot decode it");
            assert!(error.message.contains("was not run"), "{}", error.message);
        }
        // The session, its transaction and its temporary table all survived.
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);
        connection.query("ROLLBACK", Fetch::default()).unwrap();

        // A relation tab reads the same columns as text.
        let preview = connection
            .generated(
                "SELECT * FROM \"#shapes\" ORDER BY (SELECT NULL) \
                 OFFSET 0 ROWS FETCH NEXT 10 ROWS ONLY",
                Fetch::default(),
            )
            .expect("the preview should run");
        assert_eq!(names(&preview), vec!["id", "place", "node", "anything"]);
        assert_eq!(
            first(&preview),
            vec![Some("1"), Some("POINT (2 1)"), Some("/1/2/"), Some("5")]
        );
    }

    /// An apply is refused before its `BEGIN TRANSACTION` while implicit
    /// transactions are on, which would nest it and leave its writes
    /// uncommitted, or while a transaction of the user's is open.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_an_apply_under_implicit_transactions_or_the_users_own_is_refused() {
        use crate::db::{ApplyOutcome, ApplyStage, StepKind};

        let connection = live();
        let steps = [VerifiedStep {
            sql: "INSERT INTO \"dbo\".\"measurements\" (\"id\") VALUES ('1')".into(),
            kind: StepKind::Insert,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        }];
        let trancount = || {
            let count = connection
                .query("SELECT @@TRANCOUNT AS depth", Fetch::default())
                .unwrap();
            first(&count)[0].map(str::to_string)
        };
        connection
            .query("SET IMPLICIT_TRANSACTIONS ON", Fetch::default())
            .unwrap();
        assert_eq!(
            connection.apply_verified(&steps, &|| true),
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: plain_error(IMPLICIT_TRANSACTIONS.into()),
            }
        );
        assert_eq!(trancount().as_deref(), Some("0"), "nothing was opened");
        connection
            .query("SET IMPLICIT_TRANSACTIONS OFF", Fetch::default())
            .unwrap();

        connection
            .query("BEGIN TRANSACTION", Fetch::default())
            .unwrap();
        assert_eq!(
            connection.apply_verified(&steps, &|| true),
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: crate::db::in_a_transaction(),
            }
        );
        assert_eq!(
            trancount().as_deref(),
            Some("1"),
            "the user's is still open"
        );
        connection.query("ROLLBACK", Fetch::default()).unwrap();
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_dbdelves_statements_run_under_their_own_options_and_leave_the_users_alone() {
        let connection = live();
        connection
            .query(
                "CREATE TABLE #edits (id int PRIMARY KEY, name nvarchar(20) NOT NULL)",
                Fetch::default(),
            )
            .unwrap();
        connection
            .query(
                "INSERT INTO #edits VALUES (1, N'first'), (2, N'second')",
                Fetch::default(),
            )
            .unwrap();
        connection
            .query(
                "SET XACT_ABORT OFF; SET QUOTED_IDENTIFIER OFF; SET ROWCOUNT 1; \
                 SET LANGUAGE british; SET IMPLICIT_TRANSACTIONS ON",
                Fetch::default(),
            )
            .unwrap();

        // `ROWCOUNT` would cut the page to a row, and `QUOTED_IDENTIFIER OFF`
        // would read the quoted names as strings.
        let page = connection
            .generated(
                "SELECT \"id\" FROM \"dbo\".\"measurements\" ORDER BY \"id\" \
                 OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(page.rows.len(), 5);
        // British reads a `datetime` literal as year-day-month.
        let month = connection
            .generated(
                "SELECT MONTH(CAST(N'2024-01-02 03:04:05.000' AS datetime)) AS month",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(first(&month), vec![Some("1")]);

        // All-or-nothing, though the user turned `XACT_ABORT` off.
        let error = connection
            .generated(
                "BEGIN TRANSACTION; \
                 UPDATE \"#edits\" SET \"name\" = N'changed' WHERE \"id\" = N'1'; \
                 UPDATE \"#edits\" SET \"name\" = NULL WHERE \"id\" = N'2'; COMMIT;",
                Fetch::default(),
            )
            .expect_err("NULL into a NOT NULL column fails");
        assert!(
            error.message.contains("nothing the batch wrote remains"),
            "{}",
            error.message
        );
        // Still counted in the statement's own lines inside `sp_executesql`.
        assert_eq!(error.position, Some(0));
        let names = connection
            .generated(
                "SELECT \"name\" FROM \"#edits\" ORDER BY \"id\"",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(names.rows[0].get(0), Some("first"));
        // Committed, not left in a transaction `IMPLICIT_TRANSACTIONS` opened.
        let update = connection
            .generated(
                "UPDATE \"#edits\" SET \"name\" = N'third' WHERE \"id\" = N'1'",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(update.rows_affected, Some(1));
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("0")]);

        // And the user's own settings are still theirs.
        let options = connection
            .query("SELECT @@OPTIONS & 16384 AS xact_abort, @@OPTIONS & 256 AS quoted, @@OPTIONS & 2 AS implicit", Fetch::default())
            .unwrap();
        assert_eq!(first(&options), vec![Some("0"), Some("0"), Some("2")]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_failure_says_what_it_did_to_a_transaction_begun_before_it() {
        let connection = live();
        connection
            .query("CREATE TABLE #work (id int)", Fetch::default())
            .unwrap();
        connection
            .query(
                "BEGIN TRANSACTION; INSERT INTO #work VALUES (1)",
                Fetch::default(),
            )
            .unwrap();
        // A syntax error: the batch never starts, and the transaction the user
        // began is theirs to finish.
        let error = connection
            .query("BEGIN TRANSACTION;\nSELECT FROM WHERE", Fetch::default())
            .expect_err("the batch does not parse");
        assert!(!error.message.contains("rolled back"), "{}", error.message);
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);
        let kept = connection
            .query("SELECT count(*) FROM #work", Fetch::default())
            .unwrap();
        assert_eq!(first(&kept), vec![Some("1")]);

        let error = connection
            .query("SELECT 1/0", Fetch::default())
            .expect_err("division by zero");
        assert!(
            error
                .message
                .contains("open before this statement was rolled back"),
            "{}",
            error.message
        );
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("0")]);
    }

    /// What the app reads off an error to keep its transaction state true
    /// to the session's: a runtime error under `XACT_ABORT` ended the
    /// transaction, and a compile error stopped the batch before the
    /// `COMMIT` that would have.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_failure_tells_the_app_whether_the_transaction_outlived_it() {
        let connection = live();
        connection
            .query("CREATE TABLE #work (id int)", Fetch::default())
            .unwrap();
        connection
            .query(
                "BEGIN TRANSACTION; INSERT INTO #work VALUES (1)",
                Fetch::default(),
            )
            .unwrap();
        // A parse error, not a name one: an unknown column is caught only
        // when the statement compiles as it runs, which `XACT_ABORT` reads as
        // a runtime error and rolls back. `LIMIT` parses for sqlparser, which
        // must see the `COMMIT`, and stops the whole batch on the server.
        let error = connection
            .query(
                "INSERT INTO #work VALUES (2); SELECT 1 LIMIT 1; COMMIT",
                Fetch::default(),
            )
            .expect_err("SQL Server has no LIMIT");
        assert!(
            crate::db::transaction_kept_open(&error),
            "{}",
            error.message
        );
        assert!(
            !crate::db::transaction_rolled_back(&error),
            "{}",
            error.message
        );
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("1")]);

        let error = connection
            .query("SELECT 1/0", Fetch::default())
            .expect_err("division by zero");
        assert!(
            crate::db::transaction_rolled_back(&error),
            "{}",
            error.message
        );
        let open = connection
            .query("SELECT @@TRANCOUNT", Fetch::default())
            .unwrap();
        assert_eq!(first(&open), vec![Some("0")]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_write_reports_the_rows_it_affected() {
        let connection = live();
        let count = |sql: &str| {
            connection
                .query(sql, Fetch::default())
                .unwrap()
                .rows_affected
        };
        assert_eq!(count("CREATE TABLE #counted (id int)"), Some(0));
        assert_eq!(count("INSERT INTO #counted VALUES (1), (2), (3)"), Some(3));
        assert_eq!(count("UPDATE #counted SET id = id WHERE id > 5"), Some(0));
        assert_eq!(count("DELETE FROM #counted WHERE id < 3"), Some(2));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_users_statement_is_checked_under_the_users_own_quoting() {
        let connection = live();
        connection
            .query("SET QUOTED_IDENTIFIER OFF", Fetch::default())
            .unwrap();
        // A string, not the geography column: nothing the driver cannot read.
        let quoted = connection
            .query("SELECT \"position\" AS p FROM places", Fetch::default())
            .unwrap();
        assert_eq!(quoted.rows[0].get(0), Some("position"));
        // And the user's `ROWCOUNT` does not hide a column from the check.
        connection
            .query("SET QUOTED_IDENTIFIER ON; SET ROWCOUNT 1", Fetch::default())
            .unwrap();
        let error = connection
            .query(
                "SELECT id, id AS copy, position FROM places",
                Fetch::default(),
            )
            .expect_err("the third column is a geography");
        assert!(
            error.message.contains("position (geography)"),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_datetime_literal_reads_the_same_under_any_language() {
        let connection = live();
        connection
            .query(
                "CREATE TABLE #stamps (at datetime PRIMARY KEY, small smalldatetime); \
                 INSERT INTO #stamps VALUES ('20240102 03:04:05', '20240102 03:04'), \
                 ('20240201 03:04:05', '20240201 03:04')",
                Fetch::default(),
            )
            .unwrap();
        // The user's own session, not dbdelve's options: a statement appended
        // to a query tab's buffer runs as the user's.
        connection
            .query("SET LANGUAGE british", Fetch::default())
            .unwrap();
        let at = Engine::SqlServer.quote_value("2024-01-02 03:04:05.000", Some("datetime"));
        let small = Engine::SqlServer.quote_value("2024-01-02 03:04:00", Some("smalldatetime"));
        let deleted = connection
            .query(
                &format!("DELETE FROM #stamps WHERE at = {at} AND small = {small}"),
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(deleted.rows_affected, Some(1));
        let left = connection
            .query(
                "SELECT CONVERT(char(8), at, 112) FROM #stamps",
                Fetch::default(),
            )
            .unwrap();
        assert_eq!(first(&left), vec![Some("20240201")]);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_rowversion_filters_by_its_bare_hex() {
        let connection = live();
        connection
            .query(
                "CREATE TABLE #versions (id int PRIMARY KEY, version rowversion); \
                    INSERT INTO #versions (id) VALUES (1), (2)",
                Fetch::default(),
            )
            .unwrap();
        let versions = connection
            .query(
                "SELECT version FROM #versions WHERE id = 2",
                Fetch::default(),
            )
            .unwrap();
        let version = versions.rows[0].get(0).unwrap().to_string();
        // `timestamp` is the name the catalog gives it, and a pasted value may
        // wear an uppercase prefix.
        for value in [version.clone(), version.replacen("0x", "0X", 1)] {
            let predicate = filter_predicate(
                Engine::SqlServer,
                "version",
                Some("timestamp"),
                Operator::Equals,
                &value,
            )
            .unwrap();
            let found = connection
                .generated(
                    &format!("SELECT \"id\" FROM \"#versions\" WHERE {predicate}"),
                    Fetch::default(),
                )
                .unwrap();
            assert_eq!(first(&found), vec![Some("2")], "{predicate}");
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_an_error_inside_a_procedure_points_at_nothing_in_the_batch() {
        let connection = live();
        connection
            .query("CREATE PROCEDURE #fails AS\nSELECT 1/0", Fetch::default())
            .unwrap();
        let error = connection
            .query("SELECT 1;\nEXEC #fails", Fetch::default())
            .expect_err("division by zero");
        assert_eq!(error.position, None, "{}", error.message);
        let error = connection
            .query("SELECT 1;\nSELECT 1/0", Fetch::default())
            .expect_err("division by zero");
        assert_eq!(error.position, Some(10));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_round_trip_beside_the_statement_is_bounded_by_the_timeout() {
        let observer = live();
        observer
            .query(
                "CREATE TABLE ##dbdelve_lock_probe (id int)",
                Fetch::default(),
            )
            .unwrap();
        // A schema lock, held until the rollback, blocks even describing it.
        observer
            .query(
                "BEGIN TRANSACTION; ALTER TABLE ##dbdelve_lock_probe ADD extra int",
                Fetch::default(),
            )
            .unwrap();
        let connection = Connection::open(&ServerConfig {
            statement_timeout: 1,
            ..live_config()
        })
        .expect("connection should open");
        let started = Instant::now();
        let error = connection
            .query("SELECT * FROM ##dbdelve_lock_probe", Fetch::default())
            .expect_err("the lock outlasts the timeout");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(error.message.contains("1-second"), "{}", error.message);
        observer.query("ROLLBACK", Fetch::default()).unwrap();
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_cancel_while_queued_behind_a_catalog_load_stops_the_statement_not_the_load() {
        let connection = live();
        let loader = connection.clone();
        let load = std::thread::spawn(move || {
            loader.internal_query("WAITFOR DELAY '00:00:02'; SELECT 1 AS one")
        });
        // Waits on the state itself, not a sleep: on a busy runner a spawned
        // thread can take longer than any fixed delay to get going.
        while connection.session.try_lock().is_ok() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let user = connection.clone();
        let queued = std::thread::spawn(move || user.query("SELECT 2 AS two", Fetch::default()));
        while connection.in_flight().queued == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        connection.cancel().unwrap();

        assert!(load.join().unwrap().is_ok());
        let error = queued
            .join()
            .unwrap()
            .expect_err("the statement was cancelled");
        assert!(
            error.message.starts_with("Cancelled before it started"),
            "{}",
            error.message
        );
        // So a COMMIT dropped this way leaves the transaction recorded open.
        assert!(crate::db::sent_nothing(&error));
        assert!(connection.query("SELECT 1", Fetch::default()).is_ok());
    }

    #[test]
    #[ignore = "requires a local SQL Server configured through dbdelve_MSSQL_URL"]
    fn live_a_cancel_on_its_own_connection_stops_a_schema_graph_read() {
        // A table created in a transaction left open holds its catalog rows,
        // which the read's scan of `sys.tables` waits on. The timeout is the
        // floor under a Cancel that fails to land, so the test fails rather
        // than hanging.
        let locker = live();
        let side = Connection::open(&ServerConfig {
            statement_timeout: 30,
            ..live_config()
        })
        .expect("connection should open")
        .alongside();
        // Signed in first, so the Cancel cannot land on the login.
        side.query("SELECT 1", Fetch::default()).unwrap();
        locker.query("BEGIN TRANSACTION", Fetch::default()).unwrap();
        locker
            .query(
                "CREATE TABLE dbo.graph_cancel_hold (id int)",
                Fetch::default(),
            )
            .unwrap();
        let reader = side.clone();
        let read = std::thread::spawn(move || reader.schema_graph(&["dbo".into()]));
        while side.session.try_lock().is_ok() && !read.is_finished() {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(500));
        side.cancel().unwrap();

        let error = read
            .join()
            .unwrap()
            .expect_err("the read should be cancelled");
        locker.query("ROLLBACK", Fetch::default()).unwrap();
        assert!(error.message.starts_with(CANCELLED), "{}", error.message);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_cancel_before_a_schema_graph_read_drops_it_unsent() {
        // Between its statements nothing is running for Cancel to close, so a
        // Cancel then, or before the first, is kept for the next.
        let side = live().alongside();
        side.query("SELECT 1", Fetch::default()).unwrap();
        side.cancel().unwrap();
        let error = side
            .schema_graph(&["dbo".into()])
            .expect_err("the read should be dropped");
        assert_eq!(error.message, "Cancelled before it was sent.");
        assert!(
            side.schema_graph(&["dbo".into()]).is_ok(),
            "kept for one read"
        );

        let profile = live();
        profile.cancel().unwrap();
        assert!(
            profile.schema_graph(&["dbo".into()]).is_ok(),
            "on the profile's connection it is a catalog load Cancel leaves alone"
        );
    }

    #[test]
    fn a_cancel_while_a_side_connection_signs_in_stops_its_schema_graph_read() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let side = Connection {
            session: Arc::new(Mutex::new(None)),
            in_flight: Arc::default(),
            server: config_from_url(&format!(
                "mssql://someone@127.0.0.1:{port}/db?sslmode=require"
            ))
            .unwrap(),
            tunnel: None,
            alongside: true,
            graph: GraphCancel::default(),
            default_schema: None,
            startup: Arc::default(),
        };
        let reader = side.clone();
        let read = std::thread::spawn(move || reader.schema_graph(&["dbo".into()]));
        let (socket, _) = listener.accept().unwrap();
        side.cancel().unwrap();
        drop((socket, listener));

        let error = read.join().unwrap().expect_err("the read was cancelled");
        assert!(
            error.message.starts_with("Cancelled before it started"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_cancel_while_reconnecting_stops_the_statement_before_it_is_sent() {
        // A server that accepts the connection and never answers the login.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connection = Connection {
            session: Arc::new(Mutex::new(None)),
            in_flight: Arc::default(),
            server: config_from_url(&format!(
                "mssql://someone@127.0.0.1:{port}/db?sslmode=require"
            ))
            .unwrap(),
            tunnel: None,
            alongside: false,
            graph: GraphCancel::default(),
            default_schema: None,
            startup: Arc::default(),
        };
        let user = connection.clone();
        let run = std::thread::spawn(move || user.query("SELECT 1", Fetch::default()));
        // Accepted, so the statement is waiting on its reconnect.
        let (socket, _) = listener.accept().unwrap();
        connection.cancel().unwrap();
        drop((socket, listener));

        let error = run
            .join()
            .unwrap()
            .expect_err("the statement was cancelled");
        assert!(
            error.message.starts_with("Cancelled before it started"),
            "{}",
            error.message
        );
    }

    /// What each mode does against the compose server, whose certificate is
    /// signed by nobody. Hard rule 6: the rungs that promise only encryption
    /// connect, and the two verifying rungs refuse and say why.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_only_the_modes_that_tolerate_an_unchecked_certificate_connect() {
        let connect = |sslmode| {
            Connection::open(&ServerConfig {
                sslmode,
                ..live_config()
            })
        };
        for mode in [SslMode::Disable, SslMode::Prefer, SslMode::Require] {
            assert!(connect(mode).is_ok(), "{mode:?} should connect");
        }
        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let Err(error) = connect(mode) else {
                panic!("{mode:?} must not accept a certificate it cannot verify");
            };
            let message = error.message.to_lowercase();
            assert!(
                message.contains("tls") || message.contains("certificate"),
                "{mode:?} failed without saying why: {}",
                error.message
            );
        }
    }

    fn conformance_subject() -> crate::db::conformance::Subject {
        use crate::db::conformance::{COLUMNS, Fixture, Subject, sql_find, sql_read};
        Subject {
            connection: crate::db::Connection::open(crate::db::ConnectionConfig::SqlServer(
                live_config(),
            ))
            .expect("connection should open"),
            target: crate::db::Target::built_in(Engine::SqlServer),
            schema: "dbo",
            relation: "conformance",
            key: "id",
            columns: &COLUMNS,
            read: sql_read(Engine::SqlServer, "dbo"),
            endless_rows: None,
            endless: "SELECT TOP 3000000 a.name, b.name FROM sys.all_columns a \
                      CROSS JOIN sys.all_columns b",
            runaway: "SELECT MAX(CHECKSUM(a.name, b.name, c.name)) FROM sys.all_objects a \
                      CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c",
            read_only_refusal: "",
            fixture: Some(Fixture {
                types: &[
                    "int",
                    "nvarchar",
                    "bigint",
                    "decimal",
                    "float",
                    "bit",
                    "date",
                    "datetime2",
                    "varbinary",
                ],
                renders: &[],
                find: Box::new(|key| sql_find(Engine::SqlServer, "dbo", key)),
            }),
            _guard: None,
        }
    }

    crate::db::conformance::suite!(
        live_conformance,
        "requires the repository development database configured through dbdelve_MSSQL_URL",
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
        comment_forms_agree_with_the_server,
        generated_writes_round_trip,
        generated_draft_round_trip,
        verified_draft_round_trip,
        verified_keyless_round_trip,
    );

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_binary_edits_round_trip() {
        crate::db::conformance::binary_edits_round_trip(
            &crate::db::Connection::open(crate::db::ConnectionConfig::SqlServer(live_config()))
                .expect("connection should open"),
            crate::db::Target::built_in(Engine::SqlServer),
            "dbo",
            "varbinary(16)",
        );
    }

    /// Drops scratch tables and views when a test ends, panicking or not.
    struct Scratch<'a>(&'a Connection, &'a [&'a str]);

    impl Scratch<'_> {
        fn drop_all(&self) {
            for name in self.1 {
                for kind in ["VIEW", "TABLE"] {
                    let _ = self.0.query(
                        &format!("DROP {kind} IF EXISTS dbo.{name}"),
                        Fetch::default(),
                    );
                }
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
        ("tinyint", "200"),
        ("smallint", "-300"),
        ("int", "42"),
        ("bigint", "9007199254740993"),
        ("decimal(10,2)", "-12.50"),
        ("numeric(5,1)", "3.5"),
        ("real", "0.1"),
        ("float", "0.30000000000000004"),
        ("bit", "1"),
        ("char(3)", "'ab'"),
        ("varchar(32)", "'h''e llo, \\ {a: 1}'"),
        ("nchar(3)", "N'ab'"),
        ("nvarchar(64)", "N'h''e llo, \u{fc}n\u{ef} \u{2603} {a: 1}'"),
        ("nvarchar(max)", "N'long'"),
        ("varchar(max)", "'long'"),
        ("date", "'2024-02-29'"),
        ("time(6)", "'12:34:56.123456'"),
        ("datetime", "'2024-02-29 12:34:56.123'"),
        ("datetime2(6)", "'2024-02-29 12:34:56.123456'"),
        ("smalldatetime", "'2024-02-29 12:34:00'"),
        ("datetimeoffset(3)", "'2024-06-01 00:00:00.500 -07:00'"),
        ("uniqueidentifier", "'8F1F4D3A-1B2C-4D5E-8F90-123456789ABC'"),
        ("binary(4)", "0x61626364"),
        ("varbinary(8)", "0xdeadbeef"),
        ("varbinary(max)", "0x00ff"),
    ];

    /// Types left off the list because they have no `=` of their own, which the
    /// server answers with an error rather than a count. The CLR types and
    /// `sql_variant` are left off with them, and cannot be read by this driver
    /// to be exercised.
    const UNMATCHED_SAMPLES: &[(&str, &str)] = &[
        ("xml", "'<a/>'"),
        ("text", "'abc'"),
        ("ntext", "N'abc'"),
        ("image", "0x00ff"),
    ];

    /// Types left off the list that nothing was matched with: the grid is
    /// read-only and says which column is why.
    const UNLISTED_SAMPLES: &[(&str, &str)] = &[("sysname", "N'x'")];

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_every_listed_type_matches_its_row_by_its_rendered_text() {
        let connection = live();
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
        let columns: Vec<String> = TYPE_SAMPLES
            .iter()
            .enumerate()
            .map(|(index, (declared, _))| format!("c{index} {declared}"))
            .collect();
        let values: Vec<&str> = TYPE_SAMPLES.iter().map(|(_, value)| *value).collect();
        run(&format!(
            "CREATE TABLE dbo.dbdelve_keyless_types ({})",
            columns.join(", ")
        ))
        .expect("the scratch table is built");
        run(&format!(
            "INSERT INTO dbo.dbdelve_keyless_types VALUES ({})",
            values.join(", ")
        ))
        .expect("the scratch row is inserted");

        let read = run("SELECT * FROM dbo.dbdelve_keyless_types").expect("the row reads");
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
            // The literal the keyless WHERE writes for it.
            let literal = Engine::SqlServer.quote_value(rendered, column.data_type.as_deref());
            let counted = run(&format!(
                "SELECT COUNT(*) FROM dbo.dbdelve_keyless_types WHERE {} = {literal}",
                Engine::SqlServer.quote_identifier(&column.name)
            ))
            .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string())
            .map_err(|error| error.message);
            assert_eq!(
                counted.as_deref(),
                Ok("1"),
                "{declared}: {value} -> {rendered}"
            );
        }

        for (declared, value) in UNMATCHED_SAMPLES.iter().chain(UNLISTED_SAMPLES) {
            scratch.drop_all();
            run(&format!(
                "CREATE TABLE dbo.dbdelve_keyless_probe (c {declared})"
            ))
            .expect("the scratch table is built");
            run(&format!(
                "INSERT INTO dbo.dbdelve_keyless_probe VALUES ({value})"
            ))
            .expect("the scratch row is inserted");
            let read = run("SELECT * FROM dbo.dbdelve_keyless_probe").expect("the row reads");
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
        for (declared, _) in UNMATCHED_SAMPLES {
            scratch.drop_all();
            run(&format!(
                "CREATE TABLE dbo.dbdelve_keyless_probe (c {declared})"
            ))
            .expect("the scratch table is built");
            run("INSERT INTO dbo.dbdelve_keyless_probe VALUES (NULL)").expect("a row");
            let counted = run(&format!(
                "SELECT COUNT(*) FROM dbo.dbdelve_keyless_probe WHERE c = {}",
                Engine::SqlServer.quote_literal("abc")
            ))
            .map(|result| result.rows[0].get(0).unwrap_or("NULL").to_string());
            assert!(counted.is_err(), "{declared} has an `=`: {counted:?}");
        }

        // A column the server computes is matched and never set; a unique
        // index is no primary key.
        scratch.drop_all();
        run("CREATE TABLE dbo.dbdelve_keyless_probe (
                a int NOT NULL UNIQUE,
                i int IDENTITY(1,1),
                k AS (a + 1),
                p AS (a + 2) PERSISTED,
                n int
            )")
        .expect("the table is built");
        run("INSERT INTO dbo.dbdelve_keyless_probe (a, n) VALUES (1, 4)").expect("a row");
        let computed = run("SELECT * FROM dbo.dbdelve_keyless_probe").expect("the row reads");
        assert_eq!(
            computed
                .edit
                .expect("a unique index alone is no key")
                .row_match,
            crate::db::RowMatch::EveryColumn {
                fixed: vec![1, 2, 3]
            },
            "{:?}",
            computed.read_only_reason
        );
        scratch.drop_all();

        // A view over a table with no primary key names no row of its own.
        run("CREATE TABLE dbo.dbdelve_keyless_probe (c int)").expect("the table is built");
        run("CREATE VIEW dbo.dbdelve_keyless_view AS SELECT c FROM dbo.dbdelve_keyless_probe")
            .expect("the view is built");
        let viewed = run("SELECT * FROM dbo.dbdelve_keyless_view").expect("the view reads");
        assert!(viewed.edit.is_none());
        assert_eq!(viewed.read_only_reason, None);
    }

    /// Drops a scratch table when a test ends, panicking or not.
    struct ScratchTable<'a>(&'a crate::db::Connection, &'static str);

    impl ScratchTable<'_> {
        fn drop_all(&self) {
            let _ = self.0.query(
                &format!("DROP TABLE IF EXISTS dbo.{}", self.1),
                &crate::db::CancelToken::default(),
                Fetch::default(),
            );
        }
    }

    impl Drop for ScratchTable<'_> {
        fn drop(&mut self) {
            self.drop_all();
        }
    }

    #[test]
    fn a_reset_at_commit_is_an_unknown_outcome_and_before_it_is_not_applied() {
        use crate::db::{StepKind, run_verified};

        let reset = |what: &str| plain_error(format!("{what} {RESET} dbdelve reconnected."));
        let steps = [VerifiedStep {
            sql: "UPDATE \"dbo\".\"t\" SET \"a\" = N'x' WHERE \"id\" = '1'".into(),
            kind: StepKind::Update,
            reread: Some("SELECT * FROM \"dbo\".\"t\" WHERE \"id\" = '1' LIMIT 2".into()),
            before: Vec::new(),
            read_back: None,
            by_key: true,
        }];
        // Fails the one statement `at`, the way the arm's send closure would
        // answer it, and counts every other as the one row it wrote.
        let fails = |at: &str, error: DbError| {
            let mut sent = Vec::new();
            let outcome = run_verified(
                Engine::SqlServer,
                &steps,
                &mut |sql, _| {
                    sent.push(sql.to_string());
                    match (sql == at, sql.starts_with("SELECT")) {
                        (true, _) => Err(error.clone()),
                        (false, true) => Ok(QueryResult {
                            rows: vec![Row::new([Some("1")]).unwrap()],
                            ..QueryResult::default()
                        }),
                        (false, false) => Ok(QueryResult {
                            rows_affected: Some(1),
                            ..QueryResult::default()
                        }),
                    }
                },
                &|| true,
                &|_| false,
                &lost_session,
            );
            (outcome, sent)
        };

        let error = reset("Cancel arrived.");
        assert_eq!(
            fails("COMMIT", error.clone()).0,
            ApplyOutcome::Unknown(error.clone()),
            "the answer to a COMMIT sent on a session that was reset is lost"
        );
        let (outcome, sent) = fails(&steps[0].sql, error.clone());
        assert_eq!(
            outcome,
            ApplyOutcome::Failed {
                stage: ApplyStage::Write(0),
                error
            },
            "a reset before COMMIT rolled the transaction back"
        );
        assert!(!sent.iter().any(|sql| sql == "COMMIT"), "{sent:?}");
        let server = plain_error("Violation of PRIMARY KEY constraint.".into());
        assert_eq!(
            fails("COMMIT", server.clone()).0,
            ApplyOutcome::Failed {
                stage: ApplyStage::Commit,
                error: server
            },
            "a COMMIT the server refused on a live session was not applied"
        );

        // A write that finished but whose count round trip reset the session
        // lost the transaction with it, so it is no write of this sequence.
        let after_reset = |sql: &str, notice: &str| {
            kept_transaction(
                sql,
                QueryResult {
                    notice: Some(notice.into()),
                    ..QueryResult::default()
                },
            )
        };
        let notice = format!("The statement finished, but Cancel arrived after that. {RESET}");
        assert!(after_reset(&steps[0].sql, &notice).is_err());
        assert!(after_reset("BEGIN TRANSACTION", &notice).is_err());
        assert!(
            after_reset("COMMIT", &notice).is_ok(),
            "a COMMIT that finished stands, whatever came after it"
        );
        assert!(
            after_reset(&steps[0].sql, "(1 row affected)").is_ok(),
            "a message the server sent is not a reset"
        );
    }

    #[test]
    fn a_write_that_returns_rows_is_refused_rather_than_counted_by_them() {
        use crate::db::StepKind;
        let trigger_rows = QueryResult {
            columns: vec![Column {
                name: "audited".into(),
                data_type: None,
            }],
            rows: vec![Row::new([Some("1")]).unwrap()],
            rows_affected: Some(1),
            ..QueryResult::default()
        };
        assert!(counted_alone(Sending::Write(StepKind::Update), trigger_rows.clone()).is_err());
        assert!(counted_alone(Sending::Read, trigger_rows).is_ok());
        let counted = QueryResult {
            rows_affected: Some(1),
            ..QueryResult::default()
        };
        assert_eq!(
            counted_alone(Sending::Write(StepKind::Update), counted.clone()),
            Ok(counted)
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_keyless_edit_after_a_compacting_delete_is_refused() {
        let connection =
            crate::db::Connection::open(crate::db::ConnectionConfig::SqlServer(live_config()))
                .expect("connection should open");
        crate::db::conformance::keyless_edit_after_a_compacting_delete(
            &connection,
            Engine::SqlServer,
            "dbo",
            &[
                "CREATE TABLE dbo.queue (pos int, name nvarchar(10))",
                "CREATE TRIGGER dbo.queue_compact ON dbo.queue AFTER DELETE AS \
                 BEGIN SET NOCOUNT ON; \
                 UPDATE dbo.queue SET pos = pos - 1 WHERE pos > (SELECT MIN(pos) FROM deleted); \
                 END",
            ],
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_a_trigger_that_returns_rows_fails_the_write_it_fired_on() {
        use crate::db::{
            ApplyOutcome, ApplyStage, CancelToken, FetchedCell, StepKind,
            conformance::verified_steps,
        };

        let connection =
            crate::db::Connection::open(crate::db::ConnectionConfig::SqlServer(live_config()))
                .expect("connection should open");
        let table = "verified_trigger_rows";
        let scratch = ScratchTable(&connection, table);
        scratch.drop_all();
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("`{sql}`: {error}"))
        };
        run(&format!(
            "CREATE TABLE dbo.{table} (id int PRIMARY KEY, label nvarchar(50));
             INSERT INTO dbo.{table} VALUES (1, N'one')"
        ));
        // Matches nothing the update names, and still answers one row.
        run(&format!(
            "CREATE TRIGGER dbo.{table}_rows ON dbo.{table} AFTER UPDATE AS \
             BEGIN SELECT 1 AS audited; END"
        ));
        let row = run(&format!("SELECT * FROM dbo.{table} WHERE id = 1"));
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
        let write =
            format!("UPDATE \"dbo\".\"{table}\" SET \"label\" = N'changed' WHERE \"id\" = '1'");
        let steps = verified_steps(Engine::SqlServer, &write, vec![(StepKind::Update, before)]);

        let outcome = connection.apply_verified(&steps, &CancelToken::default());

        assert!(
            matches!(
                outcome,
                ApplyOutcome::Failed {
                    stage: ApplyStage::Write(0),
                    ..
                }
            ),
            "{outcome:?}"
        );
        let label = run(&format!("SELECT label FROM dbo.{table} WHERE id = 1"));
        assert_eq!(label.rows[0].get(0), Some("one"), "rolled back");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_an_instead_of_trigger_that_writes_nothing_still_counts_its_row() {
        use crate::db::{
            ApplyOutcome, CancelToken, FetchedCell, StepKind, conformance::verified_steps,
        };

        let connection =
            crate::db::Connection::open(crate::db::ConnectionConfig::SqlServer(live_config()))
                .expect("connection should open");
        let table = "verified_instead_of";
        let scratch = ScratchTable(&connection, table);
        scratch.drop_all();
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("`{sql}`: {error}"))
        };
        run(&format!(
            "CREATE TABLE dbo.{table} (id int PRIMARY KEY, label nvarchar(50));
             INSERT INTO dbo.{table} VALUES (1, N'one')"
        ));
        run(&format!(
            "CREATE TRIGGER dbo.{table}_skip ON dbo.{table} INSTEAD OF UPDATE AS BEGIN SET NOCOUNT ON; END"
        ));
        let row = run(&format!("SELECT * FROM dbo.{table} WHERE id = 1"));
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
        let write =
            format!("UPDATE \"dbo\".\"{table}\" SET \"label\" = N'changed' WHERE \"id\" = '1'");
        let steps = verified_steps(Engine::SqlServer, &write, vec![(StepKind::Update, before)]);

        // The documented limit: the outer statement's count is 1, though the
        // trigger wrote nothing.
        let outcome = connection.apply_verified(&steps, &CancelToken::default());
        assert!(
            matches!(outcome, ApplyOutcome::Applied { affected: 1, .. }),
            "{outcome:?}"
        );
        let label = run(&format!("SELECT label FROM dbo.{table} WHERE id = 1"));
        assert_eq!(
            label.rows[0].get(0),
            Some("one"),
            "the trigger kept the row"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MSSQL_URL"]
    fn live_each_write_of_a_verified_sequence_is_counted_apart() {
        use crate::db::{
            ApplyOutcome, CancelToken, FetchedCell, StepKind, conformance::verified_steps,
        };

        let connection =
            crate::db::Connection::open(crate::db::ConnectionConfig::SqlServer(live_config()))
                .expect("connection should open");
        let table = "verified_counted_apart";
        let scratch = ScratchTable(&connection, table);
        scratch.drop_all();
        let run = |sql: &str| {
            connection
                .query(sql, &CancelToken::default(), Fetch::default())
                .unwrap_or_else(|error| panic!("`{sql}`: {error}"))
        };
        let fill = || {
            run(&format!(
                "DELETE FROM dbo.{table}; INSERT INTO dbo.{table} VALUES (1, N'one'), (2, N'two')"
            ))
        };
        run(&format!(
            "CREATE TABLE dbo.{table} (id int PRIMARY KEY, label nvarchar(50))"
        ));
        fill();
        let read = |id: u32| -> Vec<FetchedCell> {
            let row = run(&format!("SELECT * FROM dbo.{table} WHERE id = {id}"));
            row.columns
                .iter()
                .enumerate()
                .map(|(index, column)| FetchedCell {
                    column: column.name.clone(),
                    text: row.rows[0].get(index).map(str::to_string),
                    cell_type: None,
                    column_type: column.data_type.clone(),
                })
                .collect()
        };
        let types: Vec<(String, String)> = [("id", "int"), ("label", "nvarchar")]
            .iter()
            .map(|(column, kind)| ((*column).to_string(), (*kind).to_string()))
            .collect();
        let batch = sql::draft_batch(
            Engine::SqlServer,
            &[sql::DraftDelete {
                schema: "dbo".into(),
                table: table.into(),
                keys: vec![("id".into(), "2".into())],
                null_keys: Vec::new(),
                types: types.clone(),
            }],
            &[PendingRow {
                schema: "dbo".into(),
                table: table.into(),
                sets: vec![("label".into(), NewValue::Value("changed".into()))],
                keys: vec![("id".into(), "1".into())],
                types: types.clone(),
                ..PendingRow::default()
            }],
            &[],
        )
        .expect("the draft is written");
        let steps = verified_steps(
            Engine::SqlServer,
            &batch,
            vec![(StepKind::Delete, read(2)), (StepKind::Update, read(1))],
        );
        let rows = || {
            run(&format!("SELECT id, label FROM dbo.{table} ORDER BY id"))
                .rows
                .iter()
                .map(|row| {
                    (
                        row.get(0).map(str::to_string),
                        row.get(1).map(str::to_string),
                    )
                })
                .collect::<Vec<_>>()
        };

        // Every re-read runs before the first write, so both find row 1; the
        // `DELETE` before the update then takes it, and the update's count of
        // none is what fails the apply.
        let delete_one = sql::draft_batch(
            Engine::SqlServer,
            &[sql::DraftDelete {
                schema: "dbo".into(),
                table: table.into(),
                keys: vec![("id".into(), "1".into())],
                null_keys: Vec::new(),
                types: types.clone(),
            }],
            &[],
            &[],
        )
        .expect("the delete is written");
        let gone_first = verified_steps(
            Engine::SqlServer,
            &delete_one,
            vec![(StepKind::Delete, read(1))],
        );
        assert_eq!(
            connection.apply_verified(
                &[gone_first[0].clone(), steps[1].clone()],
                &CancelToken::default()
            ),
            ApplyOutcome::Miscounted {
                step: 1,
                count: Some(0)
            }
        );
        assert_eq!(
            rows(),
            [
                (Some("1".into()), Some("one".into())),
                (Some("2".into()), Some("two".into()))
            ],
            "the deleted row came back with the rollback"
        );

        let outcome = connection.apply_verified(&steps, &CancelToken::default());
        assert!(
            matches!(outcome, ApplyOutcome::Applied { affected: 2, .. }),
            "{outcome:?}"
        );
        assert_eq!(rows(), [(Some("1".into()), Some("changed".into()))]);
    }
}
