# Development databases

With no saved connection and no `PG*` environment configured, the app opens
on its welcome surface, where New connection takes one of the development
database URLs listed in `AGENTS.md`.

The ports can be moved with `DBDELVE_POSTGRES_PORT`, `DBDELVE_MYSQL_PORT`,
`DBDELVE_MARIADB_PORT`, `DBDELVE_MSSQL_PORT`, `DBDELVE_REDIS_PORT`, `DBDELVE_MONGO_PORT`,
`DBDELVE_CLICKHOUSE_PORT` and `DBDELVE_HTTP_PROXY_PORT`. The SQL Server image is
`linux/amd64` only, so on Apple silicon it runs under emulation and takes a
while to come up.

The ClickHouse container (`clickhouse-server:26.8`, built from
`dev/clickhouse/` with its seed baked in, so no bind mount records a worktree
path) serves the HTTP interface on 58123 and has no TLS listener, so the
TLS modes are tested offline only. The seed makes `conformance`, `accounts`,
`events` (partitioned, about a million rows), a view, a materialized view and
its target, a dictionary, the `analytics` database, the `edit_*` tables
(lightweight, heavy, projection, duplicates, summing), the `dbdelve_reader`
(`readonly = 1`) and `dbdelve_noalter` users, and `type_gallery` last: its
healthcheck counts the two rows of `type_gallery`, so a half-seeded container
is not healthy. The live tests are `cargo test clickhouse -- --include-ignored`.

The ClickHouse HTTP mock releases a completed execution's session before its
complete response becomes observable, including a zero-length body's headers.
Releasing after socket shutdown races the client's next request and invents a
`SESSION_IS_LOCKED`. A stall after an entire non-chunked body is complete too;
incomplete delayed or stalled executions hold their session until they finish
or are stopped.

Snowflake has no container. Its unit tests need nothing, and neither do its
mock tests: `snowflake/mock.rs` is a loopback HTTP server replaying responses
recorded from a real account (`dev/snowflake/fixtures`), with scripted
sequences, error statuses and truncated or stalled bodies for the failure
paths. A test build alone accepts an `http://` host, which is how a
connection reaches it; everywhere else the API is HTTPS. Its live tests are
`#[ignore]`d and read `DBDELVE_SNOWFLAKE_ACCOUNT`, `_USER`, `_PRIVATE_KEY` (an
absolute path) and `_DATABASE`, plus `_PRIVATE_KEY_PASSPHRASE`, `_WAREHOUSE`, `_ROLE`
and `_HOST` when set,
run with `cargo test snowflake -- --ignored`. The catalog test replaces and
drops a `DBDELVE_TEST` schema, and creates and drops a `DBDELVE_TEST_ARCHIVE`
schema beside it with plain `CREATE SCHEMA`, so an archive already in the
database fails the test rather than being replaced; one it made, it drops
however the run ends. A recording that no
longer matches what the server says is re-recorded from a live account, with
handles and request ids replaced by placeholders.

SQLite has no server to connect to. Build the file once, then give the form its
absolute path:

```sh
sqlite3 dev/dbdelve_dev.db < dev/sqlite/001-dbdelve-demo.sql
```

The seed uses `unhex()`, so it needs sqlite3 3.41 or later.

DuckDB has no server either. Build the file once, then give the form its
absolute path; the `duckdb` CLI comes from `brew install duckdb` or duckdb.org:

```sh
rm -f dev/dbdelve_dev.duckdb && duckdb dev/dbdelve_dev.duckdb < dev/duckdb/001-dbdelve-demo.sql
```

The seed expects a fresh file, hence the `rm`. It ends with `type_gallery`, a
table of DuckDB-only types (nested LIST/STRUCT/MAP, ENUM, HUGEINT, infinite
dates) for checking how a cell renders them.

`dev/load.sh` rebuilds Postgres `events` about a hundred columns wide for load testing;
it is opt-in and CI never runs it (see `CONTRIBUTING.md`).

