# Interactive dashboards

## Chart a result

Open **Chart** on a table preview or query result and choose **Bar**,
**Line**, **Area** or **Scatter**. Scatter needs two numeric columns.
For the other charts, DBDelve suggests a label column for X and a
different numeric column for Y. For a single column or
many repeated categories, it can suggest **Row count** instead. Counts use
up to 2,000 fetched rows and show the first 256 distinct categories.
Later occurrences of those categories still count. The chart reports
skipped rows. Select a numeric Y to plot the first 256 valid points
from up to 2,000 fetched rows in result order. You can select ID columns manually.

The count beside the title shows how much of the result the chart used.
Row counts skip category labels larger than 4 KiB. For totals across
a whole table, group and order the data in SQL first.

**Save snapshot** stores the plotted labels and values in a local JSON file
under the connection's query directory. These files can contain sensitive
data. Reopen the dashboard from the chart icon in the title bar. You can
collect snapshots from different queries on the same connection, up to
24 per target. Removing a connection also removes its snapshots. To
update a chart snapshot, run the query again and save a new snapshot.

## Build an interactive board

Choose **New board** to open a dashboard tab alongside queries and grids.
Switching tabs keeps each dashboard’s filters, history and fetched rows.
The command palette has **New dashboard from these rows** and
**Saved dashboards…** too.
Save a board before closing its tab if you want to keep it. The starter
skips `id` and `*_id` when choosing measures. Open **Edit** to see the column numbers, change
the layout and choose **Apply changes**. Pick Europe and Asia to see both regions. Use **More**
for additional values. Choose December on another column to see December
orders from either region. Click a selected value marked **×** to remove
only that value. A chart’s **Drill down** menu narrows its column to one value. Choose **All** beside the region buttons
to see every region in December. This clears only the named column across
linked datasets and keeps the date range and other filters. To reset the
entire board, use **Clear all filters** beside the history arrows.

Use **Tab** to reach **Drill down** on a chart, ranking, heatmap or
interactive drawing. Press **Enter**, choose an entry with the arrow
keys and press **Enter** again. **Escape** closes the menu. Drawing
choices identify the shape number, column and value. Repeated shapes
with the same action share an entry.

**Partial data** means at least one input was capped or stopped. A total
covers the available rows only. For JSON boards the warning follows the
affected dataset. Luau can mix sources in any card, so the warning appears
across that dashboard, including custom drawings. **Skipped** counts cells
or rows the card could not measure. **Invalid numeric input** means a Luau
conversion of a non-null value failed. Check the source before relying on
these numbers. For larger results, calculate totals in SQL before fetching.

Use the **Back** and **Forward** arrows beside the dashboard title to revisit
your last 32 filter changes. One click on a heatmap cell sets both dimensions
in a single step. Dragging a range handle also counts as one step. After
going back, changing a filter starts a new path. Navigation uses the current
results locally and never runs SQL. Layout changes keep compatible filters
and their history. If **Undo** removes a dataset, a linked selection stays
on a remaining dataset with the same unambiguous column name and exact
value. Steps that become identical collapse into one. A successful refresh
keeps the dashboard ID, layout undo history and matching filter values,
including range endpoints and filter navigation. Missing selections clear.
A missing range endpoint resets that range. Live editing turns off so you
can review the new rows before sharing them. Loading starts a new history.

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
  full row. For finer control use `span` from 1 to 12 in a 12-column grid.
  Spans fill the row below 560 pixels of available width. Set `height`
  to request a minimum of 96–800 pixels. A `section` is a full-row heading.
  A `text` card takes a `body` of 1–2,000 characters, including line breaks.
