# Oracle

DBDelve speaks to Oracle Database over Oracle's own Rust driver: pure Rust, no
Oracle Client or Instant Client to install. This page is what you need to know
before filling in the form.

## Connecting

Choose **Install** beside **Oracle** in New Connection the first time you use it.
Once installed, choose **Oracle** and enter the host, port (1521 when blank),
the **service name** in the Database field, username, password and TLS. A URL
works too:

```text
oracle://scott:tiger@db.example.com:1521/ORCLPDB1
```

A SID cannot be used: connect to the service the database registers. Blank
passwords and usernames with `@` work.

## TLS

`Disable` is plaintext. `Prefer` tries TLS and falls back to plaintext when TLS
could not be set up; a refused login is never retried. `Require`, `Verify CA`
and `Verify Full` all verify the server certificate, which is stricter than
`require` in other clients. For a wallet, select the directory containing
`ewallet.pem` in **Wallet directory**. When the wallet includes a client
private key, the driver uses its certificates for client authentication
only. If the server's CA is trusted only through that wallet, certificate
verification fails.

A TLS connection through an SSH or SSM tunnel is refused because the
certificate would be checked against the tunnel's address.

## What it does and does not do yet

You can browse schemas, run SQL, inspect table structure and copy DDL.
Copy DDL and Show DDL use `DBMS_METADATA` for tables, views and materialized
views. Oracle may restrict definitions outside your own schema.

An **ER diagram** shows base tables and their declared foreign keys. It uses
the catalog your login can see, so a link to a table in another schema may
be missing if Oracle hides the referenced key. Views and materialized views
are omitted.

You can export query results to CSV and JSON. For SQL INSERT exports, prefer
CSV or JSON when a value exceeds Oracle’s standard literal limit (4000 bytes
of text or 2000 bytes of binary), or includes time zones or intervals. The
exporter refuses those INSERTs and unsupported column types such as JSON,
VECTOR and objects. CSV and JSON exports use the values displayed in the
grid, including any placeholders.

**Empty LOBs can be lost on export.** The native driver reads CLOB, NCLOB
and BLOB values as LONG text or bytes. A zero-length LOB can arrive as NULL,
so the grid and SQL INSERT exports can show NULL for a non-null value.
Check `DBMS_LOB.GETLENGTH(column_name)` in the source query before moving
data. An empty LOB has length zero and a NULL LOB has NULL length.

**Import Rows** accepts CSV, TSV, JSON or clipboard data for tables on a
Read-write or Full profile. It uses a separate session and commits the whole
file after every row succeeds. A failed INSERT or a cancellation while
inserting rows triggers a rollback. Once the final INSERT has succeeded,
Cancel cannot stop the queued COMMIT. The editor's pending work stays separate.

Map text, numeric and RAW columns. Use pairs of hexadecimal digits for RAW,
optionally prefixed with `0x`. Each input value can contain up to 4000 bytes.
Empty strings become NULL. Identity and virtual columns are skipped. Leave
unsupported columns such as dates and timestamps unmapped when the table
can supply their defaults. Review the SQL before importing.

DBeaver and TablePlus profile imports and SQL schema dumps are unavailable
for Oracle. The grid is read-only. The SQL editor can run writes when the
profile and database permissions allow them.

- After a write or a locking read such as `SELECT ... FOR UPDATE`, finish
  the transaction with `COMMIT` or `ROLLBACK`. Oracle can commit outstanding
  work when you run DDL. DBDelve treats procedure calls and PL/SQL blocks
  as potentially leaving work pending, even when they commit internally.
- A statement is sent as typed. A PL/SQL block cut from its final `;` gets it
  back, since a block needs one and plain SQL must not have one.
- An empty string is NULL in Oracle, so an empty cell is shown as NULL.
- **Cancel** asks Oracle to stop the running call. If Oracle acknowledges
  the interruption, the session and any open transaction survive. If a normal
  reply arrives first over plain TCP, DBDelve keeps the result and immediately
  closes the session. DBDelve also closes the session over TLS or when Oracle
  does not acknowledge the interruption within two seconds. Uncommitted work
  may roll back. Disconnecting does not guarantee that the statement stopped.
  Check the server before retrying a write whose outcome is unclear.
- The catalog hides Oracle's own schemas, which needs Oracle 12.1 or later.
- Types the grid cannot render yet (JSON, VECTOR, objects) show as `<TYPE>`.

The development container:

```text
oracle://dbdelve:dbdelve@127.0.0.1:51521/FREEPDB1?sslmode=disable
```
