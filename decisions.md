# Native dashboards from agent queries

| Choice | Why | Alternatives considered |
|---|---|---|
| Let chat start with an empty editor | Users can ask for an analysis before they know which columns matter. An explicit attachment still takes precedence. | Require an open grid, or insert generated SQL into the editor. |
| Let the harness use DBDelve MCP | The user chooses the harness and the connections it may see. DBDelve remains responsible for its own database rules. | Give every agent a database driver or run our own model loop. |
| Bind the layout to a local result ID | The agent chooses the presentation. The app supplies the actual values and original SQL, scoped to that conversation, turn and target. | Accept inline rows, rerun SQL from prose, or reuse whichever query ran last. |
| Limit agent reads to 100 rows and encourage SQL aggregation | Small grouped results keep chat context and local memory predictable. | Send the whole database result or silently sample arbitrary rows. |
| Keep a review step before opening and before refreshing | Opening a proposal uses local data. The user decides when another read is worth running. | Automatically run on receipt, or disallow future refreshes. |
| Add horizontal rankings | Labels stay next to descending values. The top six are calculated across the result, with the omitted count clear. | A pie chart, a vertical bar per category, or a scrollable leaderboard. |
| Put two dimensions in a heatmap | One click can select a region and month together and update the entire board. Missing intersections remain distinct from zero. | A separate picker per axis, or one chart per region. |
| Use a bounded matrix | A grid of up to twelve columns and eight rows keeps cells clickable. Data order controls the axis order. | Sort strings alphabetically, or shrink all cells until everything fits. |
| Opt in to currency and compact numbers per card | Revenue and counts can use different units without changing the source data. | Guess units from SQL aliases or use one format for the dashboard. |
| Page wide source tables | Keep native cells and their column labels large enough to read while limiting the work each frame. | Draw every column off-screen, or omit later columns. |
| Limit the performance advice to explicit SQLite query plans | A scan can be cheaper than an index for a small table. The plan gives a concrete starting point for investigation. | Flag everything crossing a fixed time threshold, infer missing indexes from SQL text, or automatically create indexes. |
| Resolve Codex approvals from the same live tool call | A sparse permission request can show the exact previously announced input when its ID matches. Unmatched or updated calls stay blocked. | Reject all abbreviated requests or guess based on the last SQL call. |
| Bring chart captions onto the title line when space allows | The first desktop capture cut off the third region. Wrapping the header on narrower windows keeps the chart readable. | Shrink plot labels, remove aggregation details, or require scrolling on every display. |
| Give ranking bars room and match their heading accent | Larger click targets make it easier to compare and select adjacent ranks. | Keep tightly stacked bars or assign an unrelated color to each category. |
| Keep text on approval, refresh and save choices | Users can distinguish saving rows alone from saving the exact SQL locally. Repeated navigation and paging use icons. | Icon-only confirmations, or always show a label on every toolbar item. |

# DBDelve dashboard design decisions

