# Queries and results

## Find a table or command

Press **Cmd+P** on macOS or **Ctrl+P** elsewhere to search for objects.
Add **Shift** to search commands. Use **Tab** to switch between scopes,
including saved queries, history and connections. Rebind keys in
[Settings → Shortcuts](../assets/screenshots/shortcuts.png).

In the editor, type a table name followed by a dot to see its columns.
After `JOIN`, completion can suggest a condition based on a foreign key.
Cmd-click or Ctrl-click a table or view in SQL to open its preview.

![Completing a column name in a join](../assets/screenshots/completion.png)

## Run a query

DBDelve runs the SQL you wrote. The row limit caps the rows kept in the
grid without injecting a `LIMIT` into your statement. A capped result
shows that the grid is incomplete. A table preview uses SQL generated
by DBDelve and can include its own limit.

Pin or hide columns to keep the ones you need in view. The layout
survives a restart. Open the [row panel](../assets/screenshots/table-dark.png)
to inspect highlighted JSON or edit long values.

For a slow query, inspect the [query plan](../assets/screenshots/query-plan.png)
to find large differences between estimated and actual row counts.
[Server reports](server-reports.md) show active and blocking sessions.
[Server status and variables](server-status.md) cover resource usage
and configuration.

## Compare two results

1. Run a query, choose **Compare → Pin result** and pick a unique,
   non-NULL column to match rows.
2. In the same tab, run a query with the same columns in the same order.
3. Choose **Compare** to see added, removed and changed rows.

Only fetched rows count. Check for a limit warning on either result.
The pinned result stays in memory until you unpin it or close the tab.

## Work side by side

Drag a tab to a pane edge to split the window or to the center to move
the tab. Each pane has its own tabs and **Run** button. Choose a different
connection in each pane to query two databases side by side.

Split a scratch query to compare independent versions. Open the same SQL
file in two panes to share edits. To focus a neighboring pane, press
**Cmd+K** or **Ctrl+K**, then **Shift+Arrow**.

![Four SQLite queries and results in separate panes](../assets/screenshots/split-screen.png)

## Review changes

On a writable connection, use **Draft** mode to stage edits, additions
and deletions in an editable table. Review the generated statements
before applying the batch. **Row** mode saves an edited row when you
leave it or choose **Save**.

[Import rows](../assets/screenshots/import.png) from CSV, TSV or JSON
to map file columns and preview the statements before running them.
For larger jobs, see [database backups, restores and copies](database-tools.md)
and [table maintenance](table-maintenance.md).

## Explore relationships and locations

A [schema diagram](../assets/screenshots/diagram.png) shows how foreign
keys connect tables. Focus on a table and its neighbors or choose
**Keys only** to hide unrelated columns. Export as Mermaid, SVG or PNG.

For PostGIS `geometry` and `geography` values, the row panel shows a
single shape. The [Map view](../assets/screenshots/map.png) plots the
fetched rows together. Click a shape to select its row. Street tiles
load from OpenStreetMap only after you allow them.
