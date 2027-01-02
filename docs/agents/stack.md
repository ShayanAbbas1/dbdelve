# Dependencies

ClickHouse, Databricks, MongoDB, Oracle, Redis, Snowflake and Turso keep connection settings,
URL handling and the SQL or command gates in the app. Each engine module
exports its local `native::Connection` with the corresponding `native-*`
feature enabled and its `remote` connection otherwise. The default features
enable all seven for development. A worker enables `driver-worker` and its
own `native-*` feature only. Keep dependencies used only by a driver optional
under its feature so a core build skips them.

Where the Redis code lives: `src/redis_cmd.rs` splits a buffer into commands
by redis-cli's rules, refuses the session-breaking ones and classifies the
rest; `src/redis_cmd/browse.rs` writes the keys grid's preview, count, filter
and the read a key opens with, and holds the read gate;
`src/redis_cmd/edit.rs` writes the commands an edit becomes and holds the
write gate; `src/db/redis/native.rs` is the driver, its catalog and its rendering of
replies. The editor's command names (`redis_cmd::names`) come from the same
classify tables.

Where the MongoDB code lives: `src/mql.rs` parses and classifies mongosh
statements, formats them and splices a sort into one; `src/mql/browse.rs`
writes the object tab's preview, count and filter and holds the read gate;
`src/db/mongo/native.rs` is the driver, its catalog, its sampled structure and its
rendering of BSON.

**MongoDB's `aws-auth` is the one thing that brings aws-lc-rs in.** The
feature turns on aws-config's `default-https-client`, rustls on aws-lc-rs,
for the SDK's own calls to STS and SSO, and offers no ring spelling of it. So
rustls has two providers compiled in and no longer picks one for a caller that
names none: `ClientConfig::builder()` panics. The MySQL and Redis drivers are
such callers, which is why each `open` calls `tls::install_provider` (ring)
first; everything else here names ring itself. aws-lc-sys is a C build.
aws-config's `credentials-process` and `sso` are on because profiles of those
two kinds are otherwise refused by name; `aws-credential-types`, `aws-runtime`
and `aws-types` are the same copies. The app lists profiles with the parser in `aws-runtime`
and keeps BSON for saved results and query plans. Credential resolution in
`src/db/aws/credentials.rs` is compiled only with `native-mongodb`. The
driver validates its options on connect, so a URL pasted before installation
can still be refused by the driver when opened.

**The tree-sitter runtime, Sequel and JavaScript pins affect correctness.** The grammar
decides where every statement boundary falls, which statements `sql.rs` will
splice an `ORDER BY` into (and `mql.rs` a `.sort()`), and what the gates
accept. A bump changes what DBDelve sends to the server. Treat them like the driver pins.

`tree-sitter-luau` shares that runtime for display only. Register it through
GPUI’s language registry so previews and the dashboard editor share the
same query and theme. Dashboard validation and execution belong to `mlua`.

**`gpui_platform`'s features are load-bearing.** Without `font-kit` the macOS
backend swaps in a no-op text system and renders no text at all, silently.
Without `x11` or `wayland` the Linux backend panics on the first frame.

**`default-features = false` is load-bearing on each crate that has it.**

- `rustls`: its defaults select the `aws-lc-rs` provider; `ring` is what is
  already linked through gpui. Every crate has to agree on one or both get
  built, and `aws-lc-rs` builds C and assembly. TLS is `rustls` rather than
  `native-tls` because `rustls` and `rustls-native-certs` were already in the
  graph: an adapter, not a second TLS stack, and no OpenSSL anywhere.
- `mysql`: `rustls-tls-ring` rather than `rustls-tls` for the same `aws-lc-rs`
  reason, and `minimal-rust` takes flate2's pure-Rust backend over zlib: no C
  for something already solved in the graph.
- `rusqlite`: 0.40's defaults pull in a WASM backend. `bundled` compiles the
  amalgamation rather than linking whatever libsqlite3 the OS shipped;
  `column_metadata` is what makes in-grid editing reachable, since it is the
  only way to learn that a result column is `accounts.id` and not an expression.
- `sqlparser`: its defaults build assembly through `cc` (`psm`) to guard
  against pathological nesting nobody sends from a local buffer.
