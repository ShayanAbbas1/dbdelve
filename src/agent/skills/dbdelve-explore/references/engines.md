# Engine-Specific Guidance for DBDelve MCP

## MySQL and MariaDB
- **MySQL 5.x (before 8.0) on large schemas:** Avoid `information_schema.TABLES` / `information_schema.STATISTICS` joins across big schemas — MySQL 5.x opens every table's `.frm` file and can stall past the deadline.
- Prefer `describe_table` and `list_tables` (DBDelve automatically uses `SHOW FULL TABLES`, `SHOW FULL COLUMNS`, `SHOW INDEX`, and `SHOW TABLE STATUS` on MySQL 5.x).
- If you need direct metadata queries via `execute_sql`, `SHOW INDEX FROM ...`, `SHOW [FULL] COLUMNS FROM ...`, `SHOW TABLE STATUS ...`, and `SHOW CREATE TABLE ...` are all permitted as plain reads.

## Postgres
- Agent reads run with `default_transaction_read_only = on`.
- Built-in function checks are version-aware; unlisted functions run on Read-only profiles (held read-only by the server) and require human approval on Read-write/Full profiles.

## SQLite, Turso, and DuckDB
- SQLite and DuckDB agent reads open the database file read-only; Turso sets `PRAGMA query_only`.
- DuckDB opens a fresh connection per call, so it cannot see in-memory databases or user-attached databases, and **all agent writes on DuckDB are refused**.
- On DuckDB, string literals containing `.`, `/`, or `\` are treated as sensitive reads (potential file/URL paths) and follow the Sensitive reads policy (`Deny` by default).

## SQL Server, Snowflake, ClickHouse
- SQL Server and Snowflake have no server-side read-only session hold; DBDelve's statement gate enforces read-only classification.
- ClickHouse sends `readonly=2` on agent read requests.

## MongoDB and Redis
- Both engines pass through DBDelve's command gate (`mql` / `redis_cmd`).
- Commands that disclose credentials, privileges, or other clients' details (Redis `CONFIG GET`, `CLIENT LIST`, `ACL LIST`, `ACL GETUSER`; MongoDB `currentOp`, `$currentOp`, `connectionStatus` with `showPrivileges`) are refused.