- Charts fade and rise into place when you open a dashboard. Changing
  a filter keeps charts in place while the new results fade in.
  KPI values and ranking bars also ease toward their new values. Rankings
  show the new order and exact labels immediately. Animation frames never
  rerun SQL or Luau. For instant changes, set `"animate": false` in JSON
  or `animate = false` in Luau. Turning off **Settings > Appearance > Use animations**
  overrides the board. The app reads the system reduced-motion
  preference at launch on macOS and Windows. On Linux it follows changes
  when the desktop portal reports them. Reduced motion also skips the
  chat composer's entrance and focus transitions.
- Set the optional board field `range` to the column for an inclusive
  interval. The control follows the order in which distinct values first
  appear. Use `ORDER BY` in your query for ISO dates, month labels or fiscal
  periods. Drag either handle or choose exact endpoints from **Start of
  range** and **End of range**. **Reset this range** keeps category and
  drill-down filters. The slider appears when the column has at least two
  distinct values.
- `bar`, `line` and `area` require `x`. Supply a numeric `y` for each row,
  or group by `x` with `aggregate` set to `sum`, `avg`, `min` or `max`. The
  default `none` keeps the original row order for categories. Lines with
  ISO dates (`YYYY-MM-DD` or `YYYY-MM`) sort chronologically and use elapsed
  days for spacing. A missing day breaks the line. If all dates are month
  starts, a missing month breaks it instead. Use month starts for monthly
  series. Other labels follow query order.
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
  from highest to lowest. Use `limit` for 1–36 entries (default 6). Click a bar to filter
  the board by that category.
- A `scatter` card plots numeric `x` and `y` pairs. Use `group` to color
  up to six series and click a legend entry to filter the board.
  For example, use `scatter {title="Sensors", x="temperature", y="pressure", group="site"}`.
  A `line` card can
  use `group` to split up to six series by category. Order the query by
  `x` to draw periods in order. Missing values leave gaps.
  A `bar` with `group` and an aggregate places up to six series side by
  side. Set `stacked` to true to stack them, with positive and negative
  values on opposite sides of zero.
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
- A board accepts one to eight datasets and 512 columns in total. Grid
  snapshots keep all fetched rows. Agent previews default to 2,000 and
  can reach 100,000 per approved read with 4 MiB across the board.
  Lines, areas and scatter plots use the selected rows.
  Dense lines and areas retain the first, lowest, highest and last values
  in each screen column while drawing. Hover and exports use the full data.
  Single lines above 256 points omit dots. Bars show up to
  256 categories. Dense scatter plots use smaller dots. Totals apply to the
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
a count. Raw color values are rejected. The MCP tool `get_theme` reports
the current theme and appearance, the selected light and dark themes
and whether DBDelve follows system appearance.

## Luau layouts

Chat examples, dashboard previews and the source editor use the active
theme’s syntax colors. The editor switches between JSON and Luau as you
paste or edit a layout. Highlighting never runs the script.

You can write a layout by hand. Open **Edit**, type or paste JSON or Luau
and choose **Apply changes**. **Open script…** loads a `.luau` or `.json`
file of up to 64 KB into the editor. It replaces the text there, nothing
runs until you apply it and Undo brings the old text back. DBDelve keeps no
link to the file, so open it again after editing it elsewhere.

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

Both formats accept up to 64 KiB of source. A source starting with `{` is
JSON. Use Luau when the dashboard needs to compute a measure, take a
different shape after a selection or draw a chart of its own.

### Monthly revenue by region

Use the [monthly revenue dashboard](examples/monthly-revenue.luau) with
one row per order. The script groups ISO order dates into calendar months
and calculates each region’s revenue in USD.

```sql
SELECT ordered_at, region, amount
FROM orders
ORDER BY ordered_at, region
```

Open **Chart**, choose **New board**, then paste the Luau into **Edit**
and apply it. Pick a region to recalculate revenue, order count, average
order value, monthly lines and regional totals. A missing month leaves a
gap. If the orders exceed the snapshot budget, aggregate in SQL and compute
average order value as total revenue divided by total orders.

### A clickable order breakdown

Run this example in SQLite, open a new board and paste the
[order status dashboard](examples/order-status.luau) into **Edit**.