| Decision | Chosen approach and reason | Other options considered |
| --- | --- | --- |
| Workspace | Give an interactive board the full database area so charts can sit side by side. Keep the existing sidebar for quick comparisons. | Expand the existing snapshot rail, or open a separate native window. |
| Starting point | Generate an editable board from the visible result so the first click has useful data. | Start with a blank canvas, or ask for a template first. |
| Authoring | JSON and Luau both produce one typed dashboard description. This keeps manual and agent-created boards interchangeable. | A script-only format, separate formats for agents and users, or arbitrary GPUI callbacks. |
| Script capabilities | Give Luau constructors, loops and expressions. Rust handles aggregates and rendering, keeping rows and OS access outside the VM. | Expose raw rows to scripts, or let scripts open database connections and supply their own widgets. |
| Field references | Use zero-based positions with a numbered column list, which disambiguates duplicate SQL aliases. | Field names only, or a separate mapping using generated identifiers. |
| Agent workflow | Show the proposed source and require a click before evaluating it against the original result. | Render every response automatically, or require copying code into a separate editor. |
| Layout | Use ordered tiles, compact KPI rows and optional full-width cards. Let the data table span the width so columns stay readable. | Freeform placement, an always-single-column feed, or a fixed grid regardless of card type. |
| Exploration | Filters combine across fields. Selecting December after Europe preserves Europe. Each chip can be removed separately. | The first prototype replaced the region with the month. GUI testing showed that this broadened the result unexpectedly. We also considered independent per-card filters. |
| Refresh | Show saved rows immediately. A confirmed refresh reads the original query on a separate connection. This keeps opening a board predictable and isolates active transactions. | Refresh on open, run periodic background queries, or use the current editor text. |
| Persistence | Store named boards locally per database target with optional SQL. Users can keep only a data copy. Refuse stale writes. | A central catalog across connections, cloud sync, or saving SQL alone and requiring a live connection. |
| Limits | Bound the result and chart point count and report partial data. This keeps native rendering and local storage predictable. | Unbounded in-memory processing or silently changing the user's SQL to pre-aggregate. |
| Keyboard | Treat the board as a focused layer. Escape backs out one step, and query shortcuts cannot run the covered editor. | Leave editor shortcuts active behind the board, or close the whole board on any Escape. |
| Theming | Derive plot accents, text and surfaces from the active GPUI theme. Reuse the same colors for each card's marker and plotted marks so they stay connected. | A hard-coded series palette across themes, or a single accent color on every chart. |
| Visual hierarchy | Give KPI values the largest type, keep their measures and aggregation visible underneath, and use lighter labels for secondary controls. | Equally weighted card text, or hiding aggregation behind tooltips. |
| Drill-down | Pair a labeled menu with the plot so narrow bars and closely spaced points remain selectable. | Click-only points, a separate detail page, or applying a new SQL filter. |
| Saving changes | Use the dashboard title as the local save name. Warn before replacing a matching title. Saving after a refresh is explicit. | Separate naming dialogs, automatic replacement, or continuous autosave. |
| Snapshot compatibility | Keep original chart snapshots and the new interactive board library side by side, because older snapshots contain plotted points and lack a safe refresh source. | Guess the original query from history, or discard existing snapshots on migration. |
| Single-point plots | Draw a point when a drill leaves only one value. An area needs at least two points to be legible. | An empty plot or an artificial baseline segment that suggests nonexistent data. |
| Editing | Keep invalid drafts and show validation feedback. Applying a valid definition replaces the preview. Show the available fields beside the code. | Rebuild on each keystroke, or allow editing only through a raw file outside the app. |
| Reviewing refresh | Show the original SQL in a scrollable read-only field. Keep it outside the dashboard script. | Editable SQL in the refresh prompt, or hiding it behind a generic confirmation. |
| Demo data | Reuse the same 36 synthetic sales rows across themes. The refresh demonstration then adds one row to make the change verifiable. | Use different datasets for each theme, or show a refresh with unchanged values. |

# Agent picker decisions

| Choice | Reason | Alternatives considered |
| --- | --- | --- |
| One full-width menu with a checkmark | All five names remain legible in a narrow sidebar. | Five tabs, wrapping chips, a separate settings page |
| Show the launch command with each agent | People can identify the exact executable to install and diagnose a missing command. | Logo-only tiles, names alone, a tooltip |
| Keep Codex first, followed by Claude Code and the three new agents | Preserve the existing default and order. | Alphabetical ordering, auto-detection, remembering the last agent across workspaces |
| Keep a conversation with one harness until New chat | Switching during a conversation risks sharing history with another provider. | Replay the thread automatically, maintain five concurrent sessions |
| Preserve the unsent draft when changing agents | The user can compare agents without retyping. No draft is sent by selecting a provider. | Clear the draft or save a separate draft per provider |
| Clear attachments and session credentials on a switch | The draft stays local, and the user’s database tools choice survives. | Reset access preferences or transfer the previous session |
| Use installed CLIs with fixed arguments | The displayed command matches the launched process. Credentials stay under each harness’s control. | Generic shell command, auto-installation or an embedded login |
| Use agy and cursor-agent | These names identify the intended CLI. | Launch the Antigravity desktop application or try a generic executable named agent |
| Interpret the ACP authentication error by code | A provider can change or translate its message. | Match one exact English error string |

# Agent panel design review

The first pass established the five agent commands and the second pass looked at usability, failure recovery and streaming costs.