**The MySQL container reports itself healthy when its init script failed.**
`mysqladmin ping` does not care whether the seed applied, so a half-seeded
database looks exactly like a good one. Check a row count, not the status;
`live_the_development_database_is_fully_seeded` is that check. SQL Server's own
healthcheck gates the same row count behind the seed marker file, since
`accounts` fills early in the script and would otherwise look done before it
is; `dev/mssql/entrypoint.sh` writes the marker only once the whole seed
succeeds, so `docker compose up -d --wait` waits for the whole seed rather
than the first table. A seed that failed part way leaves objects behind with no
marker, so a restart that finds none drops the database and login first and
reseeds from scratch instead of colliding with what it left behind.

## Live tests and CI

The `live_` tests are `#[ignore]`d and read `PGHOST`, `PGPORT`, `PGDATABASE`,
`PGUSER`, `PGPASSWORD`, `dbdelve_MYSQL_URL`, `dbdelve_MARIADB_URL`,
`dbdelve_MSSQL_URL`, `dbdelve_REDIS_URL`, `dbdelve_MONGO_URL`, `dbdelve_CLICKHOUSE_URL`, `dbdelve_SQLITE_PATH`, `dbdelve_TURSO_PATH`, `dbdelve_HTTP_PROXY_URL` and `dbdelve_SSH_CONFIG` (the
lowercase prefix is what they read; the last points `live_ssh_*` at the
config `dev/ssh/setup.sh` generates, an `ssh -F` rather than a connection
string); the `linux` job in `ci.yml` has the values
for the dev databases. It has no Snowflake account, so it skips the Snowflake
live tests but for the one that needs none; the mock tests stand in for them.
Full CI includes ignored tests (`--run-ignored all`), so a live test against a
server CI does not have must return early when its variable is unset, never
panic. The MySQL users-and-roles and pre-8.0 tests are such: they read
hand-seeded servers through `dbdelve_MYSQL56_URL`, `dbdelve_MYSQL_ROLES_URL`,
`dbdelve_MARIADB_ROLES_URL` and the `*_NOPRIV_URL` logins (see the tests in
`src/db/mysql_roles.rs` for what each is seeded with), and skip without them.

## CI selection

The `plan` job in `.github/workflows/ci.yml` compares the checked-out PR
merge with its base. Each changed file adds suites, including changes
beyond GitHub's 300-file path-filter limit. Unknown paths select all four
build jobs. Missing history also runs the renderer tests. Pushes to main
run the full suite. Changes limited to documentation, screenshots or Nix
packaging only need the planner. Main writes the Rust caches, and Db2
restores the Linux cache without competing to save its own copy.

- Changes confined to portable code such as `src/completion.rs` run the
  Linux offline suite. Platform conditionals in either version trigger
  all four jobs. Desktop presentation changes run offline on Linux,
  macOS and Windows. The Linux offline step leaves `PG*` unset so the
  headless tests do not try to connect to absent containers.
- Most native drivers and workspace changes keep the desktop suites and
  live Linux tests. The SQL parser alone uses Linux live tests and Db2.
  Engine dispatch and plugin changes exercise all four jobs. Db2 fixtures
  alone run only Db2.
- Platform adapters run where compiled, including the Linux and Windows
  updater modules in macOS tests. Renderer tests cover their vendor
  changes and full runs. On Windows, the storage tests check `APPDATA`.

Drafts run the selected Linux checks first when they provide coverage.
The `ready_for_review` event runs the complete selection for the merge.
Changes without a Linux job, vendor patches, unknown paths and CI
infrastructure keep their normal checks on drafts too.

Only Linux runs live tests. Nextest retries failing `live_` tests twice
and reports a retry success as flaky (`.config/nextest.toml`).
Check the selection rules with
`python3 -B -m unittest discover -s .github/ci`. Instructions for forcing
full coverage are in `CONTRIBUTING.md`.

## Postgres's Unix socket, for the SSH socket bridge

