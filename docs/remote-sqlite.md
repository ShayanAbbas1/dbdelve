# SQLite and Turso on a server

In **New connection**, choose **SQLite** or **Turso**, then pick a **Location**.

| Database | Engine | Location | What to enter |
| --- | --- | --- | --- |
| SQLite file on a VPS | SQLite | SSH | SSH host and absolute remote file path |
| Turso file on a VPS | Turso | SSH | SSH host and absolute remote file path |
| Turso Cloud or a hosted libSQL database | Turso | libSQL | Database URL and access token |

## Turso Cloud and hosted libSQL

Paste the `libsql://` database URL on the welcome screen, or open **New
connection → Turso → Location → libSQL**. Enter the database URL and the
token in separate fields. The URL accepts `libsql://` or `https://` followed
by a host and optional port. Choose **Test** to check the connection.
DBDelve uses HTTPS and the system trust store. Saved tokens are bound to
the database address in the credential store. Changing the address clears
the token field.

New profiles start in **Read-only** mode. Use a read-only token for browsing
to enforce that limit on the server. You can browse tables, inspect keys and
DDL, draw diagrams and run SQL. To write, use a token with write permission
and choose the appropriate connection mode. Grid editing and imports are
unavailable.

The server must support Hrana 3 over HTTPS at `/v3/pipeline`. Run one SQL
statement per request. Explicit transactions keep a stream until commit or
rollback, subject to the server's idle timeout. DBDelve sends the token only
to the configured endpoint. Transactions may fail on servers that require
subsequent requests to use a different `base_url`. Outside a transaction, session
settings and temporary objects do not persist. Cancel cannot interrupt a
statement the server has received. Check the outcome of a timed-out write
before retrying. If a reply exceeds 32 MiB, narrow the query or use a
`LIMIT` in the editor. The grid row limit applies after download.

## SSH connection permissions

Choose **Test** to check the connection. New profiles start in **Read-only**
mode. This limits the statements DBDelve sends. The desktop still opens a
regular database connection, so the worker may need filesystem write access
even for browsing. Use a dedicated login with only the permissions you need.
For editing, allow writes on the server and select **Read-write** in DBDelve.

To share with agents, connect first and grant access to the current SSH session.
Agent reads use a separate connection through the same worker. SQLite opens
that connection read-only. Turso uses `PRAGMA query_only` on the connection
along with DBDelve’s SQL checks. Disconnecting, losing the session or
reconnecting ends the grant. Agent writes are disabled because a fresh connection
could follow an SSH alias that changed after approval. Check the destination
and run any proposed writes in the SQL editor yourself.

## Files over SSH

Use the same DBDelve source revision as the desktop app. Build the worker
for your server's OS and architecture. The Turso worker includes SQLite.
On a Linux build machine with the [build prerequisites](../README.md) installed, run

```sh
cargo build --locked --release --no-default-features --features driver-worker,native-turso --bin dbdelve
```

Install `target/release/dbdelve` as `dbdelve-file-worker` on the remote
login's non-interactive PATH. For example, on the server, from the build directory, run

```sh
sudo install -m 0755 target/release/dbdelve /usr/local/bin/dbdelve-file-worker
```

The worker runs under the SSH login and exits with the session. It needs access
to the existing database and its journal or WAL files. Use a dedicated account
and restrict its filesystem permissions. A login able to run the worker can open
other files accessible to it. No database port needs to be exposed.

Set the port, user, identity file or jump host in your local SSH config.
For example, in `~/.ssh/config` add

```sshconfig
Host reports
    HostName vps.example.org
    User reporting
    IdentityFile ~/.ssh/reports
```

Verify the server's fingerprint in a terminal first. Load encrypted keys
into your SSH agent. Check the same login DBDelve will use with

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes reports dbdelve-file-worker --driver-check
```

The only output on stdout should be `turso`. If you see a greeting, configure
your shell to print it only for interactive logins. DBDelve requires a known
host key and non-interactive authentication.

Enter `reports` under **SSH host** and, for example, `/srv/data/orders.db`
under **Remote file**. You can also paste `sqlite+ssh://reports/srv/data/orders.db`
or `turso+ssh://reports/srv/data/orders.db` on the welcome screen. Percent-encode
special characters in URLs. The form accepts literal paths including spaces.
DBDelve sends the path and statements through the encrypted session.
The file stays on the server, which handles locking, transactions and cancellation.
Use the same alias and path for sessions sharing a Turso file. Another process
holding an exclusive file lock can prevent a connection.

## Editing and diagrams

Open a table to browse, filter, sort, export or edit. Open its schema diagram
to inspect keys and relationships. The login needs permission to read schema
metadata. For Turso, an editable result requires a single
schema-qualified table, all columns in order and a primary key that can be
matched exactly. For example, try `SELECT * FROM "main"."orders"`. Joins,
computed projections and ambiguous keys stay read-only.

- SQLite over SSH uses the desktop SQLite driver's editing checks, including
  verified edits on eligible tables without primary keys.
- Turso supports verified edits, drafts and Row mode on eligible tables.