| Decision | Chosen approach and reason | Other options considered |
| --- | --- | --- |
| Choosing an agent | A single checked menu gives names room to breathe and scales to more providers. | Five horizontal tabs or a separate settings pane |
| Order | Keep Codex first and Claude Code second to preserve the existing default and grouping. | Alphabetical order or the last used agent from any workspace |
| CLI visibility | Display the exact command alongside each agent so users can identify what to install. | Brand logos alone or a command hidden in a tooltip |
| Conversation ownership | Keep each conversation with one agent until a new chat starts. | Forward history to another service or keep five sessions open |
| Drafts | Keep unsent text when switching, so people can change their mind without retyping. | Drop the draft or keep separate drafts for each harness |
| Data access | Respect existing shared connections and show who can use them before sending. Keep a per-chat opt-out. | Require a second MCP setup in every new conversation |
| Launching | Invoke a locally installed CLI directly with fixed arguments. Authentication stays with its provider. | Shell strings, automatic installs or in-app credentials |
| Executable names | Pick agy and cursor-agent to avoid invoking a desktop application or unrelated program called agent. | Fall back to a generic executable |
| Authentication | Interpret ACP’s authentication code independently of the wording of a provider’s error. | Match English messages verbatim |
| Architecture | Keep the provider name, program and arguments together. Use the same data to drive the picker and process. | Separate dispatch tables, one integration class per provider or a plugin runtime |
| Discoverability | Use icons with tooltips and accessible names for frequent actions. Retain text for authorization and what will be shared. | Label every small button or make every action icon-only |
| Recovery | Let the user restore a failed question for editing. Require an explicit choice before any new send. | Automatic replay, which risks repeating tool calls, or asking the user to retype the question |
| Waiting | Limit silent transport stalls and preserve time for the user to read a permission prompt. | A single deadline for the entire conversation or waiting forever |
| Streaming | Apply queued events together so rapid output costs fewer workspace updates. | Update on every token or hold the reply until the whole turn finishes |
| Glass readability | Give the conversation an opaque theme surface. This keeps background window text from showing through instructions. | Depend on the OS blur effect, or turn off glass for the whole workspace |
| Setup | Show the launch command and copy control in Agent setup and privacy and on the error screen. | Hide the command in documentation or launch installers from chat |
| First prompt | Offer three editable starters based on available tools and attachments. Choosing a starter requires an empty composer and never sends the draft. | Static sample text, automatic submission or replacing the draft |
| History | Mount at most 12 turns with paging arrows and a range. Older replies remain available in the current conversation. | Rebuild every message per frame, silently evict history or implement variable-height virtualization immediately |
| Following output | Follow output near the bottom of the conversation. Preserve the reader’s place when they scroll up. | Force scrolling on every chunk or disable automatic following entirely |
| Hidden approvals | Highlight the toolbar icon while a request waits for the user. | Force the panel open, animate the button or allow the request to be missed |

# Linked dashboards and motion

| Decision | Why | Alternatives considered |
|---|---|---|
| Offer JSON and Luau for the same typed dashboard | JSON is easy to generate and inspect. Luau can build repeated cards and compute layout choices. Both share GPUI rendering and validation. | One script language for everyone, JSON templates, or custom drawing callbacks |
| Keep the current board library for this release | Bounded files preserve compatibility with existing snapshots. SQLite is a candidate when search, transactions or larger libraries warrant migration. | Move dashboards to SQLite immediately or store them with TOML preferences |
| Use the first query’s distinct values in display order for the range | A financial quarter or custom reporting period can be ordered in SQL. Endpoint menus complement dragging. | Guess dates, sort lexically, or require a timestamp |
| Divide sums over complete numeric pairs | Large groups have the correct weight. Missing values and zero denominators can display a dash. | Average individual ratios, substitute zero, or compute in separate SQL per selection |
| Use up to three reads from one turn and retain up to three results across completed proposals | Bound memory while supporting separate metrics and detail tables. | Unlimited query retention, global result history, or one SQL join |
| Link dimensions by unique exact names | Cards can have different column orders. SQL aliases let authors identify shared dimensions. Unmatched cards keep their own scope. | Match by position, infer joins, or require a relationship editor |
| Publish a refresh only when all results validate | A failed read leaves a usable previous board. Separate reads can observe different database instants. | Partial updates with per-card status, or requiring a database transaction |
| Opt into a 250 ms KPI transition | GPUI retargets changes and respects reduced motion. The script runs once to describe the board. | Always animate, expose a frame callback in Luau, or use a longer entrance effect |
| Keep demonstrations outside application history on a media branch | Direct MP4 links and portrait framing work on a phone. | Desktop-only captures, release bundles, or ZIP archives |
| Stack changes by dependency | Review foundations, analysis and linked datasets separately. SQLite plan advice can land independently. | One large PR or duplicating dependencies across parallel PRs |