```sql
SELECT 'Delivered' AS status, 58 AS orders
UNION ALL SELECT 'Transit', 27
UNION ALL SELECT 'Delayed', 10
UNION ALL SELECT 'Returned', 5
```

Switch **Ring** off to see a pie. Click a slice or its label to isolate
a status, then go back to restore the full breakdown. The ring’s center
stays empty, so a click there leaves the selection alone.

### Try the sensor dashboard

Run this query in the [SQLite demo database](../dev/sqlite/001-dbdelve-demo.sql).
It returns one reading per sensor per six-minute cycle. Set the query
row limit to at least 720 to include all 30 cycles.

```sql
SELECT 1 + (id - 1) / 24 AS cycle, sensor, temperature_c, pressure_kpa,
       CASE WHEN healthy THEN 0 ELSE 1 END AS fault
FROM measurements
WHERE id BETWEEN 1 AND 720
ORDER BY id
```

Choose **New board → Edit**, paste the [sensor dashboard](examples/sensor-dashboard.luau)
and choose **Apply changes**. Each of the 24 traces uses the same temperature
scale. Select the bar beside **sensor-03**. The summary changes from 6 faults
in 720 readings to 1 in 30. The drawing now shows that sensor's readings
with individual tooltips. Turn off **Show readings** to hide the point
markers. The line below recomputes the three-cycle moving average. Use
**Back** to retrace your selections without querying again.

### Calculate from filtered data

`rows(0)` returns a read-only array of visible rows from dataset zero.
Use one-based Luau positions inside it. For example, `rows(0)[1][2]` reads
the second column of the first visible row. `row.sensor` and
`row["sensor"]` use the exact unique name. Values are strings or `nil` for
SQL NULL. `num(v)` accepts a finite number or up to 256 bytes of numeric
text and otherwise returns `nil`. A nonzero decimal too small to
represent as a number also returns `nil`, so it cannot count as a zero
in an average. Both cards and `num` read `12%` as 0.12. They accept
a leading $, £ or € and comma groups of three with a decimal point,
such as `-$1,234.56`. Ambiguous `1,234` and decimal commas are rejected.
Use SQL to normalize amounts and currencies before adding them.

```lua
local values = {}
for _, row in rows(0) do
    local c = num(row.temperature_c)
    values[#values + 1] = {row.sensor, c and (c * 1.8 + 32)}
end
local temps = series({"sensor", "fahrenheit"}, values)
return dashboard {
    title = "Temperature", filter = "sensor",
    cards = {
        ranking {title="Peak °F", data=temps, x="sensor", y="fahrenheit",
                 aggregate="max", limit=12, span=7},
        data_table {title="Readings", data=temps, span=5},
    },
}
```

Use `data` in place of `dataset` on any card. A series has `columns` and
`rows`. Give columns unique, trimmed names of 1–100 characters. The
card's column references still use exact names or zero-based positions.
Reusing the same series on multiple cards counts once against the
separate combined allowance of 2,000 computed rows, 512 columns and
4 MiB serialized. A calculated category can filter original data when
its unique column name and exact value match a source cell.

Grouped sums and averages, running totals, moving averages and the Other row
use the same compensated addition as dashboard totals.

| Function | Result |
| --- | --- |
| `group_by(rows(0), "sensor", "temperature_c", "avg")` | Two columns named `key` and `value`, in first-seen order. Accepts `sum`, `avg`, `count`, `min` or `max`. SQL NULL keys form their own group. Count with a measure counts non-null cells. Omit the measure to count all rows. Other operations keep groups with no numeric cells and return null for their value. |
| `running_total(s)` | First column and cumulative sum of the second. |
| `moving_average(s, n)` | Null for the first n − 1 positions. Then average the last n rows, skipping missing numbers within each full window. |
| `period_change(s)` | Fractional change, `(current - previous) / abs(previous)`. A rise from −10 to −5 gives +0.5. Missing or zero baselines give a null. |
| `top_n(s, n)` | Largest n values in descending order, then an Other row summing the remainder. If an input already uses that name, the remainder uses the first available label starting at Other (2). |

