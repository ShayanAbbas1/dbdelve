# Interactive dashboards

Open **Chart** on a table or a query result. The chart suggests a label
column for X and a different numeric column for Y. For a single column or
many repeated categories, it can suggest **Row count** instead. Counts use
the first 256 fetched rows at most. Select a numeric Y to see individual
values in result order. You can select ID columns manually.

Choose **New board** to open a dashboard tab alongside queries and grids.
Switching tabs keeps each dashboard’s filters, history and fetched rows.
Save a board before closing its tab if you want to keep it. The starter
skips `id` and `*_id` when choosing measures. Open **Edit** to see the column numbers, change
the layout and choose **Apply changes**. Pick a filter value, then use a chart’s
**Drill down** menu to narrow the cards that share that column. For example, choosing Europe
and drilling into December shows only December rows for Europe. A new choice
on the same column replaces the previous one. Click a selected value marked
**×** to remove just that filter. Choose **All** beside the region buttons
to see every region in December. This clears only the named column across
linked datasets and keeps the date range and other filters. To reset the
entire board, use **Clear all filters** beside the history arrows.

Use the **Back** and **Forward** arrows beside the dashboard title to revisit
your last 32 filter changes. One click on a heatmap cell sets both dimensions
in a single step. Dragging a range handle also counts as one step. After
going back, changing a filter starts a new path. Navigation uses the current
results locally and never runs SQL. Loading a board, applying a layout or
refreshing the results starts a fresh history.

For example, suppose the result has columns `month`, `revenue`, `region`
and `orders`, in that order, with months in chronological order. Paste this
JSON into the editor to compare monthly sales and revenue per order. Pick
a region and a range of months to recalculate the whole board.

```json
{
  "title": "Sales overview",
  "filter": 2,
  "range": 0,
  "animate": true,
  "cards": [
    {"kind": "kpi", "title": "Revenue", "aggregate": "sum", "y": 1},
    {"kind": "kpi", "title": "Revenue per order", "aggregate": "ratio", "y": 1, "denominator": 3, "format": "usd"},
    {"kind": "area", "title": "Revenue by month", "x": 0, "y": 1, "aggregate": "sum", "wide": true},
    {"kind": "ranking", "title": "Top regions", "x": 2, "y": 1, "aggregate": "sum", "format": "usd"},
    {"kind": "heatmap", "title": "Regional sales", "x": 0, "group": 2, "y": 1, "aggregate": "sum", "format": "compact", "wide": true},
    {"kind": "table", "title": "Details", "wide": true}
  ]
}
```

## Layout rules

- Use one title and a list of 1–36 cards. Board and card titles must have
  1–100 characters, with no surrounding whitespace or control characters.
- Use an exact, unique column name such as `"y":"revenue"` in JSON or
  `y="revenue"` in Luau. Indexes start at 0 and work for duplicate names.
  The optional board field `filter` chooses the
  column for the filter buttons. Set `wide` to `true` on a card to request a
  full row.
- Set `"animate": true` in JSON or `animate = true` in Luau to animate KPI
  values and ranking bar widths when filtering. They settle in about a
  quarter of a second. Rankings show the new order and exact values
  immediately. The app draws each frame locally without rerunning SQL or
  Luau. Omit `animate` or use reduced motion for instant changes.
- Set the optional board field `range` to the column for an inclusive
  interval. The control follows the order in which distinct values first
  appear. Use `ORDER BY` in your query for ISO dates, month labels or fiscal
  periods. Drag either handle or choose exact endpoints from **Start of
  range** and **End of range**. **Reset this range** keeps category and
  drill-down filters. The slider appears when the column has at least two
  distinct values.
- `bar`, `line` and `area` require `x`. Supply a numeric `y` for each row,
  or group by `x` with `aggregate` set to `sum`, `avg`, `min` or `max`. The
  default `none` keeps the original row order. Order your query for time
  series. Check the caption for skipped values or omitted points.
- A `kpi` needs an aggregate and has no `x`. On charts and KPIs,
  `"aggregate": "count"` counts rows, including nulls. Omit `y` for counts.
- Use `"aggregate": "ratio"` on a KPI, ranking or heatmap to divide the
  sum of `y` by the sum of `denominator`. Both fields refer to columns.
  DBDelve recalculates the sums for the current selection, separately for
  each ranked category or heatmap cell. Only ratios accept `denominator`.
  A row contributes to both sums only if both values are usable numbers.
  If no pairs qualify, the denominator sums to zero or the result is outside
  the numeric range, the ratio is undefined. KPIs and heatmaps show a dash.
  Undefined cells cannot be selected and undefined categories drop out
  of the ranking.
- A `ranking` supports bar chart measures and ratios. It sorts the measures
  from highest to lowest and shows up to six entries. Click a bar to filter
  the board by that category.
- A `scatter` card plots numeric `x` and `y` pairs. A `line` card can
  use `group` to split up to six series by category. Order the query by
  `x` to draw periods in order. Missing values leave gaps.