# Provider picker and database access

| Decision | Why | Alternatives considered |
|---|---|---|
| Pair each provider’s mark with its name | A distinctive shape helps frequent users scan the list. Text keeps unfamiliar providers identifiable. | Text alone or an unlabeled strip of logos |
| Tint the marks with the theme and bundle them locally | The picker works offline and stays legible on dark, light and glass backgrounds. | Full-color badges or fetching logos at runtime |
| Use the existing agent access setting when starting a conversation | People who already shared connections can ask a database question immediately. The panel never enables server access. | Make users enable MCP again in every chat or enable access globally from the picker |
| Keep an opt-out before sending | Some shared connections allow automatic reads. Users can still ask for plain chat, and external harnesses keep their own independent tools. | Remove all controls or add an extra confirmation before every conversation |
| Identify the provider and scope of access in plain language | Someone choosing an agent should know what it can reach without knowing the protocol name. | A permanent MCP label or explaining scope only in a tooltip |

# Conversation design

| Decision | Why | Alternatives considered |
|---|---|---|
| Use the active provider as the panel heading | One row identifies the agent and leaves more room for the conversation. | A separate Agent title above a full-width selector |
| Put adapter setup behind the info button | The command is useful during setup and recovery. It does not need a permanent card above every draft. | Always show installation details or send users to external documentation |
| Offer three editable starting points | The first actions reflect whether the user can query data or attach a result. Choosing one only fills an empty draft. | A static sample, a blank panel, or sending on click |
| Keep sharing controls and send in one input area | The person writing a prompt can see access scope next to the action that sends it. | A second toolbar above the editor |
| Visually separate questions, replies, tool calls and approval prompts | Spacing and code typography make statements easier to check before approving them. | Uniform text blocks or hiding the SQL behind another click |

# Motion in rankings

| Decision | Why | Alternatives considered |
|---|---|---|
| Use the existing board-level animation setting | One choice works for both KPIs and rankings in Luau and JSON. Users who prefer reduced motion get immediate changes. | A second ranking setting, automatic motion or script callbacks |
| Animate the bar fill for a quarter second | A changing width shows a shift in relative size. The final number and click target are available immediately. | Animate the text, move rows between ranks, or replay an entrance from zero |
| Match categories using the original value | Different values can have identical shortened labels, and a filter can change the first row in a group. Raw rows retain their own identity. | Key by visible label, row index for grouped data, or rank alone |
| Snap when the order, membership, sign or zero position changes | The previous width could otherwise belong to a different category or the opposite side of zero. | Animate through a reorder or keep the original order after filtering |
| Scale against visible values and zero | Small groups stay readable after filtering. The tooltip explains the changing scale. Normalizing before subtraction also protects extreme signed values. | Fix the scale at the full snapshot’s maximum, or subtract the raw extremes directly |

# Grouped rates

| Decision | Why | Alternatives considered |
|---|---|---|
| Use the same ratio of sums for a KPI, each ranking category and each heatmap cell | Regions with different volumes get the right weight. In the demo, dividing all refunds by all items gives $82.20. Averaging the 36 individual rates would give $110.92. | Average each row's rate or ask the agent to precompute rates in SQL |
| Keep both operands in one dataset and use only complete numeric pairs | A missing divisor cannot leave an unmatched amount in the numerator. Two independent result sets may have unrelated rows. | Treat missing values as zero or match datasets by row position |
| Keep real zeros and distinguish undefined rates | Undefined rates have no rank. A disabled dash keeps the matrix aligned. The caption counts undefined groups without counting absent combinations. | Display zero, let undefined categories compete for a rank, or hide a whole month |
| Use compensated sums and reject unrepresentable results | Small adjustments survive large offsetting entries. Overflow cannot silently turn a rate into zero. | Plain floating-point sums or a new decimal dependency |
| Reuse the existing ratio fields in JSON and Luau | Agents and people can change the view without rewriting the measure. Filters run locally on the same snapshots. | Add a separate formula language or new card types |

