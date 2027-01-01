# First-party driver boundary

An engine keeps its native connection configuration, SQL rules, edit policies
and capability checks across installations. The profile format never records
an executable path. Ask `Target::driver_id` whether the target needs a download.
A plugin can speak the same dialect without using that driver.

The default development build links every native driver. Release packaging
uses `--no-default-features --features desktop`. The desktop feature keeps
DuckDB and its file readers out of the workers. The seven optional engines have named
`Connection` variants. Each engine module re-exports its local implementation
or a typed client in `src/db/remote/methods.rs`. A worker build selects
`driver-worker` and a single `native-*` feature. See
[shipping](shipping.md#first-party-driver-releases) for building and signing.
Keep URL handling, static capabilities and interpretation of saved results in
the host, so users can inspect saved work before installing a driver.

## Protocol 1

The host verifies the installed artifact before launch. The worker answers
`--driver-check` with its ID. Only `--driver-stdio` accepts calls. The
credentials needed at login travel on stdin. The host retains the SSM
watchdog, with a liveness check for each dial. An EOF ends the session.
There is no automatic replay of queries, including interrupted writes.

Every frame starts with a little-endian payload length (u32), request ID
(u64) and kind (u8). The payload is limited to 256 MiB. A call carries a
MessagePack tuple of session ID, method name, fetch options and arguments.
The session starts at zero. Side sessions receive the request ID that
created them. Each belongs to the same process and closes when its last
host handle goes away.

A terminal reply carries the typed method result or a database error.
Large replies may be split across continuation frames. Streaming results
send column metadata, batches of packed rows and a row-limit signal.
Drivers that need to derive columns or cell tags from the complete result
can transfer those rows in separate batches before returning metadata.
Each batch starts with a u32 row count (1–512). Each row has a u32 cell
count, u32 end offsets and the UTF-8 bytes. Integers are little-endian.
The high bit marks a null cell with no bytes. The remaining bits count
bytes from the start of this row. Optional MessagePack cell tags follow
the final row.
The host validates them before constructing a row. Each request can have four bulk
frames in flight. The host returns two credits after consuming two frames.
The worker waits for credits before acquiring stdout, so a paused export
cannot stall another tab. Continuations split payloads at 1 MiB, including
single rows wider than a batch. Control and terminal frames need no credit.

Redis and Turso serialize operations on each session. The other engines
retain their own concurrency rules. Cancellation addresses in-flight IDs.
A separate reader must remain available while the driver blocks on I/O.
The interrupt reply reports the driver's cancellation result. The original
call still has to return its own terminal reply.

Keep the method names, argument order, serialized fields and frame kinds
compatible across application releases. For an incompatible change use a
new protocol directory with an explicit migration path. Exercise both the linked and remote implementation
when changing connection semantics. The Python smoke test bypasses the UI
and runs against real worker binaries. The installer tests separately cover
the signature, digest, staged activation and failed replacement.


## Release and activation

The host fetches a signed record and compressed executable from its own
GitHub release tag. A new release signs the target app version into every
record, even if the executable is identical. The installer verifies cached
bytes against the new digest before deciding whether a download is needed.

An in-app upgrade writes the new records to `pending.json` under each
driver lock. Only a process running the signed target version can select
that record. The existing `active.json` remains usable if the app installer
fails. On startup, background reconciliation promotes matching records and
cleans retired executables when their session locks permit. External upgrades
can reuse compatible installed drivers while they fetch this release's
records. Removal clears both slots. Drivers supplied by the OS for ODBC
remain outside this mechanism.

## Remote files

The Turso worker also serves SQLite and Turso files over an authenticated SSH
session. The remote command is fixed. The host sends `open_file` with the engine
ID, absolute path, statement timeout and read-only flag. This creates a session
in the same way as `open_turso`. The new `apply_verified` method takes the
reviewed steps and runs all reads, writes and the commit in the worker.
Losing the reply leaves the outcome unknown. A remote Turso process is shared
by exact SSH destination and path so independent sessions share the file lock.
Never canonicalize that path on the client.

Run `python3 dev/test-native-drivers.py target/debug/dbdelve` after building
the Turso worker. To exercise the desktop SSH client, seed two disposable
databases with `dev/sqlite/001-dbdelve-demo.sql` on the host. Set
`dbdelve_SSH_FILE_HOST`, `dbdelve_SSH_SQLITE_PATH` and `dbdelve_SSH_TURSO_PATH`
and run `cargo test live_ssh_files -- --ignored`. This test writes to both files.
