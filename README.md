# DBDelve desktop demos

## Dashboard menus during refresh

[Portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/menus.mp4) · [Dark](menus-dark.png) · [Tokyo Night Glass](menus-glass.png) · [Luau layout](menus.luau) · [Decisions](decisions.md#dashboard-menus-during-refresh)

In the Dark demo, choose December through **More** and refresh both queries. A temporary lock on the synthetic SQLite database makes the read fail. December stays selected with $52,400 in revenue. **More** is available again and selecting November updates the linked charts to $46,900 in revenue and $55.56 per refunded item.

The desktop recording uses the installed OpenCode ACP adapter, DBDelve MCP and scripted local model responses. The charts use the actual query results.

In Tokyo Night Glass, Codex ACP used the same local model script. [Drill down](menus-glass.png) from Monthly revenue to [June](menus-june.png). Both datasets show three rows, with $30,300 in revenue and $115 per refunded item.

## Linked chart history

[Watch Back and Forward on a phone](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/linked-history.mp4) · [Europe in October](linked-history.png) · [Luau source](scale.luau)

Select Europe in the refunds ranking. October revenue changes from $40,800 to $12,240. Back restores all three regions. Forward restores Europe across both queries. The MCP audit stayed unchanged during these actions.

This portrait cut follows the controls, refunds and gross revenue from the same desktop frames. It uses the Dark theme and synthetic SQLite data from the OpenCode demo below.

## Scoped dashboard filters

[Watch the portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/scope.mp4) · [Dark](scope-dark.png) · [Tokyo Night Glass](scope-glass.png) · [Luau source](scale.luau) · [Design choices](decisions.md#scoped-dashboard-filters)

Narrow the date range to Q4 and choose October in Asia Pacific. Revenue is $6,528. Click **All** beside region to compare October across all three regions ($40,800). The **Clear all filters** icon restores the full year ($377,200). Click **Back** to revisit October.

| DBDelve Dark | Tokyo Night Glass |
| --- | --- |
| ![Dark dashboard](scope-dark.png) | ![Glass dashboard](scope-glass.png) |

These desktop runs used synthetic SQLite data, DBDelve MCP and scripted local model responses.

## Relative heatmaps

[Watch the portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/scale.mp4) · [Dark](scale-dark.png) · [Tokyo Night Glass](scale-glass.png) · [Luau source](scale.luau) · [Design choices](decisions.md#relative-heatmaps)

The annual revenue per order ranges from $77.23 to $102.07. Narrow the range to Q4 and the heatmap key changes to $88.24 through $90.15. Compare the printed numbers across views because the colors rescale.

| DBDelve Dark | Tokyo Night Glass |
| --- | --- |
| ![Dark heatmap](scale-dark.png) | ![Glass heatmap](scale-glass.png) |

These desktop runs used synthetic SQLite data, DBDelve MCP and scripted local model responses.

## Dashboard filter history

[Watch the portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/history.mp4) · [Dark](history-dark.png) · [Tokyo Night Glass](history-glass.png) · [Luau source](ratios.luau) · [Design choices](decisions.md#dashboard-filter-history)

Drag the date range to Q4 and click the October cell for Asia Pacific. Back restores the quarter for all three regions. Forward selects the same month and region again. The arrows use local results and keep up to 32 changes on this board.

| DBDelve Dark | Tokyo Night Glass |
| --- | --- |
| ![Dark dashboard](history-dark.png) | ![Glass dashboard](history-glass.png) |

The desktop runs used synthetic SQLite data and real DBDelve MCP calls with scripted local model responses.

## Revenue per order and refunds per item

[Watch the portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/ratios.mp4) · [Dark](ratios-dark.png) · [Tokyo Night Glass](ratios-glass.png) · [Luau source](ratios.luau) · [Design choices](decisions.md#grouped-rates)

The ranking divides each region's total refunds by the number of refunded items. The heatmap divides revenue by order count in each month and region. Both use the same ratio calculation as the summary cards. Clicking a mark filters both results locally.

| Full year | October to December |
| --- | --- |
| ![Dark dashboard](ratios-dark.png) | ![Glass dashboard](ratios-glass.png) |

The desktop runs use synthetic SQLite tables, real DBDelve MCP calls, installed ACP adapters and scripted local model responses.

## Regional rankings

[Watch the 24-second portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/ranking.mp4) · [Dark in Q3](ranking-dark.png) · [Tokyo Night Glass in Q4](ranking-glass.png) · [Luau source](linked.luau) · [Design choices](decisions.md#motion-in-rankings)

Asia Pacific moves from third to first as the date range changes. Selecting its Q4 bar filters both saved results locally to three rows each.

| July to September | October to December |
| --- | --- |
| ![Dark dashboard](ranking-dark.png) | ![Glass dashboard](ranking-glass.png) |

OpenCode and the Codex adapter used scripted local model responses and real DBDelve MCP calls against synthetic SQLite data. The video uses cropped desktop footage from OpenCode. Software rendering can skip intermediate frames. A separate GPUI test checks how bar widths change over time and verifies reduced motion.

## Agent panel

**[Watch the 31-second portrait walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/panel.mp4)**

[All five providers](providers.png) · [Dark](panel-dark.png) · [Tokyo Night Glass](panel-glass.png) · [Light Glass](panel-light.png) · [Design decisions](decisions.md)

| Codex with shared connections | Claude Code | Plain chat with DBDelve tools off |
| --- | --- | --- |
| ![Glass](panel-glass.png) | ![Dark](panel-dark.png) | ![Light](panel-light.png) |

The installed Codex adapter used scripted local responses with real MCP calls and synthetic SQLite tables. Other walkthroughs below show earlier versions of the panel.

**[Watch the 30-second portrait demo on a phone](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/phone.mp4)**

A cropped view of the real Codex session with a scripted local model. Europe is the middle heatmap row.

## Two queries on one dashboard

[Watch the 39-second walkthrough](https://raw.githubusercontent.com/ShayanAbbas1/dbdelve/codex/dashboard-demos/linked.mp4) · [Luau source](linked.luau) · [Dark theme](linked.png) · [Glass theme](linked-glass.png) · [Decisions and alternatives](decisions.md)

![Linked sales and refunds in glass](linked-glass.png)

OpenCode and Codex each used a scripted local model to request two separate SQLite reads over MCP. The dark walkthrough shows OpenCode. The glass screenshot shows the Codex result. The video trims waits and intermediate animation frames to show settled values.

![Selecting Europe in the refunds ranking also filters sales](europe.png)

July through September in Europe yields $28,920 in revenue and $1,075 in refunds for 13 items. After saving and reopening, the board shows the original year totals until both queries are approved for refresh. With externally updated test rows, revenue rises from $377,200 to $377,700 and refunds from $15,577 to $15,602.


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
