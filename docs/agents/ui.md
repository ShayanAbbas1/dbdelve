# UI building blocks

## What gpui-component provides

Use these rather than hand-rolling: `EditorState` (the SQL buffer: rope-backed,
IME, line numbers, tree-sitter highlighting), `DataTable` over a `TableDelegate`
(the grid, virtualized on both axes), `v_virtual_list` (the palette's rows,
virtualized at their two heights, header and row), `PopupMenu` and the `DropdownMenu`
trait (an anchored menu whose open state the library owns, which is the answer
to the "GPUI drops view state" hazard under "Animation hazards" below rather than a dropdown of ours),
`Root` dialog layers, resizable panels, `Spinner`, and the completion popup.

Popup menus use the component theme's chrome font, even when opened from an
editor or grid. The vendored `PopupMenu` resets the inherited family at its root
so labels and submenus do not pick up the triggering surface's monospace font.

A `PopupMenu` keeps a column for icons once one item has an icon or a left
check, and none otherwise. A left check gives way to the item's icon, so a menu
with both puts its checks on the right (`check_side`). An item that only copies
a statement wears Copy, not the glyph of what the statement would do: Copy DROP
ROLE is not a trash can.

**Completion is the library's.** `CompletionProvider` is the trait and the
editor's `lsp.completion_provider` is a public field. No language server is
involved: `lsp_types` is the vocabulary and nothing starts a process. The editor
draws the menu itself, so a provider is the whole integration, and `up`, `down`,
`enter` and `escape` are already routed to the menu when it is open. Do not
hand-roll a popup beside it.

DBDelve adds Tab acceptance through `views::completion_target`, attached to the
query buffer and each filter value so the action always names the editor with
focus, not the tab's runnable buffer. The binding uses `Input && mode == editor`:
`Editor > Input` depends on the query surface's wrapper and misses raw filters.
Both contexts apply in a query buffer, so shortcut conflict detection must
recognize their overlap when completion or Toggle Line Comment is rebound.
After accepting through the menu's synthetic Enter, stop propagation, because
the menu propagates and would otherwise run the original keystroke as well.
With no suggestion, propagate the original stroke to its native binding: Tab
indents, while a completion shortcut rebound to Enter still submits a filter.
The filter consumes a propagated native Enter after its submission event so
the unhandled-keystroke fallback cannot insert a hidden newline.

`ctrl-space` (`show_completions`) dispatches the library's own
`ShowCompletions`, which it handles but leaves unbound, under the same
`Input && mode == editor` context. On macOS the system takes that chord first
while more than one input source is enabled; it can be rebound.

The library binds `escape` scoped to the input; DBDelve's `show_editor` binding
is unscoped, and an unscoped binding wins at every depth (see "GPUI hazards" in `AGENTS.md`).
`show_editor` must therefore `cx.propagate()` on the paths where DBDelve has
nothing stacked to close, or the completion popup cannot be dismissed, and
first of all while a `PopupMenu` or Choose Columns (`ColumnPicker`) holds
the keyboard, or `escape` in a dropdown or that popover takes down the
dialog or form under it. Choose Columns draws its options in a
`uniform_list`, so a wheel scroll can unmount the focused row; the
picker then puts the keyboard back in Find columns, or Escape has no
`ColumnPicker` path and closes the form under it. Other popovers, the
breadcrumb picker among them, still close in `show_editor` so Escape
returns to the surface in front. Its two last stops are focus moves, not dismissals: from the
sidebar's tree it hands the keyboard to the surface in front, and from a
query tab's grid (the table itself, never a cell's open input, which is
its descendant) to the buffer above it, keeping the selection. Both run before the propagate, so on a query
tab the table's own `escape`, which clears its selection, never sees it; on an
object tab's grid, with no buffer to go to, it still does.

