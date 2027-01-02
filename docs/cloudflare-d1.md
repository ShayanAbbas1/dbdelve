# Connecting to Cloudflare D1

Choose **Cloudflare D1** in New Connection. DBDelve connects directly to
Cloudflare's [D1 REST API](https://developers.cloudflare.com/api/resources/d1/)
over HTTPS using the system trust store. No proxy Worker is required.

1. Copy your **Account ID** from the Cloudflare dashboard.
2. Enter the **Database** name or UUID to open first. After connecting, DBDelve
   lists the account's D1 databases in the sidebar so you can browse and query
   any of them on the same profile.
3. Paste a Cloudflare **API token** with D1 read (or edit) permission for that
   account. Save the profile to store the token in the OS credential store,
   bound to this Account ID. On macOS, earlier DBDelve versions cannot read the
   credential vault while it contains a Cloudflare D1 token.

DBDelve executes statements against `POST /accounts/{account_id}/d1/database/{database_id}/raw`
and lists databases via `GET /accounts/{account_id}/d1/database`. Internal
SQLite and Cloudflare tables (`sqlite_%`, `_cf_%`, `d1_%`) are hidden from the
explorer.

You can browse tables, views, columns, indexes and foreign keys, copy DDL,
filter, sort, page and export results. Each request is stateless: session
settings and multi-statement interactive transactions do not carry across
requests. SQL you type runs under the profile's connection mode and your API
token's permissions. D1 has no server-side read-only session hold; use a
read-only API token when you need the server to enforce read-only access.

Grid editing, Import Rows and ER diagrams are not offered in this initial
release.

## Checking the driver

Run `cargo test --locked -- db::d1` for the offline tests, which use a synthetic
loopback mock. The shipped client requires HTTPS and refuses redirects.

### Live D1 check

Create a disposable D1 database and set these variables in a trusted test
environment:

| Variable | Value |
| --- | --- |
| `CLOUDFLARE_ACCOUNT_ID` | Cloudflare Account ID |
| `CLOUDFLARE_D1_DATABASE` | Disposable D1 database name or UUID |
| `CLOUDFLARE_API_TOKEN` | Scoped API token with D1 edit permission |

Run the ignored live test:

```sh
cargo test --locked -- live_d1_catalog_columns_and_query --ignored --test-threads=1
```

This test lists databases, creates a uniquely named table, inserts sample rows
(including `BLOB` and `NULL`), verifies catalog hiding, structure, DDL and query
rendering, and drops the table before exiting.