- A `map` card uses longitude in `x` and latitude in `y`, or a single
  WKT geometry column in `x`. The map works offline. Street tiles use the
  same opt-in as the result map. Omit `aggregate` on scatter plots and maps.
- A `heatmap` needs two distinct columns, `x` across the top and
  `group` down the side. Supply an aggregate and numeric `y` or use `count`
  without `y`. The matrix shows the first 12 columns and eight groups in
  result order. Click a cell to apply both filters. A dash marks an empty
  cell. A zero is a measured value.
- Heatmap shading starts at zero by default. To see differences between
  similar values, set `"relative": true` in JSON or `relative = true` in Luau
  on the heatmap. The faintest and strongest tints then correspond to the
  smallest and largest visible absolute values. Positive and negative cells
  share one scale and use different colors. Filtering recalculates the scale,
  so compare the numbers across views. If the smallest and largest
  magnitudes display the same value after formatting, shading starts at zero.
- KPIs, rankings and heatmaps support an optional `format`. The default
  `number` uses grouped digits. Use `usd`, `eur` or `gbp` for currency symbols,
  `compact` for values like 1.25M, or `percent` to display 0.42 as 42%.
  Formatting affects only the display and never converts currencies.
- A `table` shows six rows and 12 columns per page. Use **Previous columns**
  and **Next columns** for wide results. Omit `x`, `y` and `aggregate`.
- A board accepts one to eight datasets sharing a budget of 2,000 fetched rows, 512 columns and 4 MiB of
  serialized data across all datasets. Each plot shows up to 256 points. Totals apply to the
  board rows in the current selection. For whole-table totals, aggregate in
  SQL before creating the board.

### Conversion rates

If one month has 2 orders from 10 visits and the next has 8 orders from
90 visits, selecting both months gives 10 orders from 100 visits, or 10%.
To compare rates by region and month, use a result with month, orders,
visits and region in that order. Click a region to narrow the KPI and
heatmap to that region, then click a cell to select one month.

```json
{
  "title": "Conversion",
  "cards": [
    {"kind": "kpi", "title": "Overall", "aggregate": "ratio", "y": 1, "denominator": 2, "format": "percent"},
    {"kind": "ranking", "title": "By region", "x": 3, "aggregate": "ratio", "y": 1, "denominator": 2, "format": "percent"},
    {"kind": "heatmap", "title": "By month and region", "x": 0, "group": 3, "aggregate": "ratio", "y": 1, "denominator": 2, "format": "percent"}
  ]
}
```

## Themes

Boards and charts follow the active theme, including a change between
light and dark while a tab is open. Set `tone` to `accent`, `positive`,
`warning` or `danger` on a board, an individual card or a chart. A card
inherits its board’s tone unless it has its own. For example,
`kpi {title="Overdue", aggregate="count", tone="warning"}` highlights
a count. Raw color values are rejected. The chat tool `get_theme` reports
the current theme and appearance, the selected light and dark themes
and whether DBDelve follows system appearance.

## Luau layouts

Choose **Copy Luau example** in the editor or paste this equivalent layout.
Luau is useful for generating repeated cards. The constructor `data_table`
creates a card of kind `table`.

```lua
return dashboard {
    title = "Sales overview",
    filter = 2,
    range = 0,
    animate = true,
    cards = {
        kpi {title = "Revenue", aggregate = "sum", y = 1},
        kpi {title = "Revenue per order", aggregate = "ratio", y = 1, denominator = 3, format = "usd"},
        area {title = "Revenue by month", x = 0, y = 1, aggregate = "sum", wide = true},
        ranking {title = "Top regions", x = 2, y = 1, aggregate = "sum", format = "usd"},
        heatmap {title = "Regional sales", x = 0, group = 2, y = 1, aggregate = "sum", format = "compact", wide = true},
        data_table {title = "Details", wide = true},
    },
}
```

Both formats accept up to 64 KiB of source and use the same layout checks.
A source starting with `{` is JSON. Other input runs as text in a fresh,
in-process Luau sandbox when you open, validate or apply the layout or
refresh a board. The only globals
are `dashboard`, `kpi`, `bar`, `line`, `area`, `scatter`, `map`, `ranking`, `heatmap` and
`data_table`. The program
can build a layout with local variables, arithmetic and loops. It has no
access to result rows, SQL, files, network or standard libraries.

The VM has a 2 MiB heap budget while executing. At function calls and loop
checkpoints, execution stops after 10,000 checks or 50 ms. The time limit
is checked at those points, so it is not a hard deadline for parsing or
rendering. DBDelve reads only the returned layout, with limited depth and
size.

## Ask an agent

### Start with a table or query result

On an agent-visible connection with schema sharing allowed, open the agent
panel and choose **Attach columns** for this message. Try “Build a dashboard
with revenue by month, a total and a region filter.” The attachment sends
column names and types. The agent can use separately enabled MCP tools or
tools from its own harness, which may share more data.