It does **not** provide a fuzzy matcher, and its `command` palette filters by
substring in a fixed layout. Both are ours: `src/fuzzy.rs` is the one matcher
(`nucleo-matcher`) every list that narrows as it is typed into goes through --
the palette and its pickers (the connection form's engine among them), completions, the explorer's filter, the connections filter over the complex sidebar (`explorer::Builder`, over every loaded subtree and the connection, database and project names; it never connects or loads anything, and a connection that has not loaded is kept only by its own name), the settings search and Choose Columns -- so a query that finds something in one finds it in the others, and
each draws the matched characters with `ui::highlighted`. The connections tree's `Loading…` row is static text, not a spinner: nothing new moves. A palette row carries a `Command`; `Workspace::run_command` routes every one into
the method its button or keystroke already calls, so the palette is never a
second implementation of anything. What a sidebar node offers is one list, `sidebar::node_actions` (New Query Here, Copy Name, Show DDL, Refresh, Filter Databases on a connection whose target is not `Flat`, and Filter Tables on the row that directly holds the relation categories -- a schema row on every shape, and on a target whose database is its one schema the database row -- as its kind and target allow; the gates sit with the callers, `Workspace::table_scope_of`, so a row whose catalog is not loaded or has no relations offers none): both trees' menus and the Commands scope's rows for the selected node read it, as `explorer::relation_copies` is the one list of a relation's copies. A node row carries the node it was built for, and `run_node_action` brings that connection forward before it acts. Show DDL is a read-only dialog, never a buffer, and no node action sends a statement dbdelve writes. The connections tree (complex mode only; simple mode keeps one selected row) also keeps a selection of several rows: a Cmd-click (Ctrl elsewhere) adds or removes a row and a Shift-click selects every showing row from the last one clicked, while a plain click is the one row again. The set is DBDelve's (`ConnectionsSidebar.selection`, by row id, kept across rebuilds and dropping rows that no longer exist): `TreeState` selects one row, which is the anchor. With several selected, the menu and the Commands scope offer what `sidebar::selection_actions` says applies to every row (Open All, Copy Names, Copy DDL, Show DDL, Pin, Refresh), under `N tables selected`; Show DDL lists each definition in the one dialog and no selection action sends a statement dbdelve writes. `cmd+p` (`FuzzyOpen`, "Go to Object")
opens it on Objects, `cmd+shift+p` on Commands, `SearchEverything` (no default chord) on All and the titlebar's All
connections button on Connections. The stroke that opened it, or the one for the scope it
shows, closes it, and another scope's stroke moves it there (`palette::stroke`).
`tab` and `shift-tab` step through the scopes, and so do `right` and `left`
once the caret sits bare at the end or the start of the field, an empty one
included (`palette::arrow`). Anywhere else, and in every picker, the arrows
are the field's own: the palette's handler propagates, and GPUI hands the
keystroke to the next binding in line, the input's caret movement.
Back restores the previous scope, search text and selected row. A held
arrow can cycle through scopes repeatedly, so the palette keeps the last
32 visits. A picker opened directly by a palette row retains its parent
until dismissed or confirmed. Escape backs out of that picker and closes
the palette at the root.
A palette open while the catalog loads says so on Objects, and takes the
objects in when they land (`Workspace::catalog_landed`). One opened from the
settings panel, or put up by a row confirmed there, hands the keyboard back to
the panel's search when it is dismissed or a theme or font is picked from it;
any other row it confirms leaves focus where its command put it.

Filter Databases (the connection menu's entry, and the palette's `Filter databases…`, which carries the tree's `{shown} of {total}` as its hint; neither is offered on a `Flat` target) opens the filter picker, a dialog that edits one profile's include lists (`workspace/filter_picker.rs`). It reads, unfiltered on open, the databases the tree draws (`Connection::catalog_databases`): on MySQL and MariaDB that is every database but the system ones, the connection's own kept; on ClickHouse it leaves out the system databases and any database holding no relation, so its `Showing {n} of {total}` total is the connection row's, and a name typed into the pattern field still covers a database the list leaves out. It also reads the own database's schemas on a target with both levels, so a name the filter hides can be ticked again. Each list is one set of entries: the ticked names, then the typed patterns of the comma-separated field, written as one list. The rows and the `Showing {n} of {total}` preview ask the stored rule's own matcher (`Include::resolve`), so a name a typed pattern admits draws checked and fixed with `by pattern` before anything is saved; the search box above each list narrows the drawn rows through the one fuzzy matcher and never reaches the stored rule. Select Names and Clear Names act on the rows the search leaves and never touch the field. Save Filter writes the profile and reads the catalog again; it never reconnects, because the lists are not part of the connection. It closes each session opened only for the tree to read a database it now hides (`Profile::release_hidden_sessions`), keeping one a tab or an import is bound to or that holds a transaction or a changed setting. A list that could not be read says so with Retry Listing and leaves its field and Save usable, since patterns need no names. The dialog always says the filter is not an access boundary: it changes what is listed, not what a statement can read, though completion and Go to Object offer only what is listed. The Select and Clear buttons sit under the search box, not in the section header, so `tab` meets them right after it.

The connection form's **List only this database** starts a new profile with that list already written: its own database, as `ConnectionConfig::database_name` spells it, before the first connect reads anything. It is drawn only while creating, on a target that is not `Flat`, and disabled while the database is blank rather than left out, so it can be found before the field is filled in, and while no entry could list its name alone (`lists_only_itself`: a `*` or `?` is read as a glob, and edge whitespace is trimmed when the file is read back; a tooltip says so, and `ConnectionForm::only_database` checks the name again on save); a saved profile's list is the picker's. When an edit moves a profile to another database, a list holding only the old one's name, compared as the filter compares names, is rewritten to the new one's (`Workspace::save_profile`); any other list is left alone, and so is this one where either name is not known, as with a blank database that a service fills in, or no entry could list either alone.

Filter Tables (a schema row's menu entry, the database row's where it holds the objects, and the palette's `Filter tables…` for the schema the front connection is in -- on a database-is-schema target the active database -- carrying that schema row's `{shown} of {total}` as its hint in the complex sidebar, as `Filter databases…` does) puts the same dialog up in a tables mode for one key, `(database, schema)` (`TableScope`, `workspace/filter_picker.rs`): one section, `Tables`, with the same search, tick list, pattern field, Select and Clear Names, `Showing {n} of {total} tables in {schema}` preview, Remove Filter, Save Filter, Discard Changes, Escape and `tab` order, and a boundary sentence naming a hidden table. It lists every relation of the schema (tables, views, materialized views, foreign tables, dictionaries; a view or the like says so in the row) from the catalog the tree holds: the shown relations plus the names the list left out (`Catalog::relations_of`), so it reads nothing, has no Loading or Retry state, and is not offered for a schema whose catalog has not loaded. Save writes only that key (`Include::set_tables`; an empty list removes it, and the database and schema lists are left as they were), saves the profile and reads the affected catalog again without reconnecting: the own one through the refresh, which a read under way hands over to the one that lands, another database's over its own session (`Workspace::reload_database`). The own database being unknown on a shape that keys lists by database means no list applies, so the entry is not offered.

It also does **not** ship the icons its `IconName` names: those are Lucide file
paths with no files behind them. `src/icons.rs` is DBDelve's `AssetSource`: it
serves Lucide paths from `icondata_lu` in memory, including those used by
the library's own widgets. Add a row to `ICONS` for a new Lucide path.
An unlisted path draws nothing.

Its `Button` is worth using for the mechanism (tooltip, focus ring, disabled
gate) and nothing else. **Never construct one directly**: go through
`ui::button`, `ui::icon_button` and `ui::button_label`, which measure the box
off the layout scale (`CONTROL_HEIGHT`) and put the label and icon in as
children carrying their own colour, so the library's hover tint does not reach
them. GPUI's `.hover()` panics if called twice, so there is no fixing it from
outside.

The library owns scroll math, text shaping and virtualization. **Every visible
pixel is still ours**: `TableDelegate::render_td` is pull-based, and the
highlighter emits neutral token kinds that we map to our own palette. Never
accept a library default appearance; map it to our theme tokens.

---


A connection row in the complex sidebar reads, left to right, logo (in the
connection's colour; an uncoloured connection's logo wears its engine's
brand), name, count, host (`ConnectionConfig::endpoint()`, which gives way first: it
takes only the width the name and count leave and shortens with an ellipsis down to
nothing before the name shortens), size and status dot, with a coloured
connection's whole row filled with `ConnectionColor::fill()` under the
selection and hover `ListItem` draws over it. The dot is the connection's own
state (`ProfileState`). `a_tinted_sidebar_row_reads_in_every_theme` holds the
fill to the floors the other tints keep; `Theme::text_faint` is under any floor
on some surfaces untinted, so the host and the count are held to what a tint
takes from them instead. While the filter has text, a line under the tree
counts the listed connections that have not loaded, which it could not search.

Every row of the connections tree that counts what it holds (connection, database, schema, category, folder, project group, the Pinned group, Users and roles and its groups) draws the count right after its name, in parentheses, faint and small, as a note on the name (`sidebar::count_label`): `(286)`, or `(3 of 10)` only when the profile's filter left something out and the sidebar search box is empty. The right-hand column is the sizes' alone (and the connection's dot), so a header's total lines up with its rows' sizes. The count comes before the host because it describes the name, and the host gives way first; the count never shortens, so on a narrow sidebar the name ellipsizes with its count still after it. The palette's Filter databases… and Filter tables… hints read the same count bare (`sidebar::count_text`), and only while the tree draws it. `a_tinted_sidebar_row_reads_in_every_theme` is run over a row carrying a total.

Settings > General > Sidebar > Default table view
(`auto_load_data`, Data by default) chooses the initial view for both trees,
including pinned tables, Go to Object and editor links. Choosing Structure
skips the preview. Data and explicit context menu actions still open
the requested view. Restoring tabs and following a foreign key keep their
own view and filters.

Settings > General > Sidebar carries four tree display settings. The tree settings are stored in
`[settings]` (`sidebar_density`, `sidebar_show_host`, `sidebar_show_sizes`,
`sidebar_show_counts`, each absent when never set, which reads as on). Density (Compact, Standard, Comfortable: row height and
indent step 22/12, 26/14 and 30/16 px) is the connections tree's alone: the
simple explorer keeps its own rows whatever it is, since no density reproduces
its row exactly (its indent step is 12 px, Compact's, but not its height). Show host drops the host from connection rows. Show counts off drops every count from the connections tree (the simple explorer draws none) and reads nothing less: the counts come from what the tree already holds. Show sizes off
draws no size in either tree and means no read: `load_sizes` and the database
sizes step return before sending `sizes()`, and turning it on again reads every
connected profile and loaded database (`sidebar::shown_size` decides the slot;
the agent's own catalog read is not part of it). A relation category header (Tables, Partitioned Tables, Materialized Views) shows the total of its direct rows' known sizes; it follows the filter, is computed in the model (`total_size` in `explorer.rs`) and is hidden by the same `shown_size` gate.

### A column's values under an input

On an object tab, an enum column's values are offered under every input that
edits one: the grid's cell, the row panel's field and the New row form's
(`choices.rs`, one list behind all three, so they cannot disagree about what is
offered or what Enter takes). A query tab offers no enum's, since the values
come from the relation's structure, which only an object tab loads. The input
stays the value and the list only helps fill it in:
typing narrows it through the one fuzzy matcher, `up` and `down` move along it
while it shows, and Enter (or Tab in the grid) takes the highlighted entry. With
nothing highlighted the typed text is written, so a value the list does not
know still goes to the server, which decides. So the highlight has to be what
the text asks for: text that spells a value highlights that value, and
otherwise the best match that has a word starting with it (`prog` finds
`in_progress`). A looser match is listed for the arrows or a click and not
highlighted, or `ay` and Enter would write `happy`. A cleared input highlights
nothing, and the text is matched as `Query::literal`, since read as fzf's
syntax `!x` would highlight whatever has no `x` in it. A space is part of the
value too: ` nul` never finds `NULL`, nor `ha ` the value `happy`, and a row
draws each space at either end of its value as a muted dot, or `ready` and
`ready ` would look the same. `NULL` and
`DEFAULT` come last, below every value typing matches unless typed in full, and
are found by their start alone: matched as the values are, `ul` would highlight
`NULL` and Enter write it in the text's place. They are offered only where the
cell's own menu offers them (in the form, where the column is nullable or has a
default: `DEFAULT` there leaves the column out of the `INSERT`, which needs no
`Engine::assigns_default`), and stage the way their actions and chips do,
through the same gates. An enum's empty value is not listed; Set Empty
writes it. Nor is one with a line break, which a single-line input drops.
The values come with the structure, which can land after the rows, so an input
already open asks for its list until it has one, and gets it narrowed to what
was typed.

A boolean column offers its true and false the same way, spelled as the engine's
cells show them (`Engine::boolean_values`: `t`, `true` or `1`), so a cell opens
highlighting what it holds. The type alone says enough, so a query tab offers
them too, but on MySQL and MariaDB only the structure tells a `tinyint(1)` from
any other `tinyint`: there an object tab has the list and a query tab does not.
`true` and `false`, or the start of either, highlight their entry whatever its
spelling, once typed. `n` alone highlights nothing and is written as typed,
since Postgres reads it as false; `NULL` is highlighted from `nu` on. A cell
opened on a spelling not listed highlights nothing, or Enter would write over it
unasked: `true` stored as text in SQLite, or psqlODBC's `1`. Over text like the
former a typed `false` stays `false` too, or the column would hold two
spellings. The generic dialect lists none, since each ODBC driver shows a
boolean its own way.

It is our own card rather than the library's `Combobox` or `Select`, whose open
state is private: a cell's input opens by key, and nothing outside those widgets
can open their list. An entry is taken on mouse down with the default prevented,
so the input keeps the keyboard and no blur commits the half-typed text first.
`escape` puts the list away alone on all three, and the next one is the
edit's or the form's. In the form and the panel it is Dismiss's, which is
unscoped and would otherwise close the form under the list
(`Workspace::close_field_choices`); in the cell it is the input's own. The
rows are a `uniform_list`, so only those in view are built: an enum can hold
thousands of values, and a frame is drawn for every key.
The form and the panel read which field has the keyboard once a frame, as
`typing`, rather than from the input's focus events: gpui raises those only in
an active window (`Window::draw` empties the paths of a `WindowFocusEvent`
otherwise), and the test platform's window is not one until a test activates
it.

## Database drivers

The download button beside a welcome tile opens the form and starts the
install. In the engine picker, the download button starts installation in
place and keeps the search field focused. The row itself, a welcome tile
and a pasted URL only open or retarget the form. The form keeps its fields
and offers Install in the fixed header. Settings > Drivers lists the native
tiles, offers Install for each optional one and Manage once it is available.
Manage offers Repair and Remove. Removal requires closing the driver's
connections and leaves the saved profiles in place.

The app's Update and restart action prepares installed drivers and any
previously bundled drivers needed by saved connections. Driver versions
follow the app release. There is no separate driver update preference or
notification. After an external upgrade, a background check reconciles
installed drivers even when the app update check is off. Saved-profile
migration handles missing drivers separately.

A job belongs to the workspace (`workspace/driver_manager.rs`). Closing a
form leaves the job running, so reopening it or looking in Settings shows the
same progress. Downloads run on the blocking pool. The percentage is sampled
four times a second and requests a redraw only when changed. No spinner or
filesystem polling is needed. A control that disappears on success hands off
focus as soon as it starts work, so a later background completion never steals
the keyboard from a different field.

### A calendar and time field under an input

A date, time or datetime column has a card under the same three inputs
(`date_card.rs`): a `Calendar`, a `TimeField` or both, as `Engine::temporal`
reads the type. It needs only the type, so a query tab's editable cells have it
too. The text stays the value here as well. The card follows what is typed, and
a pick replaces only the part it picks: a day keeps the time, its fraction and
the offset, a time keeps the day and the offset. Nothing is converted between
zones. Text it cannot read (`infinity`, a BC date, `838:59:59`) is replaced only
by a pick, and a time picked with no day waits in its field for one, rather than
the card guessing at today. A day typed under it is taken with that time as the
input is committed or left, not as it is typed, since a time can be typed after
it (`date_card::taken`). Enter in the time field does not close the card on a
time still waiting, which would lose it.

Now (Today on a date) replaces all of it with the user's local clock, with the
offset where the type takes one or the value had one. It is a button and not
what an empty field starts from: a day picked means that day, and the zone a
column without an offset is kept in is not DBDelve's to guess (ClickHouse's
`DateTime('UTC')` names it, which the card does not read). MySQL's and
Databricks' bare `timestamp` keeps an instant and takes the offset
(`SqlSpec::timestamp_is_instant`). Enter in the time field of an empty time
column takes the time shown, or midnight could not be picked.

It is not the library's `DatePicker`, which is a button and not a text to type
in, keeps its open state private and drops fractions and offsets. The card owns
no input, since the three are of two types: it raises a `DateCardEvent` and the
input's owner acts on it.

The time field takes the keyboard off the input, so "being edited" is either of
the two having it (`date_card::holds_keyboard`), and whatever puts the card away
hands the keyboard back, or the window would be left with none. A click on the
calendar leaves it with the input: the card prevents the default on the way
down. `escape` in the time field is caught at the card as Dismiss's own action,
which is unscoped, and the table's own keys (`end`, `secondary-v`) stop there too.
Scrolled out of sight with its input the card is not drawn, so it gives the
keyboard back first (`choices::under_input`'s `clipped`). In the row panel a pick
is staged at once, as one from a list is.

### The editor for text and JSON

A text or JSON value opens in a larger editor (`workspace/text_editor.rs`) from
the same three inputs: by Edit Text in Editor (`EditText`, `secondary-e`) or the
button beside the input. It is a dialog and not a taller cell, since the table's
keys reach the grid from anything focused inside it, and Enter has to be a line
break. Its text stays its own until Save (the Run Query chord, or the button)
stages it through the place it came from, so staging, review and the write gates
are the ones typing goes through. A save the mode refuses leaves the text in the
editor, and allowing the mode carries on with it. Unchanged text stages nothing.
`escape` closes the editor alone and drops its text without asking; the next one
is the edit's or the form's. NULL, DEFAULT and empty stay with the menu and the
chips.

`Engine::text_kind` reads the column's type. A text column's value that is a
JSON object or array opens as JSON too, since SQLite, MariaDB and SQL Server
have no type that says so. JSON gets highlighting, a mark where it stops being
valid and Format. Invalid JSON can still be saved: the server decides. Nothing
is formatted unasked, and Format moves whitespace alone
(`text_editor::format_json`), because a parsed document written back loses
repeated keys and long numbers.

A value with a line break, of any type and on any engine, has no input in the
cell: a single-line input drops the breaks, and Enter would stage what is left.
Enter or a double click opens the editor instead (`ResultGrid::begin_edit`
refuses it), and stepping onto such a cell from another's input only moves the
ring there. The row panel and the New row form have inputs of several lines.

Each tab has its own editor, hidden while another tab is in front, and closing
the tab asks before unsaved text goes (`Workspace::would_lose_on_close`), as
quitting does for every tab of every connection (`Workspace::may_quit`). While
the editor is in front, the covered tab's shortcuts, the palette, the settings
and Import Rows are off. What can still change the rows under it was started
elsewhere: a reconnect, a Row send, an import or a Commit or Roll Back landing.
Unsaved text therefore holds off every read of the rows nobody asked for
(`Workspace::keeps_rows`), the idle close and a database switch. A read already
out that kept its rows on screen leaves them there when text was typed
meanwhile, and the tab is still owed it. An editor
nothing was typed in holds nothing off, and closes once its rows were read again
or its form is gone (`drop_outdated_text_editor`). A save onto other rows than
it opened on is refused, and pointing the connection at another target closes
it. Only a mode prompt its own Save raised saves on approval
(`PendingRun::save_text`). Text typed in the cell's input or a row panel field
moves into the editor while it is open, or leaving that input would stage it,
and back as the editor is closed, where that input still shows. In plain text
Enter inserts the line break alone, without the editor's indent, which would be
stored. Values above 1 MB (`MAX_BYTES`) are not opened:
the text is laid out and the JSON checked on the main thread.

## The Users and roles tab

`users_view.rs` draws it and only asks: what a row or a button wants goes back as a `UsersEvent`, and `workspace/users.rs` does it through the review and `sql::is_generated_role_change`. The list has its own key context, `UsersList` (the list's focus handle, taken when the tab comes to the front and by a click on a row), so a form's field or a dialog keeps its arrows. `users_list_previous`, `_next`, `_first` and `_last` (Up, Down, Home, End, rebindable in Settings) move the pick as a click does, with a fresh `Select` so the reach is read, and scroll the row into view. Up and Down wrap, as the palette's do. No list in the app binds PageUp or PageDown, so these do not.

The tab, the connections tree's Users and roles row and Show Grants on a relation are offered where the target lists roles (`Target::lists_roles`: Postgres, MySQL, MariaDB); everything that writes (New User…, New Role…, Edit…, Change Password…, Block Login…, Allow Login…, grant Edit mode) only where it manages them (`Target::manages_roles`, Postgres). A login that may not list accounts (`Roles::denied`) is read, not failed: its message stands in the tab's list and as the tree row's one notice row (`RolesListing::Denied`), with no Reports, and nothing reads it again but Refresh.

What a row offers is one list, `users_view::role_actions(role, edits)` (Edit…, Show Grants, Change Password… on a login, Copy DROP ROLE, and last Block Login… on a role that can log in, else Allow Login…; where roles are only listed, Show Grants and Copy DROP USER on a login or Copy DROP ROLE on a role), and `new_actions(edits)` (New User…, New Role…, or nothing) for the Users and roles row and its Logins and Roles rows: the detail panel's buttons, a right click on a row of the tab, and a right click on the connections tree's Users and roles rows (`sidebar::role_node_actions`, read where the menu opens) all read them. Both menus are `users_view::action_items`, which adds the icons and the separators. Each is a `UsersEvent`, so every change still goes through the review and `sql::is_generated_role_change`; a sidebar row's action goes through `Workspace::run_role_action`, which brings its connection forward and opens the tab first, as `run_node_action` does. Copy DROP ROLE and Copy DROP USER (`db::roles::drop_text`, spelled by the profile's `Engine`) put the statement on the clipboard and send nothing; on Postgres (`drop_role_text`) that is `REASSIGN OWNED BY`, `DROP OWNED BY` and `DROP ROLE`, as the explorer's Copy DROP is: the connection's user is offered to take over what the role owns (a marked placeholder when unknown or the role itself), the databases the profile already lists go in the note, and the connected role or a superuser gets a warning line, never a refusal. Role rows do not feed the palette: `selected_node` has no node for them.

Show Grants of a role (`Workspace::show_role_grants`) lists what the role can do in every database of the server it can `CONNECT` to, not only the connected one: `pg_class`, `pg_namespace` and their ACLs are per database, so one read of the connected database says nothing of the others. `db::roles::database_access_sql` reads the cluster-wide part once (`pg_database`, with `has_database_privilege` for what is effective and the ACL, or `acldefault` where `datacl` is NULL, for where it comes from: owner, direct, through a role, PUBLIC, superuser). `grants::RoleView::plan` then decides what is read inside each database: only one the role can connect to (`datallowconn` and an effective `CONNECT`) and that the profile's database filter shows (`Shown::shows_database`), at most `MAX_DATABASES_READ`, and not for a superuser; every other database is still a row, saying why it was not read (no CONNECT, hidden by the filter, over the limit). Each database read is `Postgres::role_grants` (schemas with `USAGE`/`CREATE` and their sources, the relation and column ACLs, ownership and predefined roles, the default-privilege rules that name the role), one after another: the connected database on the tab's side session, any other over its bound session (`route_in` and `run_routed`, as the sidebar reads that database's catalog) on a connection of its own (`apart`), so a failure lands in that database's section only and never touches a tab's transaction. Each answer carries the dialog's request number and is dropped, and the reading ends, once the dialog was closed or asked again. Sources come from the role's `held` set (itself, then each role it inherits from: per membership by `inherit_option` from Postgres 16, by the member's `rolinherit` before) plus PUBLIC (grantee 0); a grant in a schema the role has no `USAGE` on is listed and marked blocked, because it reaches nothing. What a predefined role (`pg_read_all_data`) or the database owner gives without any ACL entry is named as such, and is read from the server's own `has_*_privilege`, which counts them. What it does not read: `pg_hba.conf`, connection limits and `ALTER ROLE ... SET`, so CONNECT is the privilege, not proof a login gets in. Where the access read already says what is inside each database (`DatabaseAccess::inside`, MySQL's and MariaDB's `SHOW GRANTS`), `plan` lands it at once, hidden databases still skipped, nothing pending and nothing counted against the limit; a `flat` database lists its relations straight under it, with no schema row and no `USAGE` note, and the privileges over the server itself (`RoleAccess::server`) are note rows over every database. On an object, no owner row where the engine records none and no PUBLIC row where it has none (`ObjectGrants::public`); a grantee's line says where a grant is written when not on the object (`on shop.*`) and lists the grants no column shows, a column grant's.

Show Grants has an Edit mode where the target manages roles
(`Target::manages_roles`, Postgres only, which is also where
`sql::is_generated_grant_change` admits anything): a View and Edit switch
takes the header's place of the `Read-only` chip, which stays everywhere
else. Edit mode lives in `workspace/grant_edits.rs`, its drawing in
`grants_dialog.rs`. A role view lists every privilege as a column in it
(`grants::role_columns(view, true)`), so one nothing holds yet can be granted.
A click on a cell stages its change in `GrantsView::staged`
(`grants::Staged::toggle`) or takes it back; every cell takes the click, and
one that cannot change (an owner's, a superuser's, PUBLIC's, a privilege the
object does not take) stages nothing and says why in the strip over the
footer. Every cell's tooltip says what a click does or why it does nothing
(`grants::edit_tooltip`); one held only through a role or PUBLIC says that
hold is not changed and a click grants it directly. A staged cell is drawn in
the mark's place, a grant as `+` in an added row's wash and a revoke as `−` in
a deleted row's, each outlined dashed so neither reads as held. The strip
counts what is staged and has Discard and Review changes…, which puts every
statement in the apply review; nothing runs before its Run (gates.md, "Grant
changes have their own gate"). Back to View drops what was staged, and so
does closing the dialog, with no prompt: nothing has run, and the review is
the confirmation. After a successful Run the dialog stays in Edit mode on the
grants read again. A role view edits only what it lists: a grant on a
relation the role holds nothing on is made from that relation's own Show
Grants, whose Edit mode has Grant to…, a menu of the roles not listed
(`grants::grant_candidates`), the one picked listed holding nothing
(`GrantsView::added`).

Block Login is a login's alone: on Postgres a NOLOGIN role has nothing to switch off, it acts only through membership and grants. Delete…/DROP ROLE is not offered (AGENTS.md, hard rule 1).

## Titlebar and appearance

- **Titlebar**: macOS and Windows get DBDelve's own strip over a transparent
  system titlebar (`ui::CLIENT_TITLEBAR`); Windows draws no buttons into it, so
  `ui::titlebar` draws them. Linux keeps the system bar.
- **Window frame (Linux client-side decorations)**: `Theme::apply_to_components`
  maps the frame's `window_border` token to the theme's `border` flattened onto
  its `surface`, because the frame has no surface of its own behind it. The
  token reaches the frame only through the vendored `window_border.rs` patch: a
  gpui-component bump that drops the patch brings the library's hard-coded greys
  back and keeps the token's test green.
- **Appearance**: with Match system appearance on, the window wears
  `Settings::light_theme` or `dark_theme` by the system's side, switched by
  `cx.observe_window_appearance` (`follow_system_appearance`). All three
  platforms report the change; Linux reads it from the XDG portal's
  `color-scheme`, which can answer after the first frame, and the observer
  catches that too. The theme global is still the one source for what is on
  screen; the two names say what to put on next (`Settings::system_theme`).
  Select Theme opens the list for the side the system is on now, so a side is
  only offered themes of its own appearance and the theme picked is the theme
  shown. A change that lands while a theme list is previewing goes into
  `theme_before_preview` and the palette's fallback, never over the preview.
- **Match system colors**: the desktop's accent over the chosen theme
  (`theme::system::apply`), every other colour the theme's own. The accent
  moves in lightness until it reads on every plane and under the theme's
  `on_accent`, or matches the luminance, and so the contrast, of the theme's
  own accent; the selection is held to the contrast the theme's own reaches.
  `system_color_base` is the theme underneath, the name that is saved, and what
  a lost accent puts back. `theme::system::watch` runs only while the accent is
  worn or a theme list is open. Linux subscribes to the portal and asks again
  when the portal stops or starts. Windows and macOS poll once a second
  (`THEME_RECHECK`), as the user themes' reload does.
- **TOML palettes** take their name from the file in the themes directory.
  Keep that path when reading a symlink so replacing its target preserves
  the user's choice. Link only a file the user chose. Never look for a
  desktop's private files. The palette follows the same reload and preview
  rules as JSON themes. Unlinking removes only the directory entry so the
  program that supplies the palette keeps its file.
- **User themes reload**: `Workspace::reload_themes` polls
  `store::theme_directory` every second (`theme::user::reload`): a read and a
  hash per file, and a parse only for a file whose bytes moved; metadata is
  not trusted, since a replace can keep size and times. A file that no longer
  parses keeps the themes it last parsed to, and one that does not read is
  read again next pass. Each change moves `theme::user::revision`, and a
  window wears it when that differs from the last it applied, so a reread
  another path ran first (an import's) is never lost. `reinstall_user_theme`
  installs the theme on screen with its opacity, or hands it to
  `theme_before_preview` and re-previews the list's row; a list row and its
  confirmation are looked up again by name, case-blind
  (`theme::user::current`), so a list opened before a write never installs the
  old colours. Nothing is saved. Names are interned (`theme::user::intern`),
  so rereads leak nothing new.
- **Window frame radius**: a client-decorated window (GNOME under Wayland)
  rounds at 10px on every edge not tiled against, and every surface whose
  background reaches a window corner rounds the same corner: `Root`'s
  surface, a colour-tinted titlebar, the status bar and notice line, a
  full-height view with no status bar below it, and a full-window scrim (the
  palette's and Show Grants'). GPUI clips children to a rectangle, not to the
  radius, so a square child background paints over the frame's curve.

## Painting by hand: the ER diagram

A thousand cards as divs would be a thousand layouts a frame, so the diagram
(`diagram_view.rs`) is the one surface that paints itself, and the pattern is
the model for any other that must.

- **One `canvas()`**, whose paint closure draws everything in the pane: dots,
  schema frames, edges, cards, rows, text. Cards and rows are quads, edges are tessellated
  meshes cached per edge and look, and zoom is our own transform over world
  coordinates, never a scaled element.
- **Few paths, few draw orders.** gpui batches primitives of one kind only
  while their draw orders run unbroken, and every `Path` carries its own
  vertex buffer. The edge meshes are merged into a handful of `Path`s a
  frame, one per look and part (ink, hole, ring) in chunks of
  `PATH_VERTICES`, and the dot grid and each card paint inside
  `window.paint_layer`, so a full diagram is a few batches rather than
  thousands. A crowded diagram (`CROWDED` edges) also flattens its
  faded edges coarser, keeping a 5K frame under gpui's instance-buffer cap.
- **Cull through the scene.** `diagram::index::Scene` files every card and
  edge segment in a uniform grid in world space; a frame asks it for
  `visible(world, zoom)` and paints only that, and a mouse move looks in one or
  two cells rather than scanning. Dragging or resizing refiles the one card.
  Schema frames (`Layout::groups`, a graph of several schemas only) are few
  and never hit-tested, so they are not filed. During a drag or resize,
  `Scene::reshape` grows the frame around just the changed card and its edges.
  Refit the frame on release and each frame once after restoring placements
  so a mouse move never scans every table in a schema. The paint skips
  frames off screen. Schema frames
  and table headers share an accent in multi-schema diagrams, including the
  tables in Across schemas. The mixed frame and external stubs keep their
  neutral tones. SVG and PNG use the same swatches.
- **Shape text once.** `ShapedLine`s are cached by text, size step and ink
  role, and the whole cache is dropped when the theme, opacity or font
  changes (`Stamp`), since each line holds its colour and family. Sizes are
  quantized to a few steps because gpui's glyph atlas never evicts a size.
  Labels never go under 11 px.
- **A diagram behind another tab holds nothing only drawing needs.** When
  another tab or profile comes to the front (`Workspace::track_shown_diagram`,
  checked each render), `DiagramView::hide` drops the shaped lines, the
  tessellated edges and both scenes' grids (`Scene::release`), keeping the
  graph, the layouts and the cards' places; the next paint files the grid
  again (`Scene::refile`).
- **Nothing animates.** No timer, no repeating animation (`AGENTS.md`, GPUI
  hazards): a frame is drawn when a gesture or a load notifies the view, and the
  view is mounted cached so a redraw elsewhere reuses its last frame. Idle is
  0% CPU.
- **Chrome sits on top as ordinary elements**: the toolbar, find field,
  minimap and focus bar are divs over the canvas, each through
  `ui::frosted_card`, which `occlude`s so a press on one never reaches the
  canvas. Colours come from `theme(cx)` and `popup_theme(cx)` only; the
  diagram's pairings are held to contrast floors in
  `the_diagrams_inks_hold_on_its_cards_and_canvas_in_every_theme`.
- **What lives where.** `diagram/` (`layout`, `geometry`, `index`) is pure:
  world units, no gpui, run on a background thread and tested without a window.
  `diagram_view.rs` owns everything gpui: the transform, the pointer, the
  caches, the paint. `workspace/diagrams.rs` reads the schema graph and
  persists the arrangement. Put new geometry in `diagram/` with a test, and keep
  the view to drawing it.

## Comparing query results

Compare pins the fetched `Arc<QueryResult>` in a query tab, so a rerun can
replace the table without changing the baseline. It pins neither SQL nor
staged edits and writes nothing to disk. A key must be unique and non-NULL
on each side, using the exact text the grid received. The column names and
order must agree because a label can occur more than once. Compare only the
rows in hand, flagging an incomplete result on either side. Each pair and
key has its own read-only table so a late comparison cannot replace a newer
one. The background task returns row indices and visible cells read from
the two shared results.

## The map

A geometry or geography value in the row panel draws on a map above its text
(`map_view.rs`, one `MapView` per spatial field of the selected row, held in
`RowPanel::maps`). `db::is_spatial_type` says which columns, so the panel never
names an engine. Postgres renders PostGIS to WKT at its boundary; the map reads
the grid's whole cell (`cell()`), never the clipped `Field::value`.

The result pane's Map view (`workspace/result_map.rs`) is the same `MapView`
over every fetched row of one spatial column, in the grid's place beside the
row panel. The switch offers Map only while the result has a spatial column;
with several, the picker beside the switch on the bar above the pane picks
one by place and name: the place tells
apart two of one name (`select a.geom, b.geom`), the name finds it after a run
moves it.

- **One layer, one view.** A value in the row panel is a one-row `map::Layer`
  whose row is the selected one, so both maps share the paint, the tiles, the
  consent strip and the attribution. A layer is projected once; each feature
  keeps its row.
- **The selection is the grid's.** A click on a shape selects its row through
  `set_selected_row`, as a click on the row would; the selected row draws in
  the accent and on top, every other quieter, and a selected point a size up
  and filled, so it is found in a dense cloud. `map::hit` picks in paint order:
  points over lines over polygons, later rows over earlier, the selected row
  over its kind.
- **One crs a layer.** Degrees when every value drawn reads as degrees on its
  own, else a plane (`map::column_layer`). SRIDs are not reconciled: on a
  `geography` column 4326 and 4269 both read as degrees and draw together on
  the street map.
- **Parsed off the frame thread** (`spawn_blocking`), once per grid, column and
  fetched revision; a newer result drops the parse it outdated. Thinned
  vertices are kept per feature at the scale in front, so a pan reuses them and
  a zoom thins afresh. A line or polygon too small to thin into a ring draws,
  and is picked, as a point at its middle (`Shape::drawn`). A new layer over
  the same ground in the same crs, as a sort in memory gives, keeps the pan
  and zoom; any other is fitted afresh.
- **Strokes share paths, fills do not.** A pass's strokes go into as few paths
  as lyon's `u16` vertex index allows, which took a quarter off a frame of
  3,000 polygons; one fill path of many rings measured five times slower than a
  path apiece, so fills stay one per polygon. Only the selected row gets a
  halo. Measured on 3,000 nine-vertex polygons all in view, a whole-window
  frame costs about 12 ms with the crate optimized, 10,000 points about 2 ms.
- **Rows as fetched.** Like JSON, Map does not open over a staged edit, an
  open input or a row being sent, and a new run returns the pane to Table.
  The row panel's Edit is the table's: opening JSON or Map stages what it
  holds and leaves it, the panel offers no pencil over the map, and turning
  Edit on chooses Table, so the map never trades places with the grid on its
  own (`Workspace::set_result_view`).

- **What lives where.** `map.rs` is pure: WKT parsing (the `wkt` crate), the shape
  model, Web Mercator, fitting a viewport, which tiles and graticule lines lie
  under it. `map/tiles.rs` is the one app-wide tile cache. `map_view.rs` owns the
  pointer and the paint, on the pattern of "Painting by hand". Put new geometry
  in `map.rs` with a test.
- **Degrees or plane.** Geography is degrees. Geometry is degrees in SRID
  4326 and a plane in any other; the Postgres render leads the WKT with
  `SRID=n;`, as `ST_AsEWKT` does, for every SRID but 4326 and none. With no
  SRID it is degrees while every coordinate fits +-180/+-90, else a plane.
  Only degrees get tiles; a plane gets a plain grid.
- **Tiles are opt-in.** `MapTiles` is `Unasked` by default, and nothing leaves the
  machine until it is `Allowed`. The map asks once in a strip (Allow / No thanks)
  and Settings flips it. The cache (`Tiles::consent`) is the one owner of the
  answer: both set it there, and its `Answered` event is how the workspace
  saves it. A load restores it without the event.
- **The tile server's usage policy is the shape of `map/tiles.rs`.** Two requests
  at a time, a User-Agent naming the app and its repository, only tiles the pane
  is showing (a pan drops what it left behind, and a fetch starts only from a
  map's `request` after the cache last notified, so a map hidden while still
  held has nothing more fetched for it), nothing prefetched, a week on
  disk under `store::tile_directory`, and no retry loop: a failed tile leaves
  the graticule and is asked for again after five minutes. "© OpenStreetMap
  contributors" shows whenever the street map is on. No tile coordinates in the
  log.
- **Dark themes** draw tiles in greyscale under a veil of the panel's tone.
- **The wheel zooms only with the secondary key**, as the diagram's does; a
  plain wheel keeps scrolling the row panel. Drag pans, pinch zooms, a
  double-click refits.
- **Nothing animates, takes focus or binds a key.** In the Map view the switch
  row holds the keyboard, as it does for Table, so the window's chords
  (`secondary-shift-m` back to Table among them) keep working.

## Agent panel and snapshots

The agent panel and saved chart snapshots share the workspace's right split.
Keep its `ResizableState` on the workspace so a drag survives closing either
panel. The agent panel inherits the window frost like the sidebar. Keep
the data tint on code samples and on the composer in glass themes to
preserve the user's opacity setting. On opaque themes, use a raised card
for the composer. Let the picker labels wrap onto another row before
they crowd the send or stop button.

Dashboard pages use the editor's panel tint over the window frost and
cards use the results tint. Keep both panes on the same surfaces. Luau
shape opacity is independent of window opacity. Leave the text and chart
marks at their own opacity and give tooltips a solid backing.

The panel uses GPUI Base’s Markdown view for replies. Its code block
renderer shares the editor grammars and shows invisible characters.
Use the same Luau grammar for fenced code, dashboard proposals, tool
approvals and the source editor. When a paste or undo switches between
JSON and Luau, change the highlighter on the existing editor to retain
focus and undo history.
Copy the original snippet only after the closing fence arrives. Keep
response copying and proposal validation on the original turn text so
display formatting cannot alter either. Messages can contain query
results, so never load embedded images. Only a user click can open a
web link.

With AI Features enabled, Toggle Agent Panel (`secondary-i`) opens the
composer or returns to the active tab. A confirmed palette row normally
requests editor focus, so opening the panel cancels that request. The
composer consumes Run, Explain, Format and Apply Edits to keep its shortcuts
from operating on the query beside it.

The first opening checks installed agents concurrently. Prefer a signed-in
Codex or Claude Code account, then native ACP commands, then separately
installed connectors. Break ties in catalog order. The picker indicates
installation alone for OpenCode, Cursor, Antigravity and GitHub Copilot.
Use the standard agent icon and the provider name. Subsequent checks are
for the selected provider alone. Replacing a probe cancels its delivery
so a slow reply cannot overwrite a provider choice. Account checks keep
the draft, clear permissions if the account changes and never start a
conversation. Native CLI API key billing requires an explicit choice.
Only a signed-out Codex or Claude Code CLI offers Sign in. Clicking it
starts a cancellable CLI process. The CLI handles the browser callback.
Always recheck status after completion, even on a successful exit.

Keep Custom ACP out of automatic discovery and account checks. Store one
launch configuration in memory per workspace. Only the display name belongs
in history. Test connection may initialize an empty session without MCP,
attachments or a prompt. Use agent clears provider-specific state and
database grants even when replacing another custom command. Only an explicit
Test or Send may launch the configured executable.

Chat history keeps only completed question and answer text with the
agent label. The default store belongs to the panel and lives in memory.
Only an explicit retention confirmation may copy it to disk. Serialize
SQLite work on the blocking pool and use the saved exchange count for
conflict checks. Interrupted turns never advance that count. An expired
or deleted conversation must never be recreated by a late response.
Restoring text cannot restore provider sessions, billing, database grants,
attachments, result references or runnable actions. Sharing prior messages
requires a fresh opt-in on the next send. Clear it on provider changes.
Within history, Escape backs out of the current edit before returning to
the composer and Enter in search opens the first current match.

Database tools start off for each conversation. A provider change, retry or
new chat clears the grant together with its session. Hiding the panel keeps
the conversation and its scope. The composer’s database picker captures
a set of profile IDs before the first message. Even the choice to include
all listed connections cannot include a later grant. Check the set before
dispatching named calls, listing connections, attaching result columns or
sending dashboard context. Standalone clients retain their independent
access. Do not infer access from the active tab.

Choose the model when creating a conversation. Keep the exact ID separate
from its display name. The model reported by a running session is for
display only, since reusing it would pin an alias or a CLI default to a
particular version. If the adapter cannot
select it, let the user restore their question without attachments.
Native Codex and Claude Code requests for our own tools have a
distinct permission event. Auto-approve forwards that event to the bridge
where the connection restrictions, SQL gate and AI policy still apply.
An external ACP permission request always needs its own decision.

Both MCP paths advertise dashboard tools. A result ID identifies a
delivered snapshot in the last 12 eligible reads of a conversation or
a single external MCP session. The shim does not keep a socket open
between calls. Retire the least recent writer when a ninth session needs
space, including in the outstanding delivery queue. For external
reads only preview requests capture results. Check the private shim
session, active shared connection, database, schema and permissions
again when using a result. JSON can follow the Open tabs policy. For
a new Luau tool call, run visual::evaluate once on a blocking worker with
only the delivered cells from the budgeted reply. Never include retained
rows or full-run errors in the test report. Revalidate the session, target,
grants and receipts on return and on approval. Script errors end the call.
Report card errors but allow opening. Chat replies immediately and offers
the last proposal after successful turn completion. External MCP holds
the original call through Open dashboard, dismissal or expiry and attaches
the sample report to the reply. Hangup withdraws it. Fences skip testing.
Only an explicit Ask agent to fix action drafts full-run errors for review
in the originating chat.

Live editing is an explicit grant for the open tab and current target.
It authorizes inspection and in-place edits, including running revised
Luau against snapshot rows. Recheck the grant and revision after worker
evaluation. Refuse conflicting or invalid updates without mutating the
tab. Keep layout undo independent from filter history. Do not persist
a grant, put source or results in the audit log, or send display data as
ambient prompt context.

## Dashboard navigation

A card shows a row count only where each row is a mark of its own
(`Canvas::shown_row_label`). An agent usually groups in SQL, so "1 row" on a
total reads as the data behind it. Agents still get every count through
inspection. Name a dataset to the user as "Dataset 1", by its layout index,
and only where a column name alone is ambiguous. A card on rows a script computed
looks like any other: how a number was made is for the layout, not a badge.

Interactive dashboards live in ordinary object tabs. Each tab owns its
snapshot, editor and selections. Switching tabs, opening a saved board and
splitting the pane never run its SQL. Only the focused copy of a mirrored
tab mounts the editor and range controls because those widgets keep their
own focus and measured bounds. Refresh opens a review. Completion finds
the original tab by its unique pending revision even if another tab is in
front. Compare the confirmed scope revision as well as the profile and
target names. Switching databases or schemas invalidates pending refreshes
and live editing grants, even when the user switches back. Keep every
SQL statement reachable by scrolling the review while leaving the action
buttons in view.

A repeat interval requires a new SQL review. Keep the one-shot timer,
confirmed scope and exact approved sources on the open studio. Re-arm on
success, skip hidden tabs, and send each round through the same refresh
path. Dropping the schedule cancels the wait. An in-flight round can finish
but cannot restart it. No schedule is persisted or granted to an agent.

A dashboard stays out of the profile’s restored catalog objects. A saved one
left open is kept by name in `open_boards`, its own list because an older
build would open it among `open_objects` as a table and query it. The name is
the one it was saved under (`Studio::saved_name`), never the title. It comes
back as a tab holding only that name. `Workspace::reopen_front_board` reads
the rows off the UI thread the first time the tab is in front, once per
launch, so a restart pays for one dashboard however many are open. A read
that fails keeps the name, since the file may be back at the next launch.

**Open script…** replaces the editor's text through `queries::replace_range`,
so one Undo takes it back, and never applies it. Only Save
writes snapshots. Load the library when entering Save or Saved boards so a
confirmation can account for changes made from other tabs, then compare
the revision again under the profile lock before replacing anything.

Filter history belongs to the current board canvas because selections refer
to rows in its result snapshots. The header arrows restore selections and
range endpoints together, using the same local projections as a new filter.
Keep the two arrows together when the header wraps. Disable unavailable
directions so the controls stay in the same place while stepping through
history. Layout changes retain compatible selections and ranges. When
undo removes a dataset, transfer linked selections to an unambiguous
matching column and value in the retained snapshots, then coalesce
adjacent identical history entries.

Luau boards run on a worker after opening, applying, refreshing and
changing filters or controls. Each canvas has one job. Mark it dirty to
supersede stale work. Give the VM visible rows and typed values separately.
Keep widget identities and focus across runs, even after a script fails.
Validate control IDs, kinds and order on reruns and reconcile selections
against new options in the declaring call. Include values in filter history,
commit slider drags on release, bump the revision on change and leave
selections out of saved boards. Mirrored panes remain read-only. Its output uses separate
computed projections and validated drawing instructions. Save the script
and raw snapshots, leaving all computed rows and drawings transient.
Keep legacy and version 2 library files bounded. Individual version 3
JSON Lines snapshots store one summary followed by the board. List only
summaries, stream the selected board, and check all revisions under the
profile lock before installing changes. Only user-confirmed refreshes can
use No limit. Keep agent previews and live editing within their own budgets.

Large boards use a GPUI list of variable-height rows. Preserve the first
visible card when a pane's width changes. Run `benchmark_full_board` in
release mode with `--ignored --nocapture --test-threads=1` to compare
layout strategies at 36 cards, eight datasets and 2,000 rows.

## Animation hazards

The redraw hazard, the one that costs CPU, is in `AGENTS.md`, "GPUI hazards". The rest:

- **`with_animation` replays from zero on remount.** Anything that must survive
  being unmounted mid-animation needs a wall-clock-driven tween evaluated fresh
  each render, not an element-id-keyed animation.
- **GPUI drops view state the same frame the view unmounts.** Exit animations
  need an explicit open → closing → closed lifecycle plus a reaping timer.
  Every dropdown, toast and modal hits this.
- **No scale transform on `div`.** SVG only at this revision. Approximate with
  fade plus translate.
- **`translateY` is a relative-position inset** applied after layout, so siblings
  do not shift.
- **`.hover()` snaps with no transition.** Components can animate their
  own pointer feedback separately. The dashboard range slider uses
  gpui-component's `ThumbRing` spring on hover and press, independently
  of the board's `animate` setting.

## Animation

Settings > Appearance > Window > Use animations (`use_animations`, on by
default) controls transitions across the app. System reduced motion takes
priority. Use `cx.animations_enabled()` in event handlers and frame callbacks.
During draws GPUI also applies the preference to `reduce_motion()`. Outside
draws the system watcher needs that value to reflect the OS alone.
DBDelve has no shared throttled clock for repeating animations.

- **Show and hide sidebar** in both modes use a 180 ms ease-out. The workspace samples
  `PanelSlide` by elapsed time and requests frames only while moving.
  A reversal starts from the visible fraction. A clip reveals the tree at its
  last measured width outside the resizable split so the split cannot mistake
  a frame for a drag. Focus leaves on hide, before the tree unmounts.

- **Row inspector** uses the same `workspace::panel_slide` clip from the
  right. Pass a fixed-width child and animate the fraction outside the split.
  `PanelSlide::between` accepts a fractional target for a folded strip. The
  active result owns the selection. Only its row index survives for exit,
  and changing rows in an open inspector does not restart the transition.
  Run `cargo test benchmark_row_panel -- --ignored --nocapture` for explicit
  GPUI draws sampled at 60 Hz, excluding action dispatch and its initial draw.

- **Agent panel** uses the same slide from the right at the split's saved
  width, or the whole window on a narrow welcome screen. The chat loses
  focus on hide. Switching to or from snapshots keeps the split open, and
  turning off AI Features removes the chat immediately. Sample the composer
  entrance on the workspace so restoring the split does not replay it.

- **Query progress** in the results pane and status bar uses the same elapsed
  clock and Cancel button (`views::render_running`). The clock updates once a
  second while the statement runs. An idle preview shows static text, since it
  can wait indefinitely. Neither asks for animation frames.
- **Schema refresh and the initial import from DBDelve** use the library's
  repeating `Spinner` while the operation runs. These still carry the redraw
  hazard in `AGENTS.md`.
- **The map** (`map_view.rs`) animates nothing: a frame is drawn when a gesture or
  an arriving tile notifies it.
- **The row panel's "copied" check** fades in once over 150ms. It does not
  repeat, so it is not the redraw hazard in `AGENTS.md`.
- **Dashboard charts and pinned snapshots** (`workspace/chart_motion.rs`)
  share one clock per dashboard. Chart cards fade and rise on open in
  up to 340 ms. Reprojected charts fade in place for 240 ms after a
  filter change. A slider drag waits for release. Virtual rows sample
  the current frame, so scrolling does not restart the clock. Explicit
  `"animate": false` in JSON or `animate = false` in Luau skips board motion.
- **The chat composer** rises into place over 200 ms and eases the focus
  border and tint over 140 ms. Typing does not replay the entrance.
  Reduced motion skips both the composer and dashboard transitions.
- **Dashboard KPIs and rankings** (`workspace/boards/motion.rs` and
  `rich.rs`) also interpolate for up to 250 ms when animation is enabled.
  A drag retargets from the visible value.
  Numeric KPIs keep their key across redraws and counts stay integral.
  Ratio cards divide paired sums for the current selection, category or
  heatmap cell before rendering. An undefined ratio removes a ranking
  entry or leaves a dash on a KPI or heatmap. A dash has no click target.
  Ranking bars interpolate widths only when the same categories keep
  their positions, signs and baseline. Compare original cell values for
  groups and source rows for ungrouped data. Changes to order, labels,
  tooltips and click targets take effect immediately. First values
  and values after gaps also appear immediately. With `reduce_motion`,
  all changes are immediate. No transition repeats or runs SQL or Luau
  per frame.
- **The welcome surface's entrance** (`workspace/welcome.rs`), approved for
  that screen alone. The mark, the title, the card and the engine tiles fade
  and rise a few pixels into place (opacity and a relative `top`, never
  scale), the contours behind fade in, and on the very first run a greeting
  holds the title's place for a moment first (`Settings::welcomed`, persisted).
  One wall clock (`Entrance`) drives every piece rather than an element-keyed
  animation each: the surface asks for the next frame only until
  `entrance_ms` has passed and then asks for nothing. It starts when the
  surface comes on screen, never on a re-render, so it plays again, without
  the greeting, when Disconnect brings the surface back; `reduce_motion`
  skips it.
  The URL field's engine logo fades in once over 160ms, keyed by the engine.
  Neither repeats, so neither is the redraw hazard in `AGENTS.md`.
- **The connection form's card** (`workspace/forms.rs`) rises in on the same
  clock and curve (`Part::Form`, read off `ConnectionForm::opened`), over the
  same contours, which fade in only when the welcome surface was not already
  showing them (`ConnectionForm::backdrop_shown`). It stops asking for frames
  at `form_entrance_ms`, and `reduce_motion` skips it. Its tunnel rows (SSH,
  AWS SSM, Proxy, Kubernetes, Cloud SQL) settle in once over 220ms when a transport is picked
  (`revealed`, keyed by transport and row, so switching transports replays
  the entrance). Neither repeats.

- **The approval surface moves nothing.** An agent's approval dialog has no
  animation, no smooth scroll and no countdown: the statement is read where it
  stands, and a timer that counted down on screen would be a clock to beat.
  The statement block's scrollbar is always drawn, never faded in, and on a
  window too short for the whole card the block gives up its height first so
  Deny and Approve stay on screen.
  Approve's arm is a one-shot timer (`ARM_DELAY`), not an animation, and ends
  in one redraw, which takes Approve's label from the faint ink to the quiet
  one: the library's disabled style dims only a fill, and a ghost has none. The dialog asks the OS for attention once per call, when it is
  first drawn (`Window::request_attention`): a single dock bounce or taskbar
  flash that never takes focus from another application and never raises the
  window, and nothing at all on Wayland, where the mark's waiting count is the
  signal.

Anything else that moves needs raising first, and a second repeating animation
means building the shared throttled clock and moving both onto it.

