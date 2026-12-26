# Connecting to Databricks SQL

Select **Install** beside **Databricks** in New Connection the first time you use it.
Once installed, choose **Databricks**. DBDelve uses the
[Statement Execution API](https://docs.databricks.com/api/workspace/statementexecution)
over HTTPS. DBDelve verifies the workspace hostname and certificate using
the system trust store.

1. In your Databricks workspace, open **SQL Warehouses**, select a warehouse
   and open **Connection details**. Copy **Server hostname** into
   **Workspace host**. Use only the hostname, without a port or path.
2. Enter the **Warehouse ID**. If you have the HTTP path
   `/sql/1.0/warehouses/abc123`, the ID is `abc123`.
3. Enter a Unity Catalog **Catalog** you can access. A profile opens one
   catalog. Pick a schema from the title bar after connecting.
4. Paste a personal access token for that workspace into **Access token**.
   **Test** runs `SELECT 1`, which can start the warehouse and incur charges.
   Save the profile to keep the token in the OS credential store, bound
   to this workspace. On macOS, earlier DBDelve versions cannot read the
   credential vault while it contains a Databricks token.

Your identity needs permission to use the warehouse, catalog and schema,
and permission to read the tables you want to browse. DBDelve lists the
tables and views visible through the catalog's information schema.

You can page, sort, filter and export results, including CSV and JSON files.
SQL schema export is unavailable. ER diagrams use
visible Unity Catalog tables and declared keys in the current catalog. These
constraints are informational. A missing declaration or limited visibility
can leave a relationship off the diagram.
SQL you type runs under the profile's connection mode and your Databricks
permissions. Use an identity with read-only grants if you need the server
to enforce read-only access.

Run one statement per request. Session settings, temporary objects and
transactions do not carry across requests. The API's inline results have
a 25 MiB limit. Select fewer columns or narrow the query if it exceeds
that limit. Editing the workspace host or duplicating the connection
requires a fresh token.

## Editing rows

Open a managed or external Delta table, or select all its columns once
from one table in the connected catalog. Qualify the schema or choose it
in the title bar. Read-write or Full mode and permission to modify the
table are required. You can update cells and delete one row at a time.
Review the generated SQL before applying it. Use Import Rows to add rows.

DBDelve checks Unity Catalog metadata before enabling edits. It supports
integer, Boolean, STRING and DATE columns. Joins, computed columns, partial
projections, views, tables with visible column masks or row filters, and
unverifiable results stay read-only. The catalog exposes only metadata your
identity can see.

A declared key does not guarantee uniqueness. Each statement matches every
original value, including NULLs, and changes a row only if exactly one row
matches in the same Delta snapshot. This count can scan the table.
Statements commit independently. If a row changed, disappeared or matches
more than once, the batch stops and earlier changes remain committed.
Refresh the table before editing again. If the warehouse did not confirm
a change, check its query history and the table before retrying.

[Review an edit](screenshots/databricks-grid-review.png) · [See the refreshed grid](screenshots/databricks-grid-applied.png) · [See a rejected duplicate](screenshots/databricks-grid-duplicate.png)

## Importing rows

Choose **Import Rows** on a table to load CSV, TSV or JSON. Review the
column mapping and generated INSERTs. You need Read-write or Full mode
and permission to modify the table. Views do not support imports.
DBDelve refuses generated imports when a schema, table or mapped column
name contains a backtick.

When the warehouse supports `DESCRIBE TABLE EXTENDED … AS JSON`, Import
Rows checks for column defaults. You can leave a required column unmapped
when the warehouse reports a default. If that metadata is unavailable,
map every required column.

Each chunk commits independently. A failure or cancellation stops later
chunks and leaves earlier commits in place. If a response is lost, check
the table and warehouse query history before retrying. Replaying the same
file can duplicate rows.

## Checking the driver

Run `cargo test --locked -- databricks` for the offline tests. They use
synthetic responses on loopback, including an editor workspace that opens
a table and fetches the second chunk. The test server accepts only a fixed
dummy token. The shipped client requires HTTPS.

### Live warehouse checks

Use a small test warehouse and an identity with permission to use it and
read the chosen catalog's information schema. These checks can start compute
and consume quota. They run only read queries, including a cancellation
request for the test's own statement. A fast query may finish before the
cancel arrives. The test accepts either confirmed outcome and checks that
the next query succeeds.

Set these variables in a trusted test environment. Keep the token in its
secret store and exclude it from screenshots, shell history and source control.

| Variable | Value |
| --- | --- |
| `DATABRICKS_HOST` | Exact workspace hostname from Connection details |
| `DATABRICKS_WAREHOUSE_ID` | SQL warehouse ID |
| `DATABRICKS_CATALOG` | Catalog with accessible `information_schema.tables` |
| `DATABRICKS_TOKEN` | Short-lived bearer token for this workspace |

Run the two ignored tests explicitly on a trusted checkout.

```sh
cargo test --locked -- live_databricks_catalog_columns_and_schema live_databricks_cancel_and_reuse --ignored --test-threads=1
```

These tests check server authentication, catalog and column discovery,
schema binding, SQL NULLs, cancellation and connection reuse. Public CI runs
the mock tests and excludes every credentialed test.

### Optional live import and ER diagram check

Use a separate empty schema whose name starts with `dbdelve_qa_`. Set
`DATABRICKS_TEST_SCHEMA` to its name. The identity must be able to create
Delta tables in this schema and read, write and drop its own tables.
The following check creates two uniquely named tables, imports a CSV,
reads it back and verifies a declared foreign key. It attempts to drop
both tables on exit. Check the schema after an interrupted run.

```sh
cargo test --locked -- live_databricks_import_and_diagram --ignored
```

### Optional live grid check

Use the same disposable schema and permissions as the import test.
This check creates one Delta table, updates and deletes rows, verifies
duplicate and stale matches leave the data unchanged, and attempts to
drop the table on exit.

```sh
cargo test --locked -- live_databricks_grid --ignored
```
