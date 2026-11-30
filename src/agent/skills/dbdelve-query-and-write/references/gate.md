# DBDelve Agent Gate & Policy Reference

## Hard Refusals (`refused_by_gate` in every mode and policy)
- Empty input or more than one statement in a single call.
- Unreadable SQL (cannot be parsed cleanly by the engine's SQL parser).
- `DROP`, `TRUNCATE`, and any `DELETE` (even with a `WHERE` clause).
- `ALTER TABLE` containing any operation other than `ADD COLUMN`.
- Session-modifying statements (`SET`, `USE`, `BEGIN`/`COMMIT`/`ROLLBACK`, savepoints, user-variable assignment `:=`).
- Server-side scripts (e.g. Redis `EVAL`/`FCALL`, MongoDB `$where`) and disclosure commands.
- Statements requiring `Full` mode (`GRANT`, `REVOKE`, role management, `COPY ... FROM/TO PROGRAM`, etc.) — a `Full` profile grants an agent nothing beyond `Read-write`.
- All writes on DuckDB.

## Profile Mode Ceiling
- **Read-only:** All writes are refused (`refused_by_gate`). Plain reads run on the read-only lane.
- **Read-write / Full:** Eligible writes follow the AI Features **Writes** policy (`Ask` by default, configurable to `Deny`, `Ask`, or `Auto`).

## Sensitive Reads
- Calls to egress functions (`pg_read_file`, MySQL `load_file`, DuckDB `read_csv`/`read_xlsx`, ClickHouse `url`/`s3`/`file`/`remote`/`executable`/`eval`), DuckDB bare file paths, or unlisted/user-defined functions on `Read-write`/`Full` profiles are classified as **Sensitive reads**.
- Sensitive reads default to `Deny` (`refused_by_policy`) and can only be set to `Deny` or `Ask` (never `Auto`).

## Status Codes
- `executed`: Statement or tool completed.
- `rejected`: Denied by the user in the approval dialog or stopped by hiding/disabling agent access.
- `expired`: Approval dialog was not answered within 5 minutes.
- `refused_by_gate`: Blocked by DBDelve's safety gate or invalid target.
- `refused_by_policy`: Blocked by the user's AI Features policy.
- `failed`: Database error, connection failure, or 60 s call deadline exceeded.
- `app_not_running`: DBDelve is closed or its MCP server is off.