The agent can propose one fenced `dbdelve-dashboard` block containing JSON
or Luau. Review the source and choose **Open dashboard** to apply it to the
attached result. A fenced proposal leaves Luau inert until you open it.
If a reply has multiple dashboard blocks, DBDelve uses the last one.
An invalid final block displays an error. If you changed tabs,
return to the original result. If you fetched new rows, attach the new
result and ask again.

### Let the agent query a shared connection

On macOS or Linux, [set up database tools](install.md#agent-conversations)
and select the shared connection you want to use. Start a new chat and
click the database icon (**Use shared connections**) to enable access.
Access starts off and resets when you change providers. Leave
**Attach columns** off. Try “On the sales
connection, query revenue by month and region. Build a dashboard with a
total, a ranking and a regional heatmap.” Review database approval prompts
as usual. Query results can reach the agent’s provider.

With chat database tools enabled, the last 12 eligible `execute_sql`
reads stay available across messages. A read ends with a result ID or
the reason a snapshot was unavailable. With `preview: true` the agent
sees up to five sample rows while the dashboard can use all fetched rows.
MCP reads fetch up to 100 rows. Aggregate larger results in SQL and check
for a partial result before using a total.

The agent can call `render_dashboard` with `connection`, `result_ids`
in dataset order and `layout` containing a JSON or Luau string. DBDelve
checks the layout, applies the **Open tabs** policy and reports whether
the dashboard opened. The agent can correct an invalid layout using the
same IDs. The tool validates Luau in the local sandbox. It cannot supply
SQL or rows. Starting a new chat clears the IDs. Keep the original
connection selected and shared, with read access.

Fenced proposals also work. Review the SQL, row count and layout in the
panel and choose **Open dashboard**. Save a board before clearing the chat
or opening enough new proposals to expire the old ones.

### Combine up to eight queries

Try “Show monthly sales and returns by region on one dashboard. Use a
separate query for each, include a region filter and animate the totals.”
Both reads must come from the same active connection, database and schema
in the same chat. A fenced proposal shows each dataset’s SQL, row count and any
partial-result warning. Opening the dashboard uses those snapshots
without querying the database again.

The first line in the fence lists one to eight distinct IDs separated by spaces. For
example, suppose the first read returned `month, region, revenue` and the
second returned `region, returns`. The agent replaces both placeholders
below with the exact IDs from the tools.

```dbdelve-dashboard
result_id: <sales-id> <returns-id>
{
  "title": "Sales and returns",
  "filter": 1,
  "animate": true,
  "cards": [
    {"title": "Revenue", "kind": "kpi", "aggregate": "sum", "y": 2, "format": "usd"},
    {"title": "Returns", "kind": "kpi", "dataset": 1, "aggregate": "sum", "y": 1},
    {"title": "Monthly sales", "kind": "area", "aggregate": "sum", "x": 0, "y": 2}
  ]
}
```

The IDs stay in the chat. In the layout editor, use just the JSON or Luau.
The optional card field `dataset` starts at 0 in ID order. A card without
it uses dataset 0. Each card’s columns refer to that dataset alone.
In Luau the second card could be
`kpi {title="Returns", dataset=1, aggregate="sum", y=1}`.

Board-level `filter` and `range` use dataset 0. For multiple controls
use `"filters":[{"dataset":0,"filter":"region"},{"dataset":1,"filter":"sensor","range":"day"}]`.
Supply at most one entry per dataset. Selections also apply to
datasets where the same nonblank column name occurs exactly once on
both sides. Values must match exactly, including case. A narrowed range
matches the selected labels. Here, choosing a region filters both totals
even though `region` has a different column number in each read. Choosing
a month affects sales only. The app keeps each result separate, so it
doesn’t multiply rows by joining them. Use distinct SQL aliases when
unrelated columns happen to have the same name.

## Save and refresh

Choose **Save** to keep the layout and **all** board rows, including rows
hidden by the selection, in a local JSON file for this connection. Treat
that file as sensitive. Saving under the same title replaces the previous
board. Edit the title to keep a separate copy. The library holds up to
24 boards and 16 MiB per connection. Each refresh statement is limited to 128 KiB.

Saving a chart or board and refreshing a board require a matching saved
connection. If another window removed or changed that connection, you
can still view the rows already open in this window.

When every dataset came from an eligible read, **Save with refresh**
also stores each query, including any literal values. Review all SQL
first or choose **Save without SQL**. Reopen saved data through **Dashboard** →
**Interactive boards**. Opening the layout does not contact the database.
If a startup script ran when you connected, boards created from your grid
save snapshots only. A separate refresh connection would omit that script
and could resolve the same SQL differently.

After switching databases or schemas, wait for the switch to finish and
rerun the query before creating a refreshable board. If the switch failed,
reconnect or complete a new switch first.

To update a linked board, choose **Refresh**, review the SQL and choose
**Run query** or **Run all queries**. DBDelve checks the connection and
runs the reads separately from your editor. A changed column list requires
a new board. A refresh can fetch up to 2,000 rows per read, so a board
created from an MCP read may show more data after a refresh. If any read
fails or the combined results exceed the board limits, all original
snapshots remain in place. Save again to keep the updated rows.