- `sqlformat`: its defaults colourise a token dump nothing prints.
- `tiberius`: `0.12.3` is its latest release, and its defaults are `native-tls`
  (OpenSSL on Linux) and `winauth`.
  Its `rustls` feature is **tokio-rustls 0.24 on rustls 0.21**, a second rustls
  major version beside the 0.23 everything else shares: pure Rust and still on
  `ring`, so no second crypto library, but a second copy of the TLS stack, and
  one `tls.rs` cannot configure, because tiberius builds its own rustls config.
  It drags `rustls-native-certs` 0.6, `rustls-pemfile` 1 and a second
  `security-framework` in with it. Accepted, because it is the only maintained
  TDS client and its only TLS that is not OpenSSL.

- `arrow-ipc` (in `plugins/protocol`): its `lz4` and `zstd` features are what
  decode a compressed batch, and protocol 1 forbids compression because a
  compressed body's decoded size is not its declared size; left out, one cannot
  decode at all, whatever slips past the check. The arrow crates are pinned to
  the version duckdb already locks, so host and graph share one copy.
- `odbc-api` (in `plugins/odbc` only): its default `prompt` feature pulls in
  winit for a driver's login dialog, which a headless bridge never shows. Raw
  calls go through its `odbc_api::sys` re-export rather than a direct
  `odbc-sys` dependency, so the graph holds the one version odbc-api locks.
- `arboard`: its defaults are image support, which pulls in the `image` crate
  for nothing DBDelve copies. It is there for the copy as HTML alone
  (`views::put_on_clipboard`), since GPUI's clipboard holds no HTML;
  `wayland-data-control` lets it write on Wayland itself, where it otherwise
  goes through XWayland's X11 clipboard. It holds one
  `Clipboard` for the app's life, because on X11 the copy is served from this
  process and stops when the last handle drops. The other route, an HTML field
  on GPUI's `ClipboardString` in every platform crate, would mean vendoring
  `gpui-pre-linux` and `gpui-pre-macos` and re-applying it on each bump.

**unixODBC is compiled into the macOS bridge and nowhere else.** macOS ships no
driver manager, so the bridge takes odbc-api's `vendored-unix-odbc` (unixODBC's
C sources built with `cc`, linked statically: a C compiler is the only build
need, no Homebrew), as a `cfg(target_os = "macos")` dependency, because
odbc-sys's `static` panics in its build script on Windows and Linux links the
system `libodbc.so.2` (`unixodbc-dev` to build). It is LGPL-2.1-or-later,
admitted crate by crate in `deny.toml`. The app itself links no ODBC; only the
bridge process loads a driver manager or a vendor driver.

**Build profiles are deliberate.** `[profile.dev.package."*"] opt-level = 3`
builds dependencies optimized, because GPUI lays out and shapes text on the CPU
every frame; deleting it makes the grid crawl. `[profile.release]` sets
`lto = "thin"` and `codegen-units = 1`.

**`default-features = false` on `ureq` states what its defaults happen to be.**
`rustls` there is rustls *on ring* with `webpki-roots`, both already in the
graph through `mysql`. Named rather than inherited so a release that changes
its defaults cannot bring `aws-lc-rs` in. `gzip` is not optional: every result
partition after the first arrives compressed. Snowflake publishes no Rust
driver and the community ones are tokio futures, which is why this is an HTTP
client and not a driver. ClickHouse uses the same `ureq`, with DBDelve's own
connector chain (TCP, the `Watched` transport that checks Cancel and an idle
bound between ticks, then TLS) in `src/db/clickhouse/http.rs`, and `memchr`
for finding a late exception's marker across reads.

**Do not put tokio on GPUI's executor.** GPUI's executor is `async-task` with no
reactor (Grand Central Dispatch on macOS). A tokio future on
`cx.background_executor().spawn(...)` _panics_ the moment it touches a socket or
timer. Database work uses blocking drivers, which own their runtimes
internally, each call on `blocking`'s capped pool for the background executor
to await (`workspace::spawn_blocking`), never on the executor's own threads; a
Cancel on a thread of its own (`workspace::spawn_cancel`), or, where the OS
will not start one, on a long-lived reserve thread the first Cancel starts,
so it does not wait on the pool the statements it stops may be filling.
`rusqlite` is blocking by construction and has no runtime at all.

