# Contributing to DBDelve

Thanks for looking at this. Here's how to get set up and what to check before sending a PR.

## Before a big change

Small fixes, obvious bugs, docs — just open a PR. For anything bigger (a new
database engine, a large feature, a change to how connections, editing or
completion work), open an issue first so we can agree on the approach before
you put the work in. `AGENTS.md` at the repository root has hard rules on
several of these (SQL rewriting, the write gate, engine dispatch); read it
before proposing a change that touches them.

## Dev setup

You need the Rust toolchain (stable; the crate is on edition 2024) and,
on Linux, the same build dependencies CI installs:

```sh
sudo apt install build-essential pkg-config cmake libfontconfig-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libdbus-1-dev
```

On Windows you need the MSVC toolchain and the Windows SDK (they compile the
bundled SQLite and GPUI's shaders). On macOS, Apple Silicon and macOS 12 or
later is what's built and tested. You need the full Xcode app, not just the
command line tools: GPUI compiles its Metal shaders at build time with the
`metal` compiler, which the command line tools don't ship. Xcode 26 and later
download that compiler separately, so after installing Xcode run:

```sh
sudo xcode-select -s /Applications/Xcode.app
xcodebuild -downloadComponent MetalToolchain
```

Build and run:

```sh
cargo build
docker compose up -d
cargo run
```

To see the ODBC tile, stage the bridge first with `dev/plugins.sh` (`--release` for the
release profile, `--echo` to add the test plugin). On Linux the bridge links the
system unixODBC, so building it needs `sudo apt install unixodbc-dev`.

`docker compose up -d` starts the Postgres, MySQL, MariaDB, SQL Server, Oracle, MongoDB, Redis and ClickHouse dev databases (see
`compose.yaml`). It also starts two SSH bastions for testing tunnels;
`dev/ssh/setup.sh` generates a key and an `ssh_config` for them into
`dev/ssh/.generated/` (gitignored). `compose.yaml` pins the project name to
`dbdelve`, so `docker compose up` from a git worktree recreates the main
checkout's stack with the `./dev` mounts and the bastion key taken from that
worktree; after removing the worktree, run `docker compose up -d --wait` and
`dev/ssh/setup.sh` from the main checkout again. With nothing configured, DBDelve opens the
connection form; the repository-owned databases accept:

```text
postgresql://dbdelve:dbdelve@127.0.0.1:55432/dbdelve_dev
mysql://dbdelve:dbdelve@127.0.0.1:53306/dbdelve_dev
mariadb://dbdelve:dbdelve@127.0.0.1:53307/dbdelve_dev
mongodb://dbdelve:dbdelve@127.0.0.1:57017/dbdelve_dev
redis://dbdelve:dbdelve@127.0.0.1:56379/0
clickhouse://dbdelve:dbdelve@127.0.0.1:58123/dbdelve_dev?sslmode=disable
oracle://dbdelve:dbdelve@127.0.0.1:51521/FREEPDB1?sslmode=disable
```

The MongoDB service is `mongo` in `compose.yaml`, on port 57017; its seed is
`dev/mongo/init/001-dbdelve-demo.js`, which `mongod` runs only on an empty data
volume. After editing it, `docker compose down -v` to apply it.

The Redis service is `redis` in `compose.yaml` (the `redis:8` image, which ships
JSON and Search), on port 56379, moved with `DBDELVE_REDIS_PORT`. Its ACL user
and seed are in `dev/redis/`; nothing is persisted, so every start seeds afresh
and the healthcheck passes only once the seed finished.

The ClickHouse service is `clickhouse` in `compose.yaml` (the `clickhouse-server:26.8`
image built from `dev/clickhouse/`), on port 58123, moved with `DBDELVE_CLICKHOUSE_PORT`.
The seed in `dev/clickhouse/init/` is baked into the image and runs only on an empty data
volume, ending with `type_gallery`, whose rows the healthcheck counts. Its HTTP bodies
recorded for the unit tests are in `dev/clickhouse/fixtures/`.

SQLite has no server to start — build the file once and point the form at its
absolute path:

```sh
sqlite3 dev/dbdelve_dev.db < dev/sqlite/001-dbdelve-demo.sql
```

DuckDB is the same: build the file once and give the form its absolute path.
The `duckdb` CLI comes from `brew install duckdb` or [duckdb.org](https://duckdb.org/install).
The seed expects a fresh file, so remove the old one first:

```sh
rm -f dev/dbdelve_dev.duckdb && duckdb dev/dbdelve_dev.duckdb < dev/duckdb/001-dbdelve-demo.sql
```

## Running tests

Plain unit tests run with no setup:

```sh
cargo test
```

Most of the engine code is exercised by database-backed tests named
`live_*`, marked `#[ignore]` so a checkout with no databases running still
passes. To run those too, bring the containers up, seed SQLite, and point the
tests at all of them, exactly as CI does it (`.github/workflows/ci.yml`):

```sh
docker compose up -d --wait
sqlite3 dev/dbdelve_dev.db < dev/sqlite/001-dbdelve-demo.sql

export PGHOST=127.0.0.1
export PGPORT=55432
export PGDATABASE=dbdelve_dev
export PGUSER=dbdelve
export PGPASSWORD=dbdelve
export dbdelve_MYSQL_URL=mysql://dbdelve:dbdelve@127.0.0.1:53306/dbdelve_dev
export dbdelve_MARIADB_URL=mariadb://dbdelve:dbdelve@127.0.0.1:53307/dbdelve_dev
export dbdelve_MONGO_URL=mongodb://dbdelve:dbdelve@127.0.0.1:57017/dbdelve_dev
export dbdelve_REDIS_URL=redis://dbdelve:dbdelve@127.0.0.1:56379/0
export dbdelve_CLICKHOUSE_URL='clickhouse://dbdelve:dbdelve@127.0.0.1:58123/dbdelve_dev?sslmode=disable'
export dbdelve_ORACLE_URL='oracle://dbdelve:dbdelve@127.0.0.1:51521/FREEPDB1?sslmode=disable'
export dbdelve_SQLITE_PATH=$(pwd)/dev/dbdelve_dev.db

cargo test -- --include-ignored
```

A MySQL or MariaDB container reporting healthy does not mean its seed applied —
`mysqladmin ping` doesn't check that. If the live tests fail oddly, check
`live_the_development_database_is_fully_seeded` first rather than assuming
your change broke something.

The MongoDB live tests are in `src/db/mongo.rs` and read `dbdelve_MONGO_URL`;
run them alone with:

```sh
cargo test db::mongo -- --include-ignored
```

The Redis live tests are in `src/db/redis.rs` and read `dbdelve_REDIS_URL`;
run them alone with `cargo test db::redis -- --include-ignored`.

The SSH tunnel's own tests (`live_ssh_*`, in `ssh.rs` and each engine module)
need the dev bastions `docker compose up` already started, plus the config
`dev/ssh/setup.sh` generates for them:

```sh
dev/ssh/setup.sh
export dbdelve_SSH_CONFIG=$(pwd)/dev/ssh/.generated/ssh_config
cargo test -- --include-ignored
```

`dbdelve_SSH_CONFIG` is what points the tunnel at that generated config (`ssh
-F`) instead of your real `~/.ssh/config`; without it, `live_ssh_*` tests
panic asking for it rather than silently skipping.

## Load testing

The seed keeps `events` narrow. To see how far DBDelve gets with a wide one,
`dev/load.sh` rebuilds `events` in the running Postgres: the same rows, key and
indexes, plus about a hundred columns of every type Postgres has, several JSON
columns (up to a couple of KB a row) and geometry.

```sh
dev/load.sh                  # a million rows
ROWS=100000 dev/load.sh      # fewer rows
```

Keep the default million if you'll run the live tests afterwards; they count
on it. Expect a few minutes and about 3 GB. `COMPOSE_PROJECT_NAME` points it at
another stack. CI never runs it. To get the default seed back:

```sh
docker compose down -v && docker compose up -d --wait
```

## Before opening a PR

Run these locally before opening a pull request:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test -- --include-ignored   # needs the databases up, see above
```

The **ci** workflow lists selected suites in the run summary. On a PR,
`.github/ci/plan.py` combines the checks for all changed files. Known portable
changes can run on Linux alone, including live database, driver and Db2 checks
where applicable. The planner checks both revisions of those Rust files for
platform-specific code. Native UI, storage and build changes still run across
platforms. Code pushes to main keep all three platform caches warm.

CI runs the main app suite with nextest on Linux and Windows and with
`cargo test` on macOS. Changes to driver installation, the remote
driver host or its build configuration also run
the packaged driver tests on each selected platform. The same applies
when a normally portable file fails the platform check. Linux skips the
SQLite and DuckDB catalog regeneration helpers and checks the committed
catalogs against the bundled engines. Full CI also covers plugins and
vendored renderers.

For drafts, CI can defer macOS, Windows and Db2 until the PR is marked
**Ready for review**. A platform-only change still runs on its own runner.
To request full coverage, add the `ci:full` label before pushing a commit,
reopening the PR or marking it ready. The label alone does not start a run.
To check a branch in this repository
directly, choose **Actions → ci → Run workflow** and select the branch.
Manual runs always use the full suite and test the branch tip. The PR
workflow tests the merge with the base branch.

## Code conventions

`AGENTS.md` is the source of truth for how DBDelve is built; read it rather
than relying on this summary. A few of its rules that come up often:

- **Engine dispatch stays inside `src/db/`.** It's a closed enum, not a
  trait; nothing above `src/db/` branches on which engine is connected, and
  the grid never sees a driver type (`postgres::Row`, `mysql::Value`,
  `rusqlite::ValueRef`) — only rendered strings and type tags.
- **DBDelve never rewrites SQL behind the user's back.** No silent `LIMIT`,
  no reformatting on execute, nothing on a statement the user didn't ask it
  to change. See "Hard rules" in `AGENTS.md` for the full list and the
  exceptions (sort clicks, the generated-write gate).
- **Comments explain why, not what.** Add one only where the code can't
  convey a non-obvious decision on its own.
- **No speculative abstraction.** No trait for one implementation, no config
  for a value that never changes; the shortest change that fully solves the
  problem wins.
- **Non-trivial logic leaves one runnable test behind** — the smallest one
  that fails if the logic breaks, no fixture scaffolding.

## Adding a new database engine

This is an "open an issue first" change. Roughly: a new module under
`src/db/` alongside `postgres.rs`, `mysql.rs` and `sqlite.rs`, wired into the
`Engine` enum in `src/db/mod.rs`. It needs the same test coverage the
existing engines have — unit tests plus `live_*` integration tests marked
`#[ignore]`, run against `docker compose` if the engine can run in a
container, or a documented external instance if it can't. Read
`docs/agents/engines.md` first: it lists where the engines already
disagree (transaction bracketing, filter operators, timeouts, cancellation),
so a fourth engine's differences land in those same places rather than
scattered through the UI layer.

## Commit messages and PR titles

PRs are squash-merged, so the PR title becomes the commit on `main`. Write it,
and any commit you push, as `type(scope): summary`:

```text
feat(grid): hide or pin columns in the result grid
fix(editor): put the appended statement's terminator before a trailing comment
perf(grid): hold result rows packed, one buffer per row
feat(turso): add Turso support
chore(release): bump version to 0.3.8
```

**Type** — what kind of change it is:

| Type       | Use for                                                       |
| ---------- | ------------------------------------------------------------- |
| `feat`     | Something a user can now do or see that they couldn't before  |
| `fix`      | Behaviour that was wrong and now isn't                        |
| `perf`     | Same behaviour, measurably faster or lighter (say by how much) |
| `refactor` | Code moves or reshapes with no change in behaviour            |
| `test`     | Tests only                                                    |
| `docs`     | README, CONTRIBUTING, AGENTS.md, doc comments                 |
| `ci`       | `.github/workflows/`                                          |
| `chore`    | Everything else: dependency pins, version bumps, dev scripts  |

**Scope** — the part of the app it touches. Use one of these:

| Scope         | Covers                                                                  |
| ------------- | ----------------------------------------------------------------------- |
| `postgres`, `mysql`, `sqlite`, `mssql`, `oracle`, `mongo`, `redis`, `snowflake`, `turso`, `duckdb`, `clickhouse` | One engine's module in `src/db/` (MySQL covers MariaDB) |
| `db`          | Engine dispatch and what every engine shares (`src/db/mod.rs`)          |
| `ssh`         | SSH tunnels                                                             |
| `plugins`     | The plugin host, the protocol and the bridges under `plugins/`          |
| `connections` | Connection form, profiles, TLS                                          |
| `explorer`    | The schema/object tree                                                  |
| `editor`      | Query editor, SQL handling, completion                                  |
| `grid`        | Result grid, row panel, structure grid, filters, sorting                |
| `editing`     | Row edits and the write gate                                            |
| `explain`     | The plan pane                                                           |
| `diagram`     | The ER diagram: its layout, canvas and export                           |
| `agent`       | The agent gate, the MCP shim and socket, agent visibility and approvals |
| `tabs`        | Tabs, sessions, restore at startup                                      |
| `palette`     | Command palette, actions, keybindings                                   |
| `theme`       | Themes and theme import                                                 |
| `import`      | Importing connections from other tools                                  |
| `export`      | Exporting results                                                       |
| `update`      | The in-app updater                                                      |
| `settings`    | The settings panel                                                      |
| `logs`        | The diagnostic log, Copy Diagnostics and the bug report form            |
| `release`     | Packaging and release scripts                                           |
| `dev`         | `compose.yaml`, seeds and scripts under `dev/`                          |

Change crosses two scopes? Name the one the user would notice. Truly
app-wide? Leave the scope off: `refactor: split ui.rs`. If a new area doesn't
fit any of these, add a row here in the same PR.

The summary is lowercase, imperative, no trailing full stop, and says what
changes for the user rather than which function moved — "keep the keyboard on
the grid after going to a column", not "update focus handler".

## PR guidelines

Keep PRs focused — one change, not a drive-by cleanup bundled in. Describe
what changed and why, and how you tested it (which commands you ran, and
whether that included the database-backed tests). Link the issue it was
discussed in, if there was one.

For any UI change, include screenshots. For a big feature or support for a
new engine, add a screen recording of it working in the app too. It's a
desktop UI; reviewers need to see the change, not just read the diff.

If a review finds that a PR needs some changes, instead of sending the PR back the maintainer will sometimes just add the commits themselves on top of your commits to save time. If you want to handle everything yourself, say so in the PR and no commits will be made on top of yours and changes will be requested.

## License

By contributing, you agree your contribution is licensed under the GNU
General Public License v3.0, same as the rest of the project.
