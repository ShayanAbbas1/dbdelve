# MCP server

On macOS, Linux and Windows, DBDelve provides a Model Context Protocol (MCP) server
for [in-app chat](ai.md) and external clients such as Claude Code, Codex
and Cursor. The client starts `dbdelve mcp` over stdio. It talks to the
running app through a Windows named pipe or Unix socket restricted
to your user account.

## Enable database tools

1. In **Settings → AI Features**, turn on **AI Features** and **MCP server**.
2. Under **Connections agents can reach**, enable only the connections you
   want to share. All connections start hidden.
3. Under **What agents may do**, review the permissions for schema access,
   reads, writes and tabs. **Ask** waits for approval in DBDelve. **Deny**
   blocks the call. **Auto** allows it within the connection's access mode
   and DBDelve's SQL restrictions.

For in-app chat, choose a shared connection from **No database**. The
registration steps below apply only to external clients.

## Connect an external client

- For **Codex**, **Claude Code** or **Antigravity CLI**, select the client
  under **Connect an agent**, copy its command and run it in PowerShell on
  Windows or a terminal on macOS and Linux.
- For **Antigravity App**, use **Skills & Customizations → MCP Servers** or copy
  the JSON from **Connect an agent** into `~/.gemini/config/mcp_config.json`.
  If the file already contains an `mcpServers` object, add only the DBDelve
  entry inside it to keep your other servers.
- For **Cursor** or another stdio client, set the server command to the
  absolute path of the DBDelve executable and pass `mcp` as its argument.

Keep DBDelve running. Ask the client to call `list_connections` and check
that it sees only the connections you shared. To list tables, pass the
connection name and a schema from `list_schemas` to `list_tables`.
For SQLite, the main schema is `main`.

### Claude Code example

The command palette also offers **Turn agent access on**, **Make &lt;name&gt;
visible to agents…** and **Copy Claude Code registration**.

For a standard macOS installation, run

```sh
claude mcp add --scope user dbdelve -- '/Applications/DBDelve.app/Contents/MacOS/DBDelve' mcp
```

On Linux, replace the macOS path with the absolute path to the installed
`dbdelve` executable or AppImage. On Windows, use the absolute path to
`dbdelve.exe` in PowerShell. For a dev build, use a separate server
name and pass `DBDELVE_VARIANT=dev` to match the running app.

```sh
claude mcp add --scope user dbdelve-dev -e DBDELVE_VARIANT=dev -- '/path/to/DBDelve Dev.app/Contents/MacOS/DBDelve Dev' mcp
```

## Permissions and activity

Agents use the connections you share without needing your database
password. Query results and schema details may reach your agent's provider.
Use a database role with only the privileges you intend to grant.

Reads use a separate connection, held read-only by the database where
supported. By default, permitted writes wait for your approval. The prompt
shows the agent, connection and database. For an `UPDATE`, it also shows
how many rows currently match. DBDelve refuses agent requests to execute
`DELETE`, `DROP` or `TRUNCATE` even with automatic approval enabled.

Open the MCP menu in the title bar to view the **Activity log** or
**Disconnect agents**. When DBDelve is closed or access is off, clients
cannot query your databases through DBDelve.

## Tools

| Tool | Purpose |
| --- | --- |
| `list_connections` | The connections shown to agents: name, engine, access level, current database, and whether it's in front |
| `open_files` | Request read-only access to local data files |
| `list_databases` | The databases on a connection's server |
| `list_schemas` | A connection's schemas |
| `list_tables` | A schema's tables and views, with row estimates and sizes, and its functions and procedures |
| `search_schema` | Schemas, tables, views and routines whose names match a query |
| `describe_table` | One or several tables' columns and comments, keys, indexes, the foreign keys pointing at them, and on request their `CREATE` statements |
| `describe_routine` | A function's or procedure's definition |
| `execute_sql` | Run one statement subject to the connection mode, SQL restrictions and approval settings |
| `explain_query` | The plan of one statement |
| `list_tabs` | The tabs you have open on a connection, without their text |
| `read_query_tab` | The SQL in one of your query tabs, once you allow it |
| `open_query_tab` | A new query tab holding SQL for you to read and run |
| `open_table` | A table's rows, its structure, or its schema's diagram, in a new tab |
| `get_theme` | Active theme, appearance and selected light and dark themes |
| `render_dashboard` | A new dashboard tab from this client's recent `execute_sql` results with `preview: true` |
| `list_dashboards` | Tabs shared for live editing on the active connection |
| `inspect_dashboard` | A shared tab's layout, revision, columns, filters, values and card status |
| `update_dashboard` | An in-place edit using the latest revision, optionally appending query results |

