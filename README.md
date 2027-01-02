# <img src="assets/icon/dbdelve.svg" alt="" width="48" align="absmiddle"> DBDelve

DBDelve is a **fast, native database client** for macOS, Linux and Windows.
Built in Rust with GPUI. It comes with an AI assistant panel, MCP server, native dashboards using LUAU and JSON that you or your agents can write and the app renders them.

Connect to [13 database engines](#supported-databases) natively or use ODBC.
Work with your own [AI agents through chat or MCP, use your own sub and harness](#ai-agents-and-mcp)
and build [interactive dashboards](#interactive-dashboards) from queries or files.

**[Download][releases]** · [Install](#install) · [Guides](#guides) · [Discord](https://discord.gg/7PegWzwqCm)

Free and open source, with no paywalls or telemetry.

[releases]: https://github.com/ShayanAbbas1/dbdelve/releases/latest

## Benchmarks

| PostgreSQL benchmark      | DBDelve 0.3.6 | DBeaver 25.3.1 |
| ------------------------- | ------------: | -------------: |
| Cold launch               |    **1.13 s** |         5.20 s |
| Idle memory               |    **133 MB** |         606 MB |
| Display 1,000 rows        |    **0.21 s** |         1.96 s |
| Display 1 million rows    |    **55.6 s** |        207.5 s |
| Memory for 1 million rows |    **4.9 GB** |          17 GB |

These are medians from 20 cold launches and five runs per query size on a
MacBook Pro (M1 Pro, 32 GB). Launch includes connecting and loading the schema.
The million-row test fetched all 107 columns with row limits off.
[Full results and methodology](BENCHMARKS.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/query-dark.png">
  <img src="assets/screenshots/query-light.png" alt="DBDelve with the schema explorer, SQL editor and query results grid">
</picture>

<details>
<summary>Watch DBDelve scroll through a million rows and reopen saved results</summary>

**Scrolling through a million rows**

https://github.com/user-attachments/assets/6e15d566-a110-46c6-a236-52af7d877d4c

**Launching with the last results already in the grid**

https://github.com/user-attachments/assets/9e55da56-8577-43e0-812a-c77eb5d0e701

</details>

## Highlights

- **[Compare query results](docs/queries.md#compare-two-results).** Pin a
  result before a migration, then run the query again. DBDelve matches rows
  by key and highlights added, removed and changed rows.
- **[Query databases side by side](assets/screenshots/split-screen.png).**
  Run queries on staging and production in separate panes, each with its own
  tabs and connection.
- **Review edits as SQL.** New connections start read-only. On a writable
  connection, stage a batch of grid edits and inspect the generated SQL
  before applying it. The editor runs your own SQL as written.
- **Diagnose slow queries.** [Query plans](assets/screenshots/query-plan.png)
  flag large gaps between estimated and actual row counts.
  [Server reports](docs/server-reports.md) show which sessions block others.
- **Trace relationships.** DBDelve uses foreign keys to [suggest joins](assets/screenshots/completion.png)
  and draw [schema diagrams](assets/screenshots/diagram.png) you can export
  as Mermaid, SVG or PNG. In a table tab, right-click a foreign key and
  choose **Preview referenced row** to inspect the record without leaving
  your filtered results.
- **Explore spatial data.** Click a shape on a [PostGIS map](assets/screenshots/map.png)
  to see the row behind it.

## AI agents and MCP

Connect your agent through DBDelve’s **[built-in MCP server](docs/mcp.md)**
or the **[in-app chat panel](docs/ai.md)**. You choose which databases and
[local files](docs/ai.md#attach-local-files) it can query and which actions
[need your approval](docs/mcp.md#permissions-and-activity).

Ask your agent to explain a slow query, write a join using your schema or
[create a dashboard](docs/visualizations.md#ask-an-agent) from query results.
It can also [edit an open dashboard](docs/visualizations.md#edit-an-open-dashboard-with-an-agent)
as you explore the data.

Chat works with Codex, Claude Code, Cursor, GitHub Copilot, OpenCode,
Antigravity and [custom ACP agents](docs/ai.md#custom-acp-provider).

## Interactive dashboards

Have your agent write custom [Luau scripts](docs/visualizations.md#luau-layouts)
to build interactive dashboards, or write them yourself. Combine built-in
charts, maps and KPIs with your own visuals. DBDelve’s [drawing primitives](docs/visualizations.md#draw-a-card)
let you draw directly on the dashboard canvas and turn shapes into filters.

I gave my agent my Spotify listening history (not embarrassed by it!) and
asked it to build a dashboard in DBDelve. It queried the JSON export with
DuckDB and wrote the Luau that the app then rendered.

![Spotify listening by month and year on a record, with six artists plotted across guitar frets from 2019 to 2026](assets/screenshots/spotify-record.png)

<details>
<summary>See more of the dashboard</summary>

![Weekly listening as a waveform, with 8,023 hours and 264,117 plays across 13,189 songs and 3,169 artists](assets/screenshots/spotify-overview.png)

![A piano with a key for each hour of the day, a marimba ranking songs by listening time and a drum kit showing how plays ended](assets/screenshots/spotify-piano.png)

![A harp with one string per month, mixing desk faders for each weekday and a musical score showing new songs by quarter](assets/screenshots/spotify-harp.png)

</details>

[Build your own dashboard](docs/visualizations.md) from query results or
local files. Filter linked charts without rerunning SQL, refresh queries
on a timer or export an offline HTML report.

## Supported databases

**Native drivers** cover PostgreSQL, MySQL, MariaDB, SQLite, Turso, DuckDB,
SQL Server, Oracle, MongoDB, [Redis](docs/redis.md), ClickHouse, Snowflake
and Databricks SQL. The [ODBC bridge](docs/odbc.md) adds BigQuery, Amazon
Redshift, IBM Db2, SAP HANA, Microsoft Access and more.

[Open data files](docs/install.md#opening-data-files) such as CSV, Excel,
JSON and Parquet directly from your file manager to query them in DuckDB.
You can also work with
[remote SQLite and Turso files](docs/remote-sqlite.md) over SSH.
[Connection options](docs/connections.md) include SSH tunnels, AWS Session
Manager, Kubernetes, Google Cloud SQL and proxies.

## Install

**macOS** · Apple Silicon, macOS 12 or later, Homebrew 6.0.13 or later

```sh
brew install --cask ShayanAbbas1/dbdelve/dbdelve
```

The app isn't notarized, so the cask clears the quarantine flag.

**Linux** · x86_64 or aarch64

This script installs DBDelve under `~/.local` without root on Linux.
You can also use it on macOS without Homebrew.

```sh
curl -fsSL https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/main/install.sh | sh
```

On Arch Linux, install from the AUR with `yay -S dbdelve-bin`.
The [latest release][releases] also includes a tarball and an AppImage.

**Windows** · x86_64

Download the [installer or portable ZIP][releases]. For the portable build,
extract the ZIP and run `dbdelve.exe`.

Or install the portable build with [Scoop](https://scoop.sh/) and Git.

```powershell
scoop bucket add dbdelve https://github.com/ShayanAbbas1/scoop-dbdelve
scoop install dbdelve/dbdelve
```

To update a Scoop installation, close DBDelve and run `scoop update dbdelve`.

**Nix** · Linux or Apple Silicon macOS

```sh
nix profile install github:ShayanAbbas1/dbdelve
```

In-app chat and interactive dashboards were added after 0.10.0.
See [Nightly builds](docs/install.md#nightly) for changes since the last
release, or the [installation guide](docs/install.md) for system
requirements, updates and building from source.

## Guides

[Connections](docs/connections.md) · [Queries](docs/queries.md) ·
[AI chat](docs/ai.md) · [MCP server](docs/mcp.md) ·
[Dashboards](docs/visualizations.md) · [Themes](docs/themes.md) ·
[Backups and restores](docs/database-tools.md) · [Bug reports](docs/install.md#logs-and-bug-reports)

## License

Copyright (C) 2026 Shayan Abbas and contributors, licensed under the
[GPL-3.0](LICENSE). Code contributed before the switch was released under the
[MIT License](licenses/MIT-dbdelve.txt), and that notice still applies to it.
Third-party font, theme and icon licenses are in [NOTICES.md](NOTICES.md).

## Sponsors

![Exa logo](https://exa.imgix.net/site/brand/exa-mark-email.png)

Sponsored by **Exa**, the search engine for AI. [Try Exa Search →](https://exa.ai/?utm_source=github&utm_medium=readme&utm_campaign=oss_builder_grant&utm_content=oss_829e0d1e5589441eca5d0cb3033c0a28)

Support DBDelve on [Patreon](https://www.patreon.com/membership/30003257).

<a href="https://dbdelve.github.io/#sponsors"><img src="https://dbdelve.github.io/sponsors/sponsors.svg" alt="DBDelve's sponsors"></a>

## Contributors

Thank you to everyone who has contributed to DBDelve.

<a href="https://github.com/ShayanAbbas1/dbdelve/graphs/contributors"><img src="https://contrib.rocks/image?repo=ShayanAbbas1/dbdelve" alt="DBDelve's contributors"></a>

Want to join them? Read [CONTRIBUTING.md](CONTRIBUTING.md).
