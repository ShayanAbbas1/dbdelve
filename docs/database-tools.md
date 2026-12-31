# Database tools

Connect first. Open the command palette and search for **Database Tools** to
work on the active database. In the connections tree, right-click a database
to choose it explicitly. In the simple sidebar, the menu is on the schema row.

## Back up and restore

Choose **Back Up Database**, **Back Up Schema Only** or **Back Up Data Only**.
Choose a new file. DBDelve streams the utility's output to a private temporary
file beside it, then publishes the completed backup without replacing an
existing file. The result grid's row limit has no effect.

On Windows, the backup grants access only to your account, even in a shared
folder. DBDelve checks these permissions before streaming data. If the file
system cannot enforce them, choose a folder on a volume that supports Windows
access control lists, such as NTFS.

On Unix, choose a directory that only trusted accounts can write to. DBDelve
checks the file identity before and after publication. If another writer
substitutes a file between those checks, DBDelve reports failure, but the
substitute may remain at the chosen path. Do not use it as a backup.

Install matching native utilities on the PATH seen by DBDelve. On macOS a
GUI launch can have a different PATH from a terminal.

| Direct TCP connection | Backup | Restore | File |
| --- | --- | --- | --- |
| PostgreSQL | `pg_dump` | `pg_restore` | Custom archive (`.backup`) |
| MySQL | `mysqldump` | `mysql` | SQL script (`.sql`) |
| MariaDB | `mariadb-dump` | `mariadb` | SQL script (`.sql`) |

Use a utility version compatible with the server. A backup covers one
database. Server accounts and cluster settings need separate administration.
Protect the file as you would the database itself.

To restore, connect to an existing destination with **Full** access, choose
**Restore Database**, select the file and check the server and database in
the confirmation. **Only use backups you trust.** Utilities execute the
file's commands directly. A script can change other databases. For a full
backup, start with an empty database. For separate files, restore the schema
before the data. Database constraints may prevent a data-only restore.
A failed or cancelled restore may already have committed changes. DBDelve
refreshes the connected database after these attempts too.

The status bar lets you cancel. PostgreSQL restores run in one transaction
and skip ownership and grants. MySQL and MariaDB can commit changes before
an error or cancellation. Inspect the destination before retrying.
For consistent snapshots on MySQL and MariaDB, use transactional tables
and avoid concurrent schema changes.

These commands open a separate connection. Finish transactions first.
Tunnels, local sockets, service profiles and plugin connections are excluded.
The utility must support the configured TLS checks. MariaDB clients that
can fall back to plaintext cannot guarantee require or verify-ca, so those
modes are refused. Configure an explicit CA for MySQL or MariaDB certificate
verification.

## Copy tables

Right-click a regular table in the active database.

- **Duplicate Table** takes a new table name and prepares a server-side copy.
- **Copy Table To** lists other open connections using the same engine.
  The table keeps its name. Choose a destination where it does not exist.
  MySQL and MariaDB target the selected database explicitly. Check the
  schema and foreign key references before running the SQL.

Clear **Include all rows** for structure only. Review the new query tab,
then select the whole script and run it. Stop if creation fails. The
remaining statements assume a new table. Cross-connection SQL includes
all selected rows in a saved scratch tab and uses batches of up to 250
rows per INSERT. DBDelve refuses scripts over 2 MiB or 128 editor statements
without opening a partial copy. For larger transfers, copy the structure
first and export the rows to a file.

When copying SQLite rows between connections, DBDelve checks that binary and
numeric values can be replayed with their storage classes intact. A structure-only
copy skips these checks. MySQL and MariaDB row transfers reject zero
AUTO_INCREMENT keys and cyclic foreign keys to avoid changed keys or partial imports.
Text with backslashes or NUL bytes uses UTF-8 hex literals. DBDelve refuses
table definitions with backslash escapes that could change under a different SQL mode.

| Engine | Duplicate Table behavior |
| --- | --- |
| PostgreSQL | LIKE includes defaults and indexes. Check identity counters and shared serial sequences. Foreign keys are omitted. |
| MySQL and MariaDB | LIKE on local storage omits foreign keys and triggers. A zero AUTO_INCREMENT key requires NO_AUTO_VALUE_ON_ZERO in the session. Otherwise the insert stops with error 1242 to prevent renumbering. |
| SQLite | Copies the ordinary table definition in main. Separate indexes and triggers are omitted. Foreign keys still reference the original targets. |
| SQL Server | SELECT INTO retains types, nullability and directly selected identity columns. Indexes, defaults, keys and other constraints are omitted. |
| DuckDB | Copies columns and types. Keys, defaults and indexes are omitted. |

## Duplicate a database

**Duplicate Database** opens a new tab with SQL to review. Edit the proposed
destination and run the whole script when ready.

- PostgreSQL uses a template. Run from another database, close sessions connected to the source
  and run outside a transaction.
- Snowflake uses a database clone.
- SQLite asks for a new file and prepares a VACUUM INTO statement.
- MySQL and MariaDB copy visible base tables and columns on the server.
  DBDelve refuses databases containing system-versioned tables to avoid dropping history.
  Metadata scripts over 2 MiB are refused. Each table is copied separately. Foreign keys, views, routines, triggers
  and grants are excluded. An error can leave a partial database.
  If a row has a zero in an AUTO_INCREMENT column, enable
  `NO_AUTO_VALUE_ON_ZERO` on the session before running the script. Otherwise
  the insert fails with error 1242 to prevent the server from changing the key.