`tokio` is a direct dependency for three drivers, and the same rule is why it
is safe. tiberius is async with no runtime of its own, and tokio-postgres is
used directly rather than through the blocking `postgres` crate, whose
`simple_query` collects every row before returning one and so cannot stop
keeping rows at the row limit. Each `mssql::Connection` and
`postgres::Connection` owns a tokio current-thread runtime and every call into
the driver is a `runtime.block_on(...)` on the background thread the query was
already spawned onto, bar Postgres's cancel, which builds a throwaway runtime
on a thread of its own. The runtime lives behind the connection mutex and
nothing that leaves `src/db/mssql.rs` or `src/db/postgres.rs` is a future.
MongoDB's driver brings its own: `mongo/native.rs` builds a one-worker multi-thread
runtime per connection, the driver's tasks run on that worker, and DBDelve
blocks on it the same way.

`tokio-rustls` in the tree is not a breach of that rule, and the rule is why:
the TLS handshake is a future belonging to the connection, so it runs inside the
runtime the blocking client already owns, on the same thread as the connect it
is part of. The same holds for tiberius's tokio-rustls 0.24, inside the runtime
`mssql.rs` owns. Nothing tokio-shaped reaches GPUI's executor. Adding a tokio
future anywhere DBDelve spawns one still panics.

`rmcp` (`=3.7.0`; `server` and `transport-io` only, no `macros`) is
the MCP server of the `dbdelve mcp` shim process and of nothing else. That
process owns a current-thread tokio runtime of its own and is the one place
that names `rmcp`, in `src/agent/shim.rs`. The window never
sees MCP framing: it speaks the newline-delimited frames of
`src/agent/wire.rs` over Unix sockets or Windows named pipes, one connection per call. What would
overturn `rmcp`: losing a long-held `tools/call`, losing the per-request
cancel, or pulling in `aws-lc-rs`.


**`deny.toml` is checked by `.github/workflows/deny.yml`** on any change to the
manifests: bans, licenses and sources. Its license list is the permissive
licenses the graph holds; copyleft is admitted per crate in `exceptions`, never
added to `allow`.

## oracledb is vendored

`oracledb` (Oracle's own pure-Rust driver, no Instant Client) is vendored in
`vendor/oracledb` through `[patch.crates-io]`, pinned exactly to a beta
(`26.0.0-beta.6`); its errors and API change between betas, so it is not bumped
unasked. The changes, each marked `dbdelve patch`, re-applied by hand on a bump:

- Its `rustls` dependency takes `ring` with default features off. Left alone
  the manifest selects `aws-lc-rs`, which builds C and assembly beside the
  `ring` every other crate here shares; `transport.rs`'s fallback provider is
  `ring`'s too. Check that `cargo tree -i aws-lc-rs` shows no path through
  `oracledb`. Other dependencies can bring it in.
- Login with the 10G password verifier (`0x939`), which accounts keep when
  their password was last set on an old server; upstream refuses it. It adds the
  `des` dependency, because the verifier is DES. Only the PBKDF2 exchange is
  written: a server without it predates 12.1, which the driver refuses at
  connect. Oracle 23ai, the dev database, dropped these verifiers, so the live
  test needs an older server (`docs/agents/dev-databases.md`).
- `Connection::interrupt_handle()` and `InterruptHandle::interrupt()`: the crate
  has no way to stop a call from another thread. Plain TCP uses urgent data
  when the listener negotiated it, otherwise an in-band interrupt marker.
  A server executing PL/SQL can defer that marker until the next statement.
  Retire the session after two seconds without an acknowledgement, or when
  a normal reply beats the break. Over TLS a second writer would corrupt
  the record layer, so the socket is shut down immediately.
- A redirect without a DATA reply and a truncated cancellation marker return
  errors. The cancellation path reads the type before the marker decoder runs,
  so it checks the length itself and closes the session if recovery fails.
- The connection deadline covers redirects, the TLS handshake and authentication
  per address. DNS resolution uses the platform resolver. A TCPS redirect must
  keep TCPS. Cleanup retains its timeout through rollback and logoff.
- Token scanning uses UTF-8 byte offsets. JSON field separators survive SQL comments,
  incomplete UTF-16 values are rejected and a qualified name cannot end in a period.

The driver is blocking, so it runs on `workspace::spawn_blocking` like `mysql`
and `rusqlite`; there is no tokio runtime for it.