`compose.yaml` mounts one volume (`dbdelve-postgres-socket`) at
`/var/run/postgresql` in `postgres`, `bastion` and `bastion2`, so the bastions
see the server's socket as its own host would. The bastion image has `socat`
and `sudo`, a `postgres` user with the Postgres image's uid 999 (so the socket's
owner matches), and `dev ALL=(postgres) NOPASSWD: /usr/bin/socat`, which is
what `Run as postgres` needs. The `live_ssh_*` socket tests use these. The
image's default `pg_hba` trusts `local`, so peer authentication itself is not
exercised, only the bridge. A stack created before the volume existed needs
`docker compose up -d --build --force-recreate postgres bastion bastion2` to
pick it up.

## Proxies, for the live_proxy_ tests

The SOCKS5 proxy is the bastion itself: `proxy::live_socks5` runs
`ssh -N -D` to a free port, so it needs nothing beyond what the `live_ssh_*`
tests do. The HTTP proxy is compose's `http-proxy`, tinyproxy built from
`dev/proxy/` behind Basic credentials, reached through
`dbdelve_HTTP_PROXY_URL`. Without a `ConnectPort` line tinyproxy allows every
port, so its config allows exactly 5432, the port the tests reach `postgres`
on; a test through it to another engine adds that engine's port there. Both proxies reach the databases by service name,
which this machine cannot resolve, so the tests also prove the name is sent
unresolved. `cargo test live_proxy_ -- --ignored` runs them with the stack up
and `dev/ssh/setup.sh` run.

## Postgres through psqlODBC

The dev Postgres also runs as a conformance subject through the ODBC bridge,
which gives the plugin path a dialect whose `BEGIN` opens a transaction and
whose Read-only hold is a session statement. The route is a `DRIVER=/abs/path`
in `dbdelve_ODBC_POSTGRES` (credentials in `dbdelve_ODBC_POSTGRES_USER` and
`_PASSWORD`), because the bridge's unixODBC reads none of Homebrew's
configuration. On macOS, `brew install psqlodbc`, then
`DRIVER=/opt/homebrew/lib/psqlodbcw.so;Server=127.0.0.1;Port=55432;Database=dbdelve_dev`.
On Ubuntu the `odbc-postgresql` package puts it at
`/usr/lib/x86_64-linux-gnu/odbc/psqlodbcw.so`. Run
`cargo test --bin dbdelve db::external::psqlodbc -- --include-ignored`, with
`dbdelve_SSH_CONFIG` set and the bastion up for `live_external_through_a_tunnel`.

## Db2

Db2 is opt-in, because the image (`icr.io/db2_community/db2:12.1.5.0`) is
amd64-only, 7 GB on disk and slow to boot emulated: plain `docker compose up -d`
leaves it out. Start it with `docker compose --profile db2 up -d db2` on
`127.0.0.1:55000` (`DBDELVE_DB2_PORT`), user `db2inst1`, password `dbdelve`,
database `dbdelve` (Db2 names are at most 8 characters). The first start takes
about 2.5 minutes under Docker Desktop's emulation with 8 GB of VM memory. The
image prints "Setup has completed" and only then runs `/var/custom`, which is
`dev/db2/seed.sh` applying `dev/db2/init/`; the health check therefore reads
the `dbdelve_seeded` table, created last. A seed that failed part way is not
retried: `docker compose --profile db2 down -v`. The seed has the conformance
table, `scratch`, a foreign-keyed pair, a view and a materialized query table.

