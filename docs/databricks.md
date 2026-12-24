# Connecting to Databricks SQL

Choose **Databricks** in New Connection. DBDelve uses the
[Statement Execution API](https://docs.databricks.com/api/workspace/statementexecution)
over HTTPS. DBDelve verifies the workspace hostname and certificate using
the system trust store. There is no driver to install.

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
The grid is read-only. Import Rows, SQL schema exports and entity-relationship
diagrams are unavailable for Databricks connections.
SQL you type runs under the profile's connection mode and your Databricks
permissions. Use an identity with read-only grants if you need the server
to enforce read-only access.

Run one statement per request. Session settings, temporary objects and
transactions do not carry across requests. The API's inline results have
a 25 MiB limit. Select fewer columns or narrow the query if it exceeds
that limit. Editing the workspace host or duplicating the connection
requires a fresh token.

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
cargo test --locked -- live_databricks_ --ignored --test-threads=1
```

These tests check server authentication, catalog and column discovery,
schema binding, SQL NULLs, cancellation and connection reuse. Public CI runs
the mock tests and excludes both credentialed tests.