See [external dashboard tools](visualizations.md#use-an-external-mcp-client)
for session limits and approval behavior. Restart the MCP client after
updating DBDelve so the shim and the running app use the same protocol.

## Build a dashboard from local files

Give an agent the paths and say what you want, for example “Build a revenue
dashboard from ~/exports/2025 and ~/data/shop.duckdb”. This works in DBDelve's
chat and in any MCP client connected to DBDelve (Claude Code, Cursor and
others). You don't need to open the files or create a connection first.

The agent calls `open_files` with the paths. A path can be a file, a folder
(the data files directly in it) or a pattern such as `~/sales/**/*.parquet`,
up to 200 files at a time. DBDelve resolves them and lists every file in one
approval. Choose **Share files** and the agent gets each table with its
columns, all on one read-only connection called **Chat files**, so it can join
across files and open the dashboard without asking again. A dashboard written
as a Luau script still asks first. A folder's `.txt` files are left out;
name those you want. You can also paste paths into DBDelve's chat yourself. A
folder there is attached if it directly holds a CSV, Parquet, spreadsheet or
DuckDB file.

- CSV, TSV, text, JSON, Parquet and spreadsheet files work, and so do DuckDB
  databases (`.duckdb`, `.ddb` or `.db`). Each table in a database becomes a
  table the agent can query. A database another program has open for writing
  can't be read until that program closes it. Add a SQLite database as its own
  connection instead.
- Approved files stay shared after a restart. Sharing applies to the path.
  If a nightly export replaces a file, the next query reads the new version.
  Anyone who can write to that path can change what agents read. Remove a file under **AI Features → Connections
  agents can reach**.
- If a file is missing or damaged, the others keep working and the agent is
  told which one failed. A missing file comes back once it is at its path
  again, without a new approval.
- DBDelve reads a file only when a query names it. Very large CSV or JSON
  files can hit the 30-second limit. Convert them to Parquet or a DuckDB
  database.
- **Refresh** on the dashboard reads the files again, so tonight's export
  updates yesterday's dashboard. Choose **Save with refresh** to keep that
  after you close it. It works while the files are shared.
- To make follow-up questions faster, DBDelve keeps the rows it just read in
  memory for up to two minutes, for up to 256 MB of files. If a file changes,
  the next query reads it again.

## Share files you already have open

Open a CSV, TSV, text, JSON, Parquet or spreadsheet file from the command
palette or drop it on the window. In **AI Features → Connections agents can
reach**, add **Files** (or the in-memory DuckDB connection DBDelve used).
Review the open files and choose **Make visible**. If the connection was
already visible, use **Share open files…** there. This grants access to the
listed files for agents with access to that connection. Close any private
file tabs before confirming. Later opens stay private until you share again.

Choose the connection in a new chat. Standalone MCP clients use their own
access. The picker disables an unavailable shared connection and
`list_connections` gives the reason. Ask the agent to list tables in
`main`, then use the returned names in ordinary SELECTs or joins. Each
name starts with `file_` and includes a suffix that distinguishes files
with the same name. The agent can build a dashboard from a query preview.
**Refresh** on the dashboard reads the files again.

- Each call reads a fresh copy of the shared files. In-memory tables, views,
  attached databases and query buffers stay private. The normal policies
  still apply. Agent SQL cannot read paths or URLs or write to DuckDB.
- If a file changes, the next read uses the new contents. If it is missing or
  its path now leads elsewhere, only queries on that file fail. Reopening the
  same path gives the same name.
- DBDelve reconnects files on startup. If a drive is temporarily unavailable,
  it tries again on a later launch. Reconnecting preserves your SQL and
  displayed rows without running any queries.
- If several tabs still need verification, choose **Reconnect all…** on a
  disconnected tab or under the Files connection in **AI Features**.
  Review the full paths and click **Reconnect** once. Missing or redirected
  paths stay disconnected. Use **Reconnect file…** to choose a replacement
  or locate an older file with no saved path. Wait for verification to
  finish before quitting.
- Reconnecting files does not give agents access. Choose **Share open files…**
  separately. Select **Keep sharing these files after restart** if you
  want DBDelve to restore access on the next launch. Otherwise
  new grants expire when you quit. Closing a shared tab removes its grant.
  Hiding the connection clears its grants. Already delivered rows and saved
  dashboard snapshots can still contain file data.