The bridge reaches it through IBM's ODBC driver, which `dev/db2/driver.sh`
downloads (SHA-256 pinned) into the gitignored `dev/db2/.cache` and whose path
it prints. Nothing from IBM is committed, and the cached package is not
redistributed. The route is a `DRIVER=/abs/path` in the connection string, with
no `odbcinst.ini`, because the bridge's unixODBC on macOS reads none of
Homebrew's configuration: `dbdelve_ODBC_DB2="$(dev/db2/driver.sh);HOSTNAME=127.0.0.1;PORT=55000;DATABASE=dbdelve;PROTOCOL=TCPIP"`
with `dbdelve_ODBC_DB2_USER` and `_PASSWORD`, then `cargo test -p
dbdelve-plugin-odbc --test bridge -- --include-ignored`. The same variables
run Db2 as a conformance subject through the host, which builds the bridge
itself: `cargo test --bin dbdelve db::external::db2 -- --include-ignored`. It
creates its own `DBDELVE_HOST_*` tables, and its `live_db2_through_a_tunnel`
also wants `dbdelve_SSH_CONFIG` and the bastion, which CI's Db2 job does not
run. For a driver manager
that wants the files (Homebrew's `isql` as a probe), `eval "$(dev/db2/driver.sh
--env)"` exports `ODBCSYSINI` and `ODBCINI` at generated files under the cache
and changes no global file; the driver is then `DRIVER=Db2`.

On macOS the driver is `libdb2.dylib`, which writes 32-bit `SQLLEN` values
into the 64-bit slots unixODBC hands it (a `SQLRowCount` of `-1` or a NULL
indicator reads as garbage in the high half); the bridge zero-initialises and
sign-extends them. That is also why
`isql` shows stale values in NULL cells. Linux uses `libdb2.so`; the
bridge handles either `SQLLEN` width. CI runs the `db2` job with `continue-on-error` until it has
proven stable.

**MongoDB's AWS IAM login has no container and no live test**: it needs a
deployment that trusts an AWS account. The unit tests in `src/db/aws.rs` cover
profile listing, per-profile resolution and the cache against config written
in the test, with no network. To check it end to end, by hand: in Atlas, add a
database user with the AWS IAM method for a role's ARN; give an AWS profile
that role (`role_arn` and `source_profile`, SSO, or a `credential_process`);
run `DBDELVE_VARIANT=dev cargo run`, create a MongoDB connection with SRV host
on, Authentication set to AWS IAM, that profile and a region, and press Test.
Then check that it also connects with both fields blank under
`AWS_PROFILE=<profile> AWS_REGION=<region>`, that a second connection on
another profile connects alongside it, and that a profile name that does not
exist fails by name rather than connecting as someone else.

## Oracle

`oracle` in `compose.yaml` is `gvenzl/oracle-free` (the `-slim-faststart`
image, with the database already created), on loopback port 51521 (`DBDELVE_ORACLE_PORT`)
and service `FREEPDB1`. `dev/oracle/init/001-dbdelve-demo.sql` seeds the
`dbdelve` user's schema; `type_gallery` comes last and the healthcheck counts
its rows, because the listener answers before the seed has run. The URL is in
`AGENTS.md`; `sslmode=disable` because the container speaks no TLS, and
`prefer` would try TLS first and fall back.

The `live_` tests in `src/db/oracle.rs` read `dbdelve_ORACLE_URL`. Most assert
the seed; `live_every_listed_relation_can_be_described_and_read` only reads, so
it can be pointed at any Oracle (12.1 or later, for `ORACLE_MAINTAINED`).

The 10G password verifier (a vendored patch, `stack.md`) has its own live test,
`cargo test -p oracledb --lib -- --ignored live_a_10g`, which reads
`dbdelve_ORACLE_10G_CONNECT` (`host:port/service`), `_USER` and `_PASSWORD`.
`gvenzl/oracle-free` cannot serve it; `gvenzl/oracle-xe:18-slim-faststart` can.
Add `SQLNET.ALLOWED_LOGON_VERSION_SERVER=8` to its `sqlnet.ora`, then as
SYSDBA:

```sql
ALTER SYSTEM SET sec_case_sensitive_logon = FALSE;
ALTER SESSION SET CONTAINER = XEPDB1;
CREATE USER t10g IDENTIFIED BY Tiger10g;
GRANT CREATE SESSION TO t10g;
-- Leave only the 10G verifier: the 16 hex digits this prints.
SELECT password FROM sys.user$ WHERE name = 'T10G';
ALTER USER t10g IDENTIFIED BY VALUES '<those digits>';
```