### Work with dates, numbers and labels

- `parse_date(text)` returns a table with numeric `year`, `month` and `day`.
  Use ISO `YYYY-MM-DD` or `YYYY-MM` (first day). Invalid dates return `nil`.
  `date_bucket(text, unit)` returns the first date of the `day`, `week`
  (Monday), `month`, `quarter` or `year` as `YYYY-MM-DD`.
- Use `floor(x)`, `ceil(x)`, `round(x)` (ties away from zero), `abs(x)`,
  `min(a,b)`, `max(a,b)`, `sqrt(x)` and `log(x)` (natural logarithm).
  Convert cell text with `num` first. Invalid roots and logs give `nil`.
- `format_number(10/3)` returns `3.33`. The optional second argument takes
  the same formats as KPI cards. `substring(text, first, last)` uses
  one-based Unicode character positions, inclusive, in text up to 4 KiB.
  Omit the last position to keep the rest.
- `sort(list)` returns a stable ascending copy of numbers or text (up to
  256 bytes per key). Use `sort(list, column, true)` for descending order
  by row field or one-based column. Text sorts lexically. Use a single key
  type with no missing values.

### Draw a card

`draw {title="Distribution", shapes=marks}` accepts an ordered array of
shape tables. Coordinates are percentages from the top left, from 0 to
100. `scale(value, low, high, first, last)` maps a number linearly, with
optional output endpoints defaulting to 0 and 100. Reverse the endpoints
for a vertical scale. Equal input endpoints give the output midpoint.

| `kind` | Required fields |
| --- | --- |
| `rect` | `x`, `y`, positive `w` and `h`, all edges in bounds |
| `line` | `x`, `y`, `x2`, `y2` for distinct endpoints |
| `path` | `points={{x,y},{x2,y2},...}` with at least two points |
| `polygon` | `points` as for a path, with at least three points. The last point joins the first. |
| `diamond` | `x`, `y`, `w`, `h` of the enclosing rectangle |
| `circle` | `x`, `y`, positive `r` up to 100 percent of the shorter side |
| `ellipse` | Center `x`, `y` and positive radii `rx`, `ry` as percentages of width and height |
| `arc` | Center `x`, `y`, radius `r` as for a circle, and angles `start`, `finish` |
| `sector` | The same fields as an arc. Optional `inner` radius from zero up to but excluding `r` cuts a hole for a ring. |
| `text` | `x`, `y`, single-line `label` |
| `axis` | Horizontal or vertical endpoints as for a line, plus distinct numeric `start` and `finish`. The `axis {...}` helper sets the kind. |

Angles are degrees clockwise from the right.
Use a positive or negative sweep of up to one turn. For a gauge across
the upper half use `start=180, finish=360`.

Areas are solid by default. Use `fill=false` for outlines or `fill=true`
to close and fill a path with at least three points. A `stroke` sets
the outline or line width in pixels (positive, up to 24). Lines, arcs,
paths, axes and unfilled areas default to 2 pixels. Set `stroke_tone` for
a contrasting border. Use `opacity` above 0 and up to 1 on any shape.

```luau
draw {title="Target band", shapes={
    {kind="polygon", points={{5,60},{50,20},{95,35},{95,65},{50,50},{5,90}},
     opacity=0.25, tone="positive"},
    {kind="path", points={{5,75},{50,35},{95,50}}, stroke=3},
    {kind="ellipse", x=50, y=35, rx=4, ry=8, fill=false, stroke_tone="warning"},
}}
```

