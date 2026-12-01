---
name: dbdelve-explore
description: Explore schemas, tables, columns, indexes, foreign keys, and routines safely through DBDelve MCP tools without stalling large databases or blowing context budgets.
---

# Exploring Databases with DBDelve

Use DBDelve's structured catalog tools before writing ad-hoc metadata queries. Every read runs on a dedicated read-only connection lane and never shares the user's open transaction or session state.

## Recommended Discovery Flow

1. **Find visible connections:** Call `list_connections` (no arguments). Only profiles the user explicitly made visible to agents appear here.
2. **Locate objects cheaply:**
   - Use `list_databases` to see which databases exist on the server and which one the connection is currently on.
   - Use `search_schema` with a fuzzy `query` to find schemas, tables, views, functions, and procedures across the catalog. Note: `search_schema` does not search column names.
   - Use `list_schemas` to list all schemas, and `list_tables` to list tables/views in one schema with kind, partition parent, estimated row count, and on-disk size.
3. **Inspect structure and definitions:**
   - Use `describe_table` for columns (type, nullability, default), primary key, foreign keys, and indexes.
   - Use `show_ddl` for the exact `CREATE TABLE` / `CREATE VIEW` statement (including view SQL definitions, CHECK constraints, and table options).
   - Use `list_relationships` for all outgoing foreign keys in a schema, and `list_references` for incoming foreign keys pointing at one table across schemas.
   - Use `list_routines` and `describe_routine` for stored functions and procedures.
4. **Sample data carefully:** Use `execute_sql` with targeted `WHERE` filters and `LIMIT` clauses.

## Caps, Timeouts, and Statuses

- **Row cap:** `execute_sql` keeps at most **100 rows** per call (never rewrites your SQL). Always check the first `truncated:` header line to see if rows were dropped or cells clipped.
- **Output budget:** Replies are capped at **24,000 bytes** total and **2,000 characters** per cell. Select only the columns you need rather than `SELECT *` on wide or JSON/text tables.
- **Timeouts:** Read statements are bounded by a **30-second** statement timeout (or the profile's own shorter timeout) and a **60-second** total call deadline. If a call hits the deadline, DBDelve stops the statement on the server before reporting.
- **Statuses:** Every tool reply starts with `status: <status>`. Only `executed` succeeded. `app_not_running` means DBDelve is closed or its agent access is off — ask the user to open DBDelve or enable agent access before retrying. `refused_by_policy` means the user denied that tool or statement class in AI Features settings.

## Engine-Specific Notes

For engine-specific metadata and query tips (such as MySQL 5.x `SHOW` statements vs. `information_schema`, DuckDB per-call isolation, MongoDB, and Redis), read `skill://dbdelve-explore/references/engines.md`.
