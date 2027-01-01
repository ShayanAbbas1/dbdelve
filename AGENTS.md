# AGENTS.md

DBDelve is a native database client in Rust on GPUI for macOS, Linux and Windows,
speaking Postgres, MySQL, MariaDB, SQLite, DuckDB, Snowflake, SQL Server, Oracle,
MongoDB, Redis, Databricks and ClickHouse, and, through a bundled ODBC bridge,
anything an ODBC driver reaches.

The split everything below leans on is _whose SQL it is_. An editor buffer is
the user's and is never touched uninvited; a browsing surface (an object tab's
preview) runs SQL DBDelve generates, regenerated from visible controls and
inspectable, never spliced into anyone's buffer.

**Read this file before doing anything.** It is the source of truth for how
DBDelve is built and why. Each area's detail lives in `docs/agents/`; the
[Reference](#reference) list at the end says which file a task needs.

## Hard rules

Violating one of these is a bug regardless of the benefit. If a task seems to
require it, stop and raise it instead.

1. **Never rewrite SQL behind the user's back.** A user's own statement runs as
   typed: no silent `LIMIT` injection, no column projection, no reformatting
   on execute. A client that silently alters statements cannot be trusted with
   the statements that matter. The row limit bounds a result by keeping only
   that many rows as they arrive, never by changing the statement, and the UI
   says when a result was capped. A `LIMIT` is written only into
   DBDelve-generated preview queries.

   DBDelve _does_ write SQL when the user asks it to, and only then; outside
   Row mode, always where the user can read it before it runs: on a view the
   server sorts, a header sort
   splices its `ORDER BY` into the buffer (one sorted in memory reorders its
   rows and writes nothing); grid edits on a query tab are appended to the buffer
   (`sql::appended_statement`) only where the target does not review them
   (`Target::reviews_query_apply`), which includes MongoDB: its object-tab apply
   is verified, but a query tab's batch goes to the buffer and runs as typed,
   unverified; elsewhere, and always on an
   object tab, which has no buffer, they are shown in a review dialog: on a
   query tab of an engine whose rows are named by every value, or of a plugin,
   whose writes must run behind their guard, and on one of an SQL engine whose
   apply is verified, which a copy in the buffer would run without; Import
   Rows shows every statement before any runs; Explain prefixes a copy, never
   the buffer; transaction control (Toggle Auto-commit, Commit, Roll Back)
   appends its `BEGIN`, `COMMIT` and `ROLLBACK` to the buffer and runs them
   from there, which is why auto-commit is a switch over statements the user
   can read rather than a `BEGIN` on the wire they cannot; Format Query
   rewrites on command only, at the token level (`sqlformat`, or
   `mql::format` on MongoDB), never an AST round-trip, which drops every
   comment the user wrote. Row mode is the one exception: on a
   relation tab whose view the user has put in Row mode, a row's `UPDATE` is
   sent when the user leaves the row, presses Save, or takes an action that
   saves it first, with no buffer and no dialog, and nothing else sends it (a
   read after a send never sends another row). That send is the user's own
   act; it still passes `sql::is_generated_write_on` and the connection-mode
   check as it is sent, is written to the query history, and the last one is
   shown in the status line. Classic, the default, and Draft send nothing
   unread.

   It never writes `DROP` or `TRUNCATE` into a buffer or onto the wire. It
   writes `DELETE` only as the explicit deletion of one named row, by primary
   key (on a table with no primary key, by all of the row's values as read, a
   NULL as `IS NULL`, and only when exactly one row matches), shown before it
   runs (`sql::delete_row`),
   or as one `DELETE` per row the user marked in a reviewed draft or selected
   for a reviewed Delete row, each naming that row's key. The explorer's Copy
   DROP and Copy TRUNCATE put text on the clipboard and
   nothing else. It never writes into a statement it cannot parse whole: `sql::with_order_by` refuses rather
   than guessing at a clause boundary, because a corrupted statement is worse
   than an unsorted grid.

2. **Generated SQL passes a whitelist gate, and there is one per path.**
   `sql::is_generated_write_on` is the single gate every statement the grid
   writes passes first; `sql::is_generated_select` guards the filter bar, the
   one place user text is spliced into DBDelve's statement. Both dispatch on the
   engine, to SQL's own gate or to MongoDB's (`mql::`) and Redis's
   (`redis_cmd::`). Do not add a path that bypasses them.

   **A gate verifies the parse tree, never the generator's word.** A gate that
   trusts its caller is a comment; the check lives in the gate rather than the
   generator precisely so the two can disagree.

   A cell is editable only when DBDelve can name its row by primary key; when
   it cannot, the grid stays read-only and says why, and never guesses at a
   predicate. The one exception is a table with no enforced primary key, on Postgres,
   MySQL, MariaDB, SQLite, DuckDB, SQL Server, Databricks and ClickHouse: a row is named by
   all of its values as read, a NULL as `IS NULL`, and a write runs only when
   exactly one row matches (on the six, the re-read and the count inside the
   apply's transaction; on ClickHouse, an exactly-one-row `COUNT(*)` with the
   identical predicate before each write; on Databricks, a scalar count
   of the identical predicate inside each Delta write and exactly one
   affected row confirmed before continuing). A column that cannot be matched by
   equality leaves the grid read-only and says why; it is never left out of the
   `WHERE`, and no unique key, rowid or subset of the columns stands in for the
   rest. **Multi-row deletion by predicate is not admitted.**
   A reviewed draft may carry one `DELETE` per marked row, and a reviewed
   Delete row one per selected row (written as a draft's marks are), each
   naming its own key and table, checked against the parse tree
   (`sql::draft_deletes_match`) and counted against the marks or the
   selection, inside the `BEGIN`/`COMMIT` multi-row edits use (MongoDB has no
   transaction: its draft runs one statement at a time, in order, and stops at
   the first failure), never one predicate covering several.

3. **No environment-specific behaviour.** No vendor binary names in error
   strings, no assumption that a loopback host means plaintext, no hardcoded
   ports or hostnames. DBDelve is a generic client. The one named host is
   OpenStreetMap's tile server, for the street map under spatial values: opt-in
   (`MapTiles`), asked only after the user allows it, for tiles and nothing
   else (`docs/agents/ui.md`, "The map").

4. **Driver types do not reach the UI layer.** The grid receives rendered
   strings and type tags, never a `postgres::Row`, a `mysql::Value`, a
   `rusqlite::ValueRef`, a `tiberius::ColumnData`, an OID, a storage class, an
   epoch count off Snowflake's wire or an Arrow array off a plugin's pipe.
   Engine dispatch is a closed enum inside `src/db/` and stops there: no trait,
   and no in-process plugin surface (no dynamic libraries, no trait objects).
   One arm, `Connection::External`, drives an out-of-process plugin over its
   stdin and stdout (`docs/agents/plugins.md`), and its SQL is spelled by a
   built-in `EngineSpec`, the dialect the profile speaks, never by the plugin.
   The first-party drivers in release packages retain their native enum arms
   and capabilities. Seven can run in signed child processes. Their private
   transport is documented in `docs/agents/native-drivers.md`.
   A UI that knows which engine it is talking to grows an engine-shaped special
   case in every view, and those are the special cases nobody ever removes. An
   enum rather than a trait for the same reason in miniature: an arm per engine
   the compiler makes every match enumerate, instead of an open extension
   point.

   What crosses out is `db::Engine` (`src/db/mod.rs`), the data that describes
   it, `EngineSpec` and its strategy types (`src/db/spec.rs`), and `db::Target`
   (`src/db/target.rs`), the engine paired with the driver that carries it,
   because DBDelve writes SQL and has to spell it the way the server will read
   it. None holds a connection or a driver type. Views and workspace code _ask_
   them, through their methods, and never match on them: spelling is asked of
   `Engine`, and abilities (editing, inserting, importing, switching database,
   picking a schema, Copy DDL) of `Target`, never of `Engine`, because a plugin
   target has only the abilities proven through a real driver, whatever its
   dialect could do. Where a question
   is missing, add a method rather than a `match` at the caller. `sql.rs`,
   `filter.rs` and `explorer.rs` branch on `Engine::syntax()` and read the
   engine's `EngineSpec`; they never name an engine. The only places above
   `src/db/` that name an engine or a driver are the code that builds or
   persists a `ConnectionConfig`, the importers, and the few file-opening and
   `PG*` connect paths.

5. **Blank passwords are valid.** Never warn about them. Usernames containing `@`
   must work. Both are required by cloud IAM auth and both are commonly broken.

6. **An `sslmode` is never quietly weakened.** A connection either gets what it
   asked for or fails saying which certificate check failed. This is a rule
   because the failure is silent by construction: the driver's default is
   `prefer`, and `prefer` with a connector that cannot do TLS hands back a
   plaintext socket without even sending an SSLRequest, a cleartext password
   under a UI reporting success. If a mode cannot be honoured, refuse it by
   name; `tls::SslMode::parse` does that for `allow`, which libpq defines in an
   order the driver cannot express.

## Connection modes

Every profile has a `sql::Mode`: Read-only, Read-write (what a profile written
before modes existed reads as) or Full. Every statement executed goes through
`sql::classify` (in `Workspace::execute_and_then`), which parses with
`sqlparser` into a `Verdict` (the lowest mode that may run it, plus any
`Destructive` kinds), and `sql::gate`, which decides whether to run it, ask for
an upgrade, or ask for confirmation. Which engines hold Read-only on the
server, and how `IF` conditions and `CycleMode` are read, are in
`docs/agents/gates.md`.

- **`Mode`'s variant order is load-bearing.** `Ord` derives from it and the
  whole check is `required <= allowed`.
- **`sqlparser` here, tree-sitter everywhere else.** tree-sitter is
  error-tolerant and finds statement boundaries in a half-typed buffer; the
  mode check needs a typed statement and would rather refuse than guess.
  tree-sitter-sequel recovers `GRANT SELECT ON t TO u` as a `select`, and a gate
  that reads a `GRANT` as a read is worse than none.
- **Anything it cannot read is `Destructive::Unreadable`** and runs once on
  confirmation, before any mode comparison: every typo lands there, and asking
  for Full to get a syntax error back would teach people to live in Full.
  The exception is Read-only on an engine where `Engine::holds_read_only` is
  false: nothing on the server would stop it writing, so the verdict carries
  Read-write and the gate asks for that instead. The run-once prompt's box
  turns on an app-wide setting (`Settings::run_unreadable`, read through
  `sql::gate_own_run`) that runs the user's own unreadable statements unasked.
  It skips that prompt and never an upgrade, so Read-only keeps meaning it; it
  never joins a profile's silenced list; and only a run the user just asked
  for (`Workspace::execute_own`: Run, its queue, Explain) consults it.
  Previews, edits and refreshes go through `execute_and_then` and keep
  asking, so a missed refresh stays the worst it can do. In Read-only the
  server's hold is then all that stops such a statement writing, so the opt-in
  applies there only once that hold is known to have landed
  (`session::skips_run_once`, `Profile::held`); until then, or after it
  failed, the prompt shows.
- Unknown statements and `ALTER` operations other than `ADD COLUMN` need Full.
  Keep it that strict.
- **`IF`/`ELSEIF` conditions are classified, not treated as unreadable.** Every
  branch and every condition counts, since the server picks which runs
  (`condition_verdict`); a function call or anything else it does not
  recognise still needs Full.
- A new connection starts Read-only (`connection_form::starting_mode`); a
  duplicate keeps the mode of the one it copies. The connection form offers
  the mode only while creating: editing never changes one.
- `Workspace::set_mode` is the only place a mode changes; it also pushes the
  mode into every open grid, which caches it.
- `Connection::set_read_only` holds a Read-only session to reads on the server
  where the engine has such a setting. It is a backstop, not the boundary:
  `sql::gate` is. A write-less role is the only real privilege boundary.

## Stack

`Cargo.toml` is the dependency list, and its comments say why each one that
is not obvious is there.

**Pins are exact and the lockfile is committed. Do not bump without being asked.**
gpui is pre-1.0 and breaks on minor bumps. It is `gpui-pre` because the `gpui`
crate is a one-off snapshot nobody republishes, and gpui-component depends on
`gpui-pre` under the name `gpui`, so taking it keeps one copy of the framework
in the graph.

- **The three tree-sitter pins are correctness, not formatting.** The grammar
  decides where every statement boundary falls, what `sql.rs` will splice an
  `ORDER BY` into (and `mql.rs` a `.sort()`), and what the gates accept. A bump
  changes what DBDelve sends to the server. Treat them like the driver pins.
- **gpui and gpui-component are vendored** under `vendor/` through
  `[patch.crates-io]`: five crates, for the backdrop blur and for a renderer
  blend-factor fix that keeps glass from going grey. A sixth, `oracledb`, is
  vendored for its own reasons (`docs/agents/stack.md`). `Cargo.toml` says which
  patch each crate carries and when it can be dropped. Every change there is
  marked `dbdelve patch` and re-applied by hand on a bump, so anything that can
  live in DBDelve's own code goes there instead.
- **Feature flags are load-bearing.** Without `gpui_platform`'s `font-kit` the
  macOS backend renders no text at all, silently; without `x11` or `wayland`
  the Linux backend panics on the first frame. `default-features = false` is
  load-bearing on each crate that has it, mostly to keep `aws-lc-rs` and C
  builds out of the graph.
- **Build profiles are deliberate.** Dependencies are optimized even in dev,
  because GPUI lays out and shapes text on the CPU every frame; deleting that
  makes the grid crawl.
- **Do not put tokio on GPUI's executor.** GPUI's executor is `async-task` with
  no reactor. A tokio future on `cx.background_executor().spawn(...)` _panics_
  the moment it touches a socket or timer. Database work uses blocking calls,
  each on `blocking`'s capped pool for the executor to await
  (`workspace::spawn_blocking`), never on the executor's own threads: there is
  one per core, and statements queued on one session's lock would fill them,
  every other engine's work stalled behind. A Cancel gets a thread of its own
  (`workspace::spawn_cancel`), so it never queues behind the statements it
  stops. A driver that is async (Postgres, SQL Server,
  MongoDB) owns a tokio runtime per connection, and DBDelve blocks on it from
  that thread. Nothing that leaves `src/db/` is a future.

## Build, run and check

```sh
docker compose up -d
cargo run
```

Linux needs the system packages listed in `README.md` first. **Plain `cargo
run` is the release variant**: with `DBDELVE_VARIANT` unset it reads and
writes the installed app's profiles and keychain passwords. Run
`DBDELVE_VARIANT=dev cargo run` to share the dev bundle's instead. For plugin
work (the ODBC tile) run `dev/plugins.sh && DBDELVE_VARIANT=dev cargo run`: the
script stages the bridge where `cargo run` discovers it. The
development databases accept:

```text
postgresql://dbdelve:dbdelve@127.0.0.1:55432/dbdelve_dev
mysql://dbdelve:dbdelve@127.0.0.1:53306/dbdelve_dev
mariadb://dbdelve:dbdelve@127.0.0.1:53307/dbdelve_dev
mssql://dbdelve:DBDelve_dev1@127.0.0.1:51433/dbdelve_dev
oracle://dbdelve:dbdelve@127.0.0.1:51521/FREEPDB1?sslmode=disable
redis://dbdelve:dbdelve@127.0.0.1:56379/0
mongodb://dbdelve:dbdelve@127.0.0.1:57017/dbdelve_dev
clickhouse://dbdelve:dbdelve@127.0.0.1:58123/dbdelve_dev?sslmode=disable
```

What a change should pass locally:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                      # unit tests; no database needed
```

The `live_` tests are `#[ignore]`d and read their connection settings from the
environment. The `linux` job in `.github/workflows/ci.yml` is the recipe for
running them: the values for the dev databases, and the exact test runs (CI
uses nextest, `cargo test -- --include-ignored` runs the same tests), which
split off the timing tests and the vendored renderer's tests.

`src/workspace/e2e.rs` launches the app headless and drives it through the
real keymap and focus path, so a change to keyboard or focus behaviour adds a
test there. Its gotchas are in `docs/agents/session.md`.

## Platforms

Paths per platform and the rest of storage are in `docs/agents/session.md`.

- **Storage** is decided in `store.rs`. A `profiles.toml` that will not load is
  moved aside to `profiles.toml.broken` before anything can save over it. A
  profile on an engine this build cannot read is kept whole as its TOML table
  (`store::UnavailableProfile`), written back in its place, listed greyed, and
  can only be removed; a file with none decodes and saves exactly as before.
- **Passwords** go through `keyring`, never into `profiles.toml`.
- **Keybindings** are spelled `secondary-`, which GPUI reads as Cmd on macOS and
  Ctrl elsewhere. Never `cmd-`: on Linux that is Super, which the window manager
  takes first.
- **The dev and release apps share nothing on disk** when the dev one runs
  as `DBDELVE_VARIANT=dev`, which the bundle sets for itself.
  `store::variant_name` moves the support directory and the keychain service
  together, and a variant it rejects is an error, never a fall back to the
  release name.

## GPUI hazards

Hard-won and easy to rediscover. The ones only animation work reaches are in
`docs/agents/ui.md`.

- **A repeating `with_animation` element requests a redraw every display frame
  while mounted.** One spinner has been measured pinning a window at 120Hz and
  36% CPU. The remedy is a single shared throttled clock with per-view leases,
  reaping stale leases and parking when the list empties. **DBDelve does not have
  one**: anything else that moves needs raising first, and a second repeating
  animation means building that clock and moving both onto it. What moves
  today is listed in `docs/agents/ui.md`.
- **A window with nothing focused has no dispatch path, so every keybinding is
  dead.** A keystroke reaches a handler only along the focused element's path to
  the root. Unmount whatever had focus (close a modal, switch to a surface with
  no focusable element) and the app stops responding to the keyboard until
  something is clicked. Anything that takes focus away must hand it back;
  `Workspace::close_palette` is the worked example, and `Focus::Window` is the
  floor under it for surfaces that have nothing to type into.
- **A binding with no context predicate wins over a scoped one.**
  `Keymap::binding_enabled` scores an unscoped binding at `contexts.len()`, the
  maximum, while `Some("Foo")` scores at the depth of that node, and the deepest
  match takes the keystroke. So a library binding scoped to an inner element
  beats the container's, which is why the palette's arrows are bound against
  `Palette > Input`: a descendant predicate matches at the leaf, the only depth
  that takes them back from gpui-component's input. Ties are broken by
  registration order, and DBDelve's `cx.bind_keys` runs after
  `gpui_component::init`.

## Conventions

- **Comments explain why, never what.** Code should carry its own meaning. Add a
  comment when the code cannot convey a decision that is non-obvious from
  reading it.
- **No speculative abstraction.** No trait with one implementation, no factory
  for one product, no config for a value that never changes. Do not build ahead
  of what has been asked for.
- **Deletion over addition.** The shortest change that fully solves the problem
  wins, once the problem is actually understood.
- A `ponytail:` comment marks a deliberate simplification and names its ceiling
  and upgrade path. Leave one where a shortcut is a decision, not an oversight.
- Non-trivial logic leaves one runnable check behind: the smallest test that
  fails if the logic breaks. No fixture scaffolding.
- Match surrounding code's naming, density and idiom.
- **Log through `tracing`, never `eprintln!`**, and only what the module doc of
  `src/logging.rs` allows: no query text, rows, secrets or connection strings
  at any level, and no host, user or database names or server error text
  below debug. A user attaches this log to a public issue.
- Commit messages and PR titles are `type(scope): summary`; the types and
  scopes are listed in `CONTRIBUTING.md`.
- **This file holds what every task needs; `docs/agents/` holds the rest.** A
  rule or gotcha only one area's work reaches goes in that area's file. Record
  a decision and its reason, not its history, and not a list a grep would give.

## UI translations

- Put new UI messages in `locales/en.json` under stable, namespaced keys.
  Look them up with `crate::i18n::t` or `crate::i18n::tf` at display time.
  Use whole sentences with named placeholders. Keep action IDs, stored values,
  SQL, user data, server errors and logs independent of display language.
- Preserve community translations. Missing entries fall back to English.
  Run `python3 dev/i18n.py` after UI changes. See [TRANSLATING.md](TRANSLATING.md).

## Reference

Read the file a task touches before changing that area:

- `docs/agents/gates.md`: **generated SQL**, the **row limit** and **connection
  modes**: what each gate admits, on every engine, how each engine stops a
  capped read, and how each holds Read-only.
- `docs/agents/engines.md`: **engine-specific** behaviour: how one engine spells
  SQL, filters, pages, brackets transactions, cancels, renders values or reads
  its catalog, and the decisions behind each.
- `docs/agents/session.md`: **projects, the palette, the connection form, tabs
  and running statements**: sessions, queues, sorting, persisted buffers and
  grid snapshots, storage paths, the welcome surface, and completion.
- `docs/agents/ui.md`: **building UI**: which gpui-component pieces to use, the
  titlebar and system appearance, the animation hazards, and everything that
  animates today.
- `docs/agents/stack.md`: **dependencies**: why each `default-features = false`,
  how the tokio-based drivers stay off GPUI's executor, and where the MongoDB
  and Redis code lives.
- `docs/agents/ssh-tunnels.md`: **SSH tunnels, SSM, proxies, Kubernetes and
  Cloud SQL**: the system-`ssh` forward, its readiness check, watchdog and TLS
  naming, the ODBC string rewrite, the SSM and SOCKS5/HTTP proxy forwards, and
  the `kubectl` and `cloud-sql-proxy` children.
- `docs/agents/dev-databases.md`: **dev databases** beyond the URLs above:
  SQLite and DuckDB seeds, Snowflake's mock and live tests, Db2 and psqlODBC
  through the bridge, moving ports, and telling a half-seeded container from a
  good one.
- `docs/agents/plugins.md`: **plugins and the ODBC bridge**: the protocol,
  the manifest and discovery, stop vs drain, cancel and resets, the bridge's
  ODBC decisions, and what a plugin connection may not do.
- `docs/agents/shipping.md`: **bundling and releasing**: `dev/bundle.sh`, the
  dev and release variants, signing and the Keychain, where the ODBC bridge
  lands in each artifact, and cutting a release.