A shape can include a theme `tone` and a single-line `tooltip`. A clickable
shape also gives a source column in `filter` and the exact visible string
in `value`. For example, use
`{kind="circle", x=30, y=50, r=5, tone="warning", tooltip=row.sensor, filter="sensor", value=row.sensor}`.
Rust applies this selection like any other filter. Shape strings have a
200-character limit. Each shape accepts only the documented fields, up
to 16. A board can return up to 2,000 drawing primitives. Each path or
polygon edge costs one, including the closing edge. A diamond costs four.
Curves use one segment per five degrees, rounded up. An ellipse costs 72.
Sectors include two radial edges and any inner curve. For fills, keep the
number of edge crossings at or below the number of vertices. An axis costs 11 for
its line, five ticks and five labels.

### Interactive controls

Declare controls at the top of a Luau script. Each call returns the current
value. For example, choose a column and optionally smooth its daily totals.

```luau
local metric = select_control {
    id = "metric", label = "Metric", options = {"revenue", "orders"}, default = "revenue"
}
local window = slider_control {
    id = "window", label = "Average over", min = 1, max = 30, step = 1, default = 7
}
local smooth = toggle_control {id = "smooth", label = "Smooth", default = true}
local daily = group_by(rows(0), "day", metric, "sum")
if smooth then daily = moving_average(daily, window) end
return dashboard {title = "Daily totals", cards = {
    line {title = metric, data = daily, x = "key", y = "value"}
}}
```

Use up to eight controls with unique IDs. IDs, labels and options are
trimmed, single-line strings of 1–100 characters. A select needs 1–50
distinct choices and a default among them. A slider needs finite numbers,
`min < max`, a positive step and a default inside the range. A toggle
returns a boolean. JSON layouts have no script controls.

Tab to a control and use the arrow keys for a slider, Space for a switch,
or open a list and choose an option with the keyboard. **Back** and
**Forward** include control changes. One drag counts as one change.
**Reset** clears filters and restores defaults. Reopening a saved board
also starts at the defaults.

Keep the same control IDs, kinds and order across selections. Options can
follow visible rows. If a value becomes invalid, the same call returns its
default. Layout edits retain valid values with matching IDs and kinds.
With Live editing enabled, `inspect_dashboard` reports each control and
its current value. Agents can inspect selections but cannot set them.

### Execution and errors

DBDelve runs a fresh sandbox on a worker when you open a board, apply
a script, refresh data or change filters or controls. Scrolling, animation and theme
changes reuse the drawing. Fast filter changes supersede older runs.
Keep filter and range definitions stable across selections. Scripts
receive data but have no SQL, file, network, host object or standard
library access. A script cannot issue queries or return event handlers.

The VM has a 16 MiB heap limit. It checks elapsed time at function calls,
loop backedges and during extraction. It stops after 250,000 interrupt
checks or 250 ms at a checkpoint. Rendering runs outside this cooperative
time budget. Invalid cards show their own errors while
valid cards remain usable. Syntax errors, execution failures and invalid
board-level fields show a board error. Change a control back or edit and apply again to retry.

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

