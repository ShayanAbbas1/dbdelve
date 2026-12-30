# <img src="assets/icon/dbdelve.svg" alt="" width="48" align="absmiddle"> DBDelve

A fast, native, cross-platform, multi-engine database client. Written in Rust
with GPUI, no Electron and no JVM: instant startup, friendly on your memory,
and smooth scrolling through large tables where other clients crash or
introduce limits.

Use [native connections](#supported-databases) for Postgres, MySQL and SQLite,
or [connect through ODBC](#connect-through-odbc) to **Google BigQuery,
Amazon Redshift, IBM Db2, SAP HANA, Microsoft Access** and more.

## Community

Ideas and discussion on [Discord](https://discord.gg/7PegWzwqCm).


![DBDelve in Gruvbox Dark Glass: a SELECT on the events table in the editor and its result grid below](assets/screenshots/query-dark.png)

![DBDelve in Gruvbox Light Glass: a join in the editor and its result grid below](assets/screenshots/query-light.png)

Scrolling a million rows:

https://github.com/user-attachments/assets/6e15d566-a110-46c6-a236-52af7d877d4c

Launching, with the last results already there:

https://github.com/user-attachments/assets/9e55da56-8577-43e0-812a-c77eb5d0e701

## Why

I wanted something which is performant, modern and consumes little ram. The existing DB clients are either filled with bloat (Electron and JVM) or paid. This is an alternative to them. No feature is ever going behind a paywall and with time we will have complete parity on features with those too.

## Install

**macOS** (Apple Silicon, macOS 12 or later)

The cask requires Homebrew 6.0.13 or later. If yours is older, run `brew update` first.

```sh
brew install --cask ShayanAbbas1/dbdelve/dbdelve
```

The app isn't notarized, so the cask clears the quarantine flag macOS would
otherwise refuse it over. Without Homebrew:

```sh
curl -fsSL https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/main/install.sh | sh
```

**Linux** (x86_64 or aarch64): the same one-liner installs it under `~/.local`
with no root, or `yay -S dbdelve-bin` from the AUR, or the tarball or AppImage
from [the latest release][releases].

**Windows** (x86_64): run the installer from [the latest release][releases],
or unzip the zip and run `dbdelve.exe`. The installer asks for AppData (just
for you) or Program Files (all users).

**Nix** (NixOS, or Nix on Linux or Apple Silicon macOS): the repo is a flake.

```sh
nix profile install github:ShayanAbbas1/dbdelve
```

Updating, the `.dmg`, Linux requirements, the Nix flake's other uses, building
from source and where your data lives are all in [docs/install.md](docs/install.md).

[releases]: https://github.com/ShayanAbbas1/dbdelve/releases/latest

## Supported databases

DBDelve natively supports Postgres, MySQL, MariaDB, SQLite, Turso, DuckDB,
SQL Server, Oracle, MongoDB, Redis (including Valkey, KeyDB and Dragonfly),
ClickHouse, Snowflake and Databricks. It also opens CSV, Excel, JSON and
Parquet files.

[Connect to remote SQLite and Turso](docs/remote-sqlite.md) over SSH.

### Connect through ODBC

DBDelve includes an ODBC bridge. Install a compatible driver for your
database, then [choose **ODBC** when adding a connection](docs/odbc.md).

| Category | Examples |
| --- | --- |
| Cloud analytics | Google BigQuery, Amazon Redshift, Amazon Athena, Azure Synapse Analytics |
| Enterprise databases | IBM Db2, SAP HANA, SAP ASE (Sybase), Informix, InterSystems IRIS |
| Data warehouses | Teradata, Vertica, Exasol, IBM Netezza |
| Distributed SQL | Apache Hive, Spark SQL, Trino, Presto, Dremio |
| Desktop and embedded databases | Microsoft Access, FileMaker, Firebird |

**Over 100 database systems** list ODBC as an access method in a
[snapshot of DB-Engines data][odbc-coverage], including some of the native
engines above. Driver availability and features vary by platform.

[odbc-coverage]: https://github.com/birdflyi/db_engines_ranking_table_crawling/blob/2087c17d801cc9253d1e11d66ff053855f583969/data/db_engines_ranking_table_full/dbms_info_crawling_202611_raw.csv

![The welcome screen: paste a connection URL or pick one of the engines, import from DBeaver or TablePlus, or pick a theme](assets/screenshots/welcome.png)

## What it does

- **Make it yours.** The app's own themes alongside Catppuccin, Tokyo Night,
  Gruvbox and Dracula, each in dark, light and glass. Import themes from Zed or
  VS Code, or [write your own](docs/themes.md).

  ![The theme picker, with themes imported from Zed and VS Code and the import commands below them](assets/screenshots/themes.png)

- **Bring your connections with you.** Import every saved connection,
  passwords and SSH settings included, from DBeaver or TablePlus on macOS,
  and DBeaver's SOCKS proxy too.
- **Organize your connections into projects,** and projects into projects,
  and jump to any of them from the palette, or disconnect back to a home
  screen that lists them all.

  ![The palette scoped to connections, grouped into two projects, with the current connection marked](assets/screenshots/projects.png)

- **Never mistake prod for staging.** Every connection is isolated and can
  color the title bar. Run it read-only, read-write or with full access, and
  DBDelve asks before anything destructive.

  ![The connection form, grouped into connection, security and behaviour, with a color and a project for the connection](assets/screenshots/connection-form.png)

- **Edits you can read first.** Change a cell and DBDelve writes the `UPDATE`
  for you to check before it runs.
- **[Maintain a table](docs/table-maintenance.md).** Review commands for
  statistics, vacuuming, optimization or integrity checks in a new query tab.
- **Compare two query results.** Choose Compare → Pin result, pick a unique key,
  then run a query with the same columns in that tab and choose Compare again.
  Only fetched rows count, and the view flags either result that hit its limit.
- **Keep the columns you need.** Hide or pin columns, and the layout survives
  a restart.
- **Read a row in full** in the row panel, with JSON highlighted, and edit long
  values there.

  ![A table open in the grid, with the row panel showing one row's values and its JSON highlighted](assets/screenshots/table-dark.png)

- **[Back up and restore](docs/database-tools.md)** with native PostgreSQL,
  MySQL and MariaDB utilities. Duplicate a database or table, or copy a
  table to another open connection, with the SQL ready to review.
- **Import rows** from CSV, TSV or JSON, with every row checked and every
  statement shown before anything runs.

  ![Importing events.csv: format options on the left, each file column mapped to a table column, and a preview of the rows](assets/screenshots/import.png)

- **Open a data file** by dropping it on the window: a CSV, Excel, Parquet or
  JSON file opens in DuckDB, held in memory, as a query you can change. A
  `.sql` file opens in a new query tab on the connection you're on, and runs
  only when you run it.

- **Build a dashboard from local files in chat.** With AI Features on,
  use the paperclip or paste a path like `~/Downloads/sales.csv` in a
  message. Use `/file` followed by a path on its own line for unusual names.
  Choose CSV, TSV, text, JSON, JSON Lines, Parquet, Excel or ODS files.
  Delimited text and JSON can also be compressed with gzip or Zstandard.
  Check the resolved paths, choose **Share this session** or **Share & remember**,
  then send your question. All connected agents can query the shared files
  read-only. File names and rows may leave your device.
  Remove files in **Settings → AI Features**.
- **Continue after a restart.** Unchanged data tabs reconnect automatically.
  For tab sharing, select **Keep sharing unchanged files after restart**.
  Remembered chat attachments are available from the **Use** button in chat.
  Save conversations separately in **Chat history → Keep chats**, then open
  the conversation and choose whether to include earlier messages.

- **Keep DuckDB tables between sessions.** Choose **Create new database** in
  the DuckDB connection form or open an existing database file. Leave the
  path blank for a temporary database whose tables disappear on disconnect.
  For sensitive data, choose a private folder. DuckDB writes recovery files
  beside the database, and their permissions can differ from the database’s.

- **Inspect server activity.** Search for [Server Reports](docs/server-reports.md)
  to see active sessions or find which sessions are blocking others. Each
  report opens as SQL in a fresh tab for you to review and run.

- **See the query plan** highlighted in its own pane, with bad row estimates
  called out.

  ![An Explain Analyze plan for a join: each node with its actual and estimated rows and time, and a ×76 misestimate flagged](assets/screenshots/query-plan.png)

- **See a schema as a diagram.** Databricks draws the keys declared in Unity Catalog. Tables are cards, and each foreign key is
  drawn between the columns that hold it, marked one or many. Show the whole
  schema, or one table with its parents and children; Keys only hides the
  rest. Each diagram tab shows one schema. Click a
  table to light up what it joins, drag cards where you want them, and export
  the diagram as SVG, PNG or Mermaid. Postgres, MySQL, MariaDB, SQL Server,
  SQLite, Turso, DuckDB, Snowflake and Oracle.

  ![The ER diagram of the public schema: accounts in focus, joined to orders by a one-to-many edge, the rest of the tables dimmed, and a minimap in the corner](assets/screenshots/diagram.png)

- **Chart the result on screen.** Open **Chart** on a table preview or a
  query result. Pick a bar, line, area or scatter chart, then save snapshots together on
  the connection's dashboard. Charts use up to 256 points or categories
  from the first 2,000 fetched rows.
  Choose **New board** to open a dashboard tab with linked filters, KPIs,
  multi-series lines, heatmaps and maps. [Define a dashboard in JSON or Luau](docs/visualizations.md).

- **Ask your own agent to build a dashboard.** With AI Features enabled,
  press **Cmd+I** on macOS or **Ctrl+I** elsewhere to open the
  [agent panel](docs/install.md#agent-conversations). Drag its left edge to
  resize it. DBDelve detects installed Codex, Claude Code, OpenCode,
  Antigravity, Cursor and GitHub Copilot CLIs. It can show your Codex or Claude Code
  account before you send a message. Choose [Custom ACP](docs/install.md#custom-acp-provider)
  to use another local agent that supports ACP over stdio.
  Choose a database and type `@` to attach tables, views or other objects.
  Attach a result’s column names and types, describe the charts you want and
  review the proposed layout. DBDelve draws it locally from the fetched rows.
  Choose a model before sending. With database tools on, native Codex and
  Claude Code can follow your existing approval policy automatically.
  Your installed agent handles sign-in and billing.

- **See spatial data on a map.** A PostGIS `geometry` or `geography` value
  draws on a map in the row panel, and the Map view draws a column's every
  fetched row at once; click a shape to select its row. The street map under
  it loads from OpenStreetMap only after you allow it.

  ![The Map view of city_sightings: a grid of polygons from the block column drawn over a street map of southern Paris](assets/screenshots/map.png)

- **Completion that knows your schema:** tables, and a table's columns after
  its name and a dot. A table is written with an alias, and after `JOIN` with
  the condition its foreign keys imply.

  ![Completing accounts. to its columns in a join](assets/screenshots/completion.png)

- **Split screen.** Each pane has its own tabs and **Run** button. Split a pane
  and choose another connection to query two databases side by side.
  The title bar and sidebar follow the focused pane. Split a scratch
  query to compare two versions, or open the same SQL file in two panes
  with shared edits. Drag a tab to a pane edge to split or to the centre
  to move it there. Press **Cmd/Ctrl+K**, then **Shift+Arrow** to focus a
  neighbouring pane. Change these bindings in Settings under Shortcuts.

  ![Four SQLite queries with their results in a grid](assets/screenshots/split-screen.png)

- **Keyboard-first.** One palette for commands, tables, saved queries, history
  and connections, and every shortcut rebindable.

  <img src="assets/screenshots/shortcuts.png" width="360" alt="The Shortcuts page in Settings: every action with its key binding and an Edit button">

- **Give a coding agent your schema, not your password.** Claude Code, Codex,
  Cursor or any other MCP client can list and describe tables, and run queries,
  on the connections you share with it. Reads run on a separate connection,
  held read-only by the database where it offers that. By default a write
  waits until you approve it in DBDelve, and you choose what agents may do in
  Settings. A `DELETE` or `DROP` is refused; the agent can open it in a query
  tab for you to run. The calls DBDelve takes go in an activity log, and one
  switch cuts agents off. macOS and Linux; see
  [Connecting an agent](docs/install.md#connecting-an-agent).
- **Your SSH, not a reimplementation.** Tunnels run through your own `ssh`, so
  your config, agent and hardware keys just work.
  For Postgres, a Host that is a directory (`/var/run/postgresql`) reaches that
  Unix socket on the SSH host, optionally as another user (Run as); the server
  needs `socat`, and passwordless `sudo` for it when Run as is set. TLS modes
  other than `disable` and `prefer` are refused there.
- **Reach private databases through AWS SSM.** Choose AWS SSM in the connection
  form to use your installed AWS CLI and Session Manager plugin, with profile
  and region settings and automatic local port selection. See
  [SSM tunnels](docs/ssm-tunnels.md) for setup and TLS restrictions.
- **Reach a database inside Kubernetes.** Choose Kubernetes in the connection
  form: DBDelve runs your `kubectl port-forward` on a free local port, and
  lists your contexts, namespaces and services, pods, deployments or stateful
  sets to pick from. Not for MongoDB.
- **Reach Google Cloud SQL.** Choose Cloud SQL in a PostgreSQL, MySQL or SQL
  Server connection: DBDelve runs your Cloud SQL Auth Proxy on a free local
  port, and Explore… lists a project's instances with `gcloud`. See
  [Google Cloud SQL](docs/cloud-sql.md).
- **Go through a SOCKS5 or HTTP proxy.** Choose Proxy in the connection form;
  the proxy resolves the database's name, so a host only its network knows
  works. See [Proxies](docs/proxy.md) for which connections take one and its
  limits.
- **Log in to MongoDB with AWS IAM.** Pick AWS IAM as a MongoDB connection's
  authentication and, optionally, an AWS profile and region for that
  connection: SSO, assumed roles and `credential_process` profiles all work,
  and no credentials are stored. See [MongoDB with AWS IAM](docs/mongodb-aws.md).
- **Sign in with a short-lived token.** On Postgres, MySQL, MariaDB, SQL
  Server, Redis and ClickHouse, a profile's Password command prints the
  password at every login, so cloud IAM auth keeps working after the token
  expires. For Amazon RDS:

  ```sh
  /opt/homebrew/bin/aws rds generate-db-auth-token --hostname %HOSTNAME% --port %PORT% --username %USERNAME% --region <region>
  ```

  `%HOSTNAME%`, `%PORT%` and `%USERNAME%` are the profile's own. DBDelve
  quotes them itself, so write them unquoted: one inside quotes stops the
  command from running. Give the program's full path (`which aws` prints it):
  an app opened from the Finder or a desktop launcher does not see the PATH
  your shell sets. Expires after
  reuses the output for that many seconds, in memory only; blank runs the
  command at every login.

Free and open source, nothing behind a paywall, and no telemetry: the only
request DBDelve makes on its own is an update check, which you can turn off.

## Benchmarks

DBDelve 0.3.6 against DBeaver 25.3.1 on the same Postgres table, median of 5
runs each (2026-10-11, M1 Pro, 32 GB):

|                   | DBDelve | DBeaver |
| ----------------- | ------- | ------- |
| Launch            | 1.1 s   | 5.2 s   |
| Idle memory       | 133 MB  | 606 MB  |
| 1,000-row query   | 0.21 s  | 1.96 s  |
| 1M rows, time     | 56 s    | 208 s   |
| 1M rows, memory\* | 4.9 GB  | 17 GB   |

\* The whole 1M-row table pulled into memory on purpose, with the row limit
off. Method and full results in [BENCHMARKS.md](BENCHMARKS.md).

## Logs and bug reports

DBDelve keeps a diagnostic log on your machine and never sends it anywhere. To
attach it to an issue, use **Help → Copy Diagnostics** and paste; **Help → Open
Logs Folder** shows the files. If the default log doesn't show the problem, turn
on **Verbose logging** in Settings and reproduce it.

Read a log before you post it and remove anything sensitive. A verbose one can
hold hostnames, database names and anything a database driver logs.

## License

Copyright (C) 2026 Shayan Abbas and contributors, licensed under the
[GPL-3.0](LICENSE). Code contributed before the switch was released under the
[MIT License](licenses/MIT-dbdelve.txt), and that notice still applies to it.
Third-party font, theme and icon licenses are in [NOTICES.md](NOTICES.md).

## Sponsors

![Exa logo](https://exa.imgix.net/site/brand/exa-mark-email.png)

Sponsored by **Exa**, the search engine for AI. [Try Exa Search →](<https://exa.ai/?utm_source=github&utm_medium=readme&utm_campaign=oss_builder_grant&utm_content=oss_829e0d1e5589441eca5d0cb3033c0a28>)

Support DBDelve on [Patreon](https://www.patreon.com/membership/30003257).

<a href="https://dbdelve.github.io/#sponsors"><img src="https://dbdelve.github.io/sponsors/sponsors.svg" alt="DBDelve's sponsors"></a>

## Contributors

Thank you to everyone who has contributed to DBDelve.

<a href="https://github.com/ShayanAbbas1/dbdelve/graphs/contributors"><img src="https://contrib.rocks/image?repo=ShayanAbbas1/dbdelve" alt="DBDelve's contributors"></a>

Want to join them? Read [CONTRIBUTING.md](CONTRIBUTING.md).
