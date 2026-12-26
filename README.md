# DBDelve desktop demos

**[Watch the 30-second portrait demo on a phone](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/phone.mp4)**

A cropped view of the real Codex session with a scripted local model. Europe is the middle heatmap row.

## Month ranges and revenue per order

[Watch both handles move and combine with a ranking selection](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/range.mp4) · [Luau source](range.luau)

![Sales overview with range handles](range.png)

Dragging to July through September and choosing Europe leaves $28,920 and 346 orders. Dividing these totals yields $83.58 per order.

![Europe for July through September](quarter.png)

All recordings use synthetic sales data. Click a video link to play or download the MP4. Each screenshot opens separately.

## Agent dashboards

[Watch Codex open a dashboard and filter it by region and month](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/codex.mp4) · 32 seconds

![Tokyo Night Glass dashboard showing revenue by month and region](glass.png)

[Watch OpenCode refresh the dashboard after a new sale](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/opencode.mp4) · 33 seconds

![Saved board reopened in DBDelve Dark with 37 rows](dark.png)

[Watch Claude Code build the board and inspect its source rows](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/claude.mp4) · 34 seconds

![Light Glass source table after filtering to Europe](table.png)

[View the proposal](proposal.png) or [read the Luau layout](sales.luau).

The installed ACP harnesses used local scripted model responses. DBDelve performed the actual MCP calls, permission checks, SQLite reads and rendering. The Claude Code and OpenCode captures preceded adjustments to chart spacing and ranking colors.

## SQLite plan guidance

[Watch the plan change](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/plan.mp4) · 26 seconds

![SQLite reports a scan and temporary sort](plan.png)

An external test connection added an index on region and descending revenue. After the read refreshed the schema cache, SQLite used a covering index. The application made no schema changes.

![The same query using a covering index](indexed.png)
