# Spanner

DBDelve uses Google's Rust client to connect to Google Cloud Spanner, the
emulator and Spanner Omni over gRPC. It reads GoogleSQL databases.

## Signing in

Which credential is used is decided by which field is filled in:

| Endpoint | Key file | Signs in with |
| --- | --- | --- |
| filled | either | plaintext gRPC without credentials |
| blank | filled | the service account key in that file |
| blank | blank | your application default credentials |

- **A service account key** is the JSON file Google Cloud gives you for one.
  Google's client signs a short-lived token locally. The profile stores only
  the **absolute path** to the key.
- **Application default credentials** are found the way Google's own tools
  look for them: the file `GOOGLE_APPLICATION_CREDENTIALS` names, else
  `application_default_credentials.json` in the directory `CLOUDSDK_CONFIG`
  names, else in `~/.config/gcloud` (`%APPDATA%\gcloud` on Windows). That is
  the file `gcloud auth application-default login` writes. A user's sign-in is
  billed to the file's `quota_project_id` when it has one.
- **Not supported:** the metadata server, workload identity federation
  (`external_account`) and impersonated service accounts. A credentials file
  of another type is refused by name.

## The form

| Field | |
| --- | --- |
| Project | The Google Cloud project id. |
| Instance | The Spanner instance id. |
| Database | Required. A profile browses one database; Select Database lists the instance's others. |
| Key file | Absolute path to a service account's JSON key. Blank uses application default credentials. |
| Endpoint | Leave blank for Google Cloud over TLS. For an emulator or Omni, enter `grpc://host:port` with the server's gRPC port. |
| Statement timeout | Seconds to wait for a result or the next row. Blank leaves this client timeout off. |

There is no connection URL for Spanner; fill the fields in instead.

## Things that behave differently here

- **Each run is its own transaction.** A read runs in a read-only transaction,
  a write in a read-write one committed at once, a schema change as an
  operation DBDelve waits on. `BEGIN` and `COMMIT` are not Spanner statements,
  and Spanner says so. Apply Edits batches its writes into one transaction, and
  each chunk of Import Rows runs as one transaction: all of it applies or none
  of it does.
- **Read-only holds on the server.** Every statement goes in a read-only
  transaction, which refuses a write in Spanner's own words, and a schema
  change is refused before anything is sent.
- **Numbers and `BOOL` are written bare** (`42`, `-1.5`, `TRUE`), since
  GoogleSQL reads a quoted value as a number nowhere. A table keyed by
  `BYTES` stays read-only and says why, and `JSON`, `ARRAY` and `BYTES`
  columns are not editable in the grid.
- **Filters read every column as text** (`CAST(col AS STRING)`), which
  Spanner refuses for `JSON` and `ARRAY` columns.
- **Most DDL asks before it runs.** DBDelve's parser does not read Spanner's
  `STRING(MAX)`, `INTERLEAVE IN PARENT`, `STORING`, statement hints or `THEN
  RETURN`, so it cannot say what such a statement does and asks once.
- **Cancel** ends DBDelve's wait for a read at once. A cancelled schema change
  keeps whatever Spanner had applied of it.
- **The default schema has no name.** Its tables are listed under an empty
  schema and written without one.
- **Not listed:** routines, sequences, change streams and interleaving.
- **Not offered:** Explain, PostgreSQL-dialect databases (refused at connect),
  partitioned DML, stale reads, SSH and SSM tunnels, and proxy settings.
- **`BYTES`** are shown as Spanner sends them, base64. An `ARRAY` or `STRUCT`
  is written out as JSON.

## The emulator

If an existing profile uses a REST address, edit **Endpoint** and enter the
gRPC address. DBDelve keeps the saved address unchanged until you edit it.
The emulator can keep running a query after DBDelve has cancelled it.

## Spanner Omni

For local development, run `docker compose up -d --wait spanner-omni-seed`.
Set **Endpoint** to `grpc://127.0.0.1:59015`, **Project** and **Instance**
to `default`, and **Database** to `dbdelve_dev`.

For another Omni server, use its gRPC address. DBDelve connects to Omni
in plaintext without credentials. Deployments that require TLS or passwords
are unsupported.