On macOS or Linux, [set up database tools](ai.md#connect-a-database)
and select the shared connection you want to use. Start a new chat and
choose that same connection from **No database** in the composer.
Access starts off and resets when you change providers. Leave
**Attach columns** off. Try “On the sales
connection, query revenue by month and region. Build a dashboard with a
total, a ranking and a regional heatmap.” Review database approval prompts
as usual. Query results can reach the agent’s provider.

With chat database tools enabled, the last 12 eligible `execute_sql`
reads stay available across messages. A read ends with a result ID or
the reason a snapshot was unavailable. With `preview: true` the agent
sees up to five sample rows. Eligible previews normally keep up to 2,000
rows locally per dataset on built-in PostgreSQL, MySQL, MariaDB, SQL Server,
SQLite and DuckDB connections. Other drivers, including SSH files and
plugins, and ordinary agent reads fetch up to 100 rows.

For detailed plots the agent can request `preview_rows` from 1 to 100,000.
Over 2,000, DBDelve asks even when reads are automatic. Review the exact SQL,
the agent’s reason and the estimated working memory. **Allow once** applies
only to this read. **Keep 2,000** runs it with the default cap. **Use
aggregation** rejects the original and asks the agent to group the data in SQL.
**Deny** cancels it. More rows use memory and slow plotting, especially above
10,000. Prefer database aggregates when you need trends or totals.

DBDelve checks memory before an extended fetch. Low or unknown headroom
restores the default cap. Agent previews and live editing have a 4 MiB
combined data budget and a 512-column limit. When a preview exceeds the byte
budget, DBDelve keeps as many complete rows as fit, in order, and tells the
agent how many it kept. If even one row is too large, aggregate in SQL.
Manual refresh settings never change an agent's permission.

A chart that draws a mark for each row says how many, such as “First 2,000
rows · 1,990 points” when ten had no usable value. Totals, averages, rankings
and heatmaps show no count, since the query may already have grouped the
data and its row count says nothing of the size of the underlying table. The
count above the cards covers the rows the board holds. Partial and skipped
warnings appear on every card they affect.

The agent can call `render_dashboard` with `connection`, `result_ids`
in dataset order and `layout` containing a JSON or Luau string. DBDelve
checks JSON, applies the **Open tabs** policy and reports whether the tab
opened. For Luau, DBDelve first runs a sandbox test using only the cells
sent to the agent, including any clipping. The reply gives the sample size
and any errors. A script failure lets the agent retry with the same IDs.
If only individual cards fail, you can still review the proposal at the end
of the turn. A larger dataset can change the result.

Even with **Auto-approve**, only **Open dashboard** opens the tab and runs
the script on the full snapshot. If that run fails or a card has an error,
**Ask agent to fix** copies the layout and errors into the current chat’s
composer. Review and edit the draft before sending. Errors can include
values from rows the agent has never seen. Starting a new chat clears the
IDs and removes this action. Keep the original connection selected and
shared, with read access.

Fenced proposals skip the sample test. Review the SQL, row count and layout in the
panel and choose **Open dashboard**. Save a board before clearing the chat
or opening enough new proposals to expire the old ones.

### Edit an open dashboard with an agent

With the MCP server on, select the shared connection and open the
dashboard. Live editing supports up to 100,000 rows per dataset and 4 MiB
combined. Undo and redo preserve access to rows already shared under the
current grant. Restoring other rows turns sharing off.

Choose **Live editing** in that tab and confirm once. In chat,
choose the dashboard’s connection in the composer and try “Add a seven-day moving average to
this dashboard. Keep my filters and the existing cards.” A connected
external MCP client can do the same. You can grant access to a saved board
after reopening it, even if the original query result IDs have expired.

**Only share a snapshot that connected agents may read.** The grant
covers all connected agents with access to that connection. They can
inspect the layout, columns, displayed results, errors and filters. An
agent can use a Luau edit to display values from snapshot rows. These
values can reach the provider. DBDelve does not send a screenshot, raw
row dump or refresh SQL through the inspection tool. The grant includes
running revised Luau locally without another prompt. It does not grant
database access for new queries, saving or refreshing.

1. `list_dashboards(connection)` returns shared tabs and marks the active
   one. In-app chat includes the active shared dashboard ID and revision
   when database tools are enabled and no grid is attached.
2. `inspect_dashboard(connection, dashboard_id)` returns the full layout,
   an opaque revision, source and computed column metadata, filters and
   card results. A projected card has passed local evaluation. It can be
   off screen, and a map can still be loading. A draw card’s `drawing`
   status stays `unmeasured` until it paints. Once measured, width and
   height are in logical pixels. `overlapping_text`, `clipped_text` and
   `tiny_marks` identify up to 16 zero-based shape indexes each, including
   axis labels and marks below two pixels. These checks use the last
   painted card bounds and send no image.
3. `update_dashboard(connection, dashboard_id, revision, layout)` supplies
   a complete replacement JSON or Luau source string. Existing source
   datasets keep their indexes. Optional `result_ids` append snapshots
   from that agent’s own session, within the same combined limits. An
   appended snapshot without a repeatable query disables refresh for
   the combined board. The tool returns the new revision, card results
   and a `changes` summary. Added and changed cards use the new zero-based
   indexes. Removed cards use the old indexes. The menu beside **Undo**
   shows these cards by name. Matching uses the card definition first,
   then the title. A rename appears as a removal and an addition.

One update can run per tab. Invalid edits and outdated revisions leave
the current dashboard intact. Inspect again after a conflict. **Undo**
and **Redo** step through up to 24 layout changes in the tab, including
added datasets. Filter navigation uses **Back** and **Forward**. Save
explicitly to keep changes on disk. Turn off **Live editing** in the tab
to stop access. Closing the tab, switching databases or schemas, hiding
the connection, disconnecting agents or denying schema, read or open-tab
access also ends the grant.
Refreshing preserves layout history and ends the grant. Opening a saved
snapshot starts a new history and requires a new grant.

Inspection abbreviates column names, types, selected values, captions and
errors longer than 160 characters. Use the column index if a name was
clipped. Above 512 KiB, inspection drops optional detail and flags the
omission. Lists and update reports have a 96 KiB budget. A large update
can return a summary with the revision. IDs and revisions are strings up
to 128 bytes.

### Use an external MCP client

[Connect the client](mcp.md#connect-an-external-client) to a running DBDelve
on macOS or Linux. Restart an older MCP process after updating. The client
can call `get_theme`, then `execute_sql` with `preview: true` to obtain
result IDs for `render_dashboard` or `update_dashboard`. Ordinary external
queries do not retain dashboard results. Each external session keeps its last 12 eligible preview results.
DBDelve retains up to eight sessions. A ninth displaces the session that
last received a preview longest ago. Each process can
reuse only its own IDs, on the same active shared connection, database
and schema. Restarting the client ends that session.

The same Luau sample test runs before any approval. Script errors return
immediately. Otherwise the client waits while you review the source and
any sample card errors in DBDelve. Opening, dismissing and expiry all
return the sample report. Disconnecting withdraws the request. The client
can have its own permission prompts.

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

## Export a dashboard

Open **Export** in the dashboard toolbar. Choose **Dashboard as HTML** for
a single file that opens offline in a browser. Use **Jump to a card** to
navigate, search the text or print the report. On narrow cards, select
**Enlarge chart** to read fine details and scroll horizontally. The snapshot summarizes the first 12 filter selections, counts any
remaining selections and lists the control settings.
It contains no scripts, refresh queries or live database connection.

Choose **Dashboard as SVG** for a scalable illustration or **Dashboard as PNG**
for a raster image. All three formats include every card, including those
below the viewport, and warn about partial data. Tables show their current
page of rows and columns. Maps fit the filtered geometry without street tiles.
Long labels may be shortened. HTML and SVG include drawing tooltips.
Review the displayed data and tooltips before sharing.

For CSV, choose a card by name. The menu shows the number of rows and
columns. The file contains the card’s **filtered input rows and all their
columns**, including columns the chart does not draw. A calculated card
exports its computed dataset. Table paging does not limit the CSV. Notes
and drawings have no tabular export. CSV writes NULL as an empty field.
Review the data before sharing or opening untrusted values in a spreadsheet.

All exports capture the current selection before opening the save dialog.
No export runs SQL or Luau again or shares the file with an agent.

## Save and refresh

A dot on a dashboard tab marks unsaved work. New dashboards, edits, new
datasets and refreshed rows need saving. Exploring filters and controls does not change
a saved snapshot. Closing a tab, disconnecting, changing the connection
target or quitting asks about each unsaved dashboard. **Save snapshot**
stores a local copy with all its rows, without refresh SQL. A name already
in use gets a numbered suffix. Cancel and choose **Save with refresh** on
the board to preserve the query instead. Apply unfinished source edits
before saving. Removing the connection also removes its library.

Saved boards left open come back as tabs when you restart. DBDelve reads a
board's rows only when you first show its tab, and runs no SQL to do it. A
board reopens as you last saved it, with its filters and controls at their
defaults. Disconnecting closes a connection's boards, so those stay closed.

DBDelve does not write unsaved dashboard rows to disk for automatic
recovery. Save a board before restarting to get it back.

Choose **Save** to keep the layout and **all** board rows, including rows
hidden by the selection, in a local file for this connection. Treat
that file as sensitive. Saving under the same title replaces the previous
board. Edit the title to keep a separate copy. The library holds up to
24 boards per connection. Each refresh statement is limited to 128 KiB.

Existing libraries still open. The original and version 2 files keep their
16 MiB combined budget. Larger snapshots, grid pages and boards with a
different refresh limit use individual version 3 JSON Lines files. The library reads
only their summaries until you open a board. Older builds cannot see these
files. Replacing or deleting an older board removes its original entry.
If two versions use the same name, the library labels them separately.
A title computed after filtering does not rename the saved board.

Saving a chart or board and refreshing a board require a matching saved
connection. If another window removed or changed that connection, you
can still view the rows already open in this window. If another window
reuses the connection name for a different target, **Remove connection**
in the old window checks the saved target and refuses to delete the
replacement or its saved queries and dashboards.

When every dataset came from an eligible read, **Save with refresh**
also stores each query, including any literal values. Review all SQL
first or choose **Save without SQL**. Scroll through the numbered
datasets to review each statement. Reopen saved data through **Dashboard** →
**Interactive boards**. Opening the layout does not contact the database.
If a startup script ran when you connected, boards created from your grid
save snapshots only. A separate refresh connection would omit that script
and could resolve the same SQL differently. Boards created from a grid on a
temporary DuckDB connection, and database files over SSH, also save snapshots
only. A board an agent draws from shared data files can be refreshed while
those files stay shared.

After switching databases or schemas, wait for the switch to finish and
rerun the query before creating a refreshable board. If the switch failed,
reconnect or complete a new switch first.

To update a linked board, choose **Refresh**, review the SQL and choose
**Run query** or **Run all queries**. DBDelve checks the connection and
runs the reads separately from your editor. A changed column list requires
a new board. If a read or a scripted card fails, the original snapshots remain in place.

Choose a preset, **Custom…** or **No limit** just as in the editor and grid.
The choice applies to the next refresh of each dataset. A board made from
the grid starts with its current limit. A board from an agent starts at
2,000 even after a larger one-time preview. Save to keep the choice and rows.
Changing the limit stops auto-refresh. Refreshing a grid page starts at the
first row of the reviewed query.

**No limit** keeps every row returned by the query, including results above
100,000 rows or 4 MiB. A LIMIT in your SQL still applies. More rows use
more memory and disk space. For trends or totals, group in SQL. Cancel a
refresh to keep your current data. If memory becomes low or cannot be checked
during an extended read, DBDelve stops the refresh and keeps the old rows.
The script sandbox, computed series and individual chart display limits
still apply.

### Refresh on a timer

In **Refresh**, review every read and open **Run once**. Choose 10 seconds,
30 seconds, 1 minute, 5 minutes or 15 minutes, then **Start auto-refresh**.
The first read runs immediately. The next interval starts when the previous
refresh finishes. A hidden tab skips its turn and waits for the next one.
Dragging a range or control slider also skips a turn. There is no backlog.
Click **Stop** to end the schedule. All queries in a refresh already underway
can finish.

The timer belongs to this open tab. It stops when you open Edit, change
the layout, request live editing, remove the refresh SQL or close the tab.
A failed refresh or a changed connection, database or schema also stops
the timer. Review the queries again to restart it. Saving and reopening
a board never starts a timer, and exported files stay offline.