# Dashboard filter history

| Decision | Why | Alternatives considered |
|---|---|---|
| Group Back and Forward arrows in the dashboard header | The arrows stay together as filter chips change. Tooltips and accessible labels explain that they navigate filters. | Text buttons, floating controls, or a separate history pane |
| Keep both arrows visible when unavailable | Their positions stay predictable, including at the first and last step. | Hide unavailable actions or show a single Undo button |
| Treat a range drag or a heatmap click as one step | A single gesture can change several months or two dimensions. One click returns to the previous view. | Record each pointer movement or each filter column separately |
| Keep up to 32 changes on the current dashboard | Restoring local selections and range endpoints avoids copying result rows or repeating queries. A fresh result starts a new history. | Save a history in the database, store whole result snapshots, or rerun SQL |
| Clear the forward path after a new choice | The next step always belongs to the current path. | Retain a branching history or clear everything after going back |
| Use the theme's main text color for available arrows and a dimmer icon for unavailable ones | The standard quiet icon button looked identical in both states during desktop testing. Tinting the icon keeps availability visible without moving the controls. | Disable clicks alone, add a filled background, or remove unavailable arrows |

# Relative heatmaps

| Decision | Why | Alternatives considered |
|---|---|---|
| Make relative shading optional per heatmap | A tight range benefits from more contrast. A zero baseline still works well when absolute size matters and keeps existing boards familiar. | Change every heatmap or switch automatically based on the spread |
| Use one scale across visible rows and columns | Equal magnitudes get equal intensity across regions and months. Two colors distinguish the signs. | Normalize each row or give positive and negative values separate scales |
| Put formatted endpoints and five color samples beside the title | The scale stays visible when filtering. The samples illustrate the continuous gradient without taking a row from the data. | Show the key only on hover, below the matrix, or in a sidebar |
| Recalculate the key when filters change | Differences within a quarter stay visible. Compare the printed numbers when moving between views. | Lock the scale to the annual range |
| Use a single sample when the endpoint labels match | A tiny rounding difference should not turn two matching dollar amounts into opposite shades. An approximation sign distinguishes rounded endpoints from an exact tie. | Show extra decimal places or stretch every nonzero difference |

# Scoped dashboard filters

| Decision | Why | Alternatives considered |
|---|---|---|
| Let **All** clear only the column beside it | A regional comparison should keep the month and date range the user chose. This works even when the region came from a second dataset. | Clear the whole dashboard or make the user find the selected value and click its × |
| Put a separate **Clear all filters** icon beside Back and Forward | The global reset stays in the header as the filter row changes. A tooltip and an accessible label explain its scope. | Include a text button in the filter row or bury the action in a menu |
| Keep the global reset visible and dim it when unavailable | The controls stay in place even when the board has no active filters. | Hide the icon or allow repeated resets |
| Treat a reset as one step in filter history | Back restores the complete previous view without rerunning the queries. | Ask for confirmation or record a separate history entry for each cleared filter |

# Linked chart history verification

| Decision | Why | Alternatives considered |
|---|---|---|
| Show filters, ranking and revenue together in the portrait clip | Each panel comes from the same frame, so the effect on both queries stays visible on a phone. | Scale down the entire window or pan between charts |
| Allow more time for the chat test client to receive a reply after initialization | GPUI can spend several seconds drawing and arming the approval dialog on a busy machine. The separate progress checks still catch stalls. | Extend every timeout, retry the entire test or skip the real approval click |

# Dashboard menus during refresh

| Decision | Why | Alternatives considered |
|---|---|---|
| Keep More and Drill down in place but disable them during refresh | Users can keep reading the current results without opening a list that might change underneath them. | Hide the controls, leave menus open or queue the choice for the next result |
| Give both controls one shared rule for when a popup can open | The popup has its own click target. Disabling just its button can still expose choices. | Add separate checks to each menu or ignore only the final selection |
| Keep the last successful results and selection on a failed read | Users can continue exploring the same snapshot and retry later. | Clear the view or require a successful retry before allowing local filtering |
