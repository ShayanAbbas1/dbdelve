# Session and tabs

The shape a change to the main pane has to fit (`session.rs`, with the
`Workspace` methods split across `src/workspace/`).

- **A project is a named list of profile ids** (`store::StoredProject`, the
  `[[projects]]` tables in `profiles.toml`). A connection is in at most one,
  and those in none form the No project group, so each appears in the
  palette's Connections scope exactly once (`Workspace::move_to_project` keeps
  it that way). Which project you are in is derived from the connection in
  front (`Workspace::current_group`), never stored: it is what the titlebar
  names and what All in the palette and next/previous connection keep to.
  Tabs, saved queries and history stay per profile, which is what keeps
  projects from mixing state. A project may hold no connections.
  A project nests by name alone (`projects::within`): `Clients/Acme` sits in
  `Clients` while there is one, so names stay the only key, two clients can
  each hold a `Dev`, a cycle cannot be written, and an older build lists the
  same projects flat and saves them back whole. The list is kept with every
  project followed by the ones nested in it (`projects::in_tree_order`), which
  is what every surface draws from: the trees show the last part of a name
  (`projects::short_name`), a flat list, the titlebar and the agent the whole
  of it. Renaming one renames what is nested in it, which is also how one is
  moved (`Mode::NestProject`), and is refused where a project already there
  would take in part of what moves (`projects::project_name_refusal`);
  deleting one moves what it held up a level. All
  in the palette, next/previous connection, `view_mode` and `listing_scope`
  read the project that holds the connection directly, never one above it.
  The connection form's Project control
  (`Workspace::project_dropdown`) picks the project, new and edit alike: a new
  connection starts in the project its form was opened for
  (`ConnectionForm::project`), an edited one in its own, and "New project…"
  names one that saving makes, or joins if the name is taken
  (`projects::chosen_project`).
- **The sidebar has two view modes**, `view_mode` in `[settings]`
  (`sidebar::ViewMode`; absent or unknown reads as `simple`). Simple is the
  tree of the connection in front, as it always was. Complex
  (`workspace/sidebar.rs`) is one tree for the window: every connection under
  its project, No project first and only while a project exists. The rows
  under a connection are the ones simple mode builds for it
  (`profiles::explorer_content`), with every id prefixed
  `connection:{len}:{profile id}/` (`sidebar::scoped_row`, the length keeping a
  `/` in a name from moving the seam), so two connections that list
  `main.birds` never share a row, and folds and the selection survive a
  rebuild by id. An idle connection is folded whatever its stored fold says,
  over one static `Loading…` row (no spinner: `AGENTS.md` GPUI hazards), and
  its first expand connects it without making it the front connection; a
  failed connect leaves its reason on a row under that connection alone. Rows
  under a connection start folded, so a connect never unfolds a catalog.
  Acting on a row of another connection makes it the front connection first
  (`Workspace::open_connection_row`), because the gate, the mode and the
  engine a statement meets are the front connection's. Every landing that
  rebuilds a connection's own tree (`rebuild_explorer`) rebuilds this one
  last. So does every change to what it lists, at the place that makes it
  (`create_profile`, `save_profile`, `remove_profile`, `activate`,
  `disconnect`, the project verbs, a lost connection) rather than from
  `remember_profiles`, which every tab change and run also calls.
  The view mode and `listing_scope` (`all` or `current`, the connections of
  the project in front only, with no group row) are each global, in
  `[settings]`, and each overridable by a project (`[[projects]] view_mode`,
  `listing_scope`, from its palette actions). The front connection's project
  decides (`Workspace::view_mode`, `Workspace::listing_scope`), so moving
  between projects set differently flips the sidebar; with none in front, or
  in No project, the global value applies. A value this build cannot read
  follows the global one. With every project listed, the group in front starts
  open and the others folded, each launch; a fold the user makes is kept for
  the session, and a rebuild for another front group opens that one. A switch
  moves no tab, binding or connection.
  The rows a connection has open and the rows selected under it come back
  after a restart: `open_rows` and `selected_rows` on its `[[profiles]]` entry
  (`StoredProfile`, before `ssh`, each left out when empty and each read and
  written no further than `sidebar::OPEN_ROWS_CAP`), complex mode only, so
  simple mode stores nothing new. They are ids, compared with the rows a
  loaded subtree has and never parsed into an action: an idle connection stays
  folded at launch whatever was stored, and when it is opened and has loaded
  its stored inner rows open as they were left, so a stored row never connects
  or loads anything. A row that names something gone opens nothing. The tree is
  put on the profiles at a rebuild, a fold and a modifier click
  (`Workspace::capture_tree`), never while a filter has opened it, and the
  profile's own save writes it; stored rows the tree has no say over yet (not
  built, or an idle connection's) are kept, and a row the tree holds is as the
  tree has it. A project's fold is not stored. A folded row of a loaded
  connection is built as one disabled `{row}/folded` row until it is opened
  (`sidebar::prune`), which is what keeps ten large catalogs cheap to redraw:
  opening it rebuilds (`Workspace::expand_node`), and a row under a folded one
  is revealed by opening what is above it (`Workspace::reveal_connections_row`,
  from the keyboard focus), not by `TreeState::reveal_item`, which only finds
  rows already built. Counts and selection still see every row: they come
  from the whole content.
  On a shape that draws databases over its schemas or objects
  (`Levels::lists_other_databases`), the server's other databases are listed
  once per connection into `profile.databases` (`Workspace::list_databases`)
  and each is a row folded until first expanded. Expanding one opens a session
  for that (profile, database) from the live connection
  (`Connection::on_database`, `Workspace::open_database`), registered in
  `profile.bound` with its catalog in `profile.database_catalogs`. The session
  takes the Read-only hold inside the open, before it is stored; a mode change
  reaches every one, each ordered on a hold line of its own
  (`Profile::sessions_to_hold`, `Bound::holds`, `set_mode`); all of them end
  with the connection they were opened from (`Profile::drop_sessions`), and
  so does the Users and roles tab's kept session (`RolesSide::release`, which
  never waits on a read under way: the read lets it go as it ends), reopened
  by the tab's next read. The agent keeps its own lanes and reaches none of
  them.
- **A profile keeps one include list per filtered level** (`Profile::include`,
  `db::Include`; `include_databases` and `include_schemas` in `profiles.toml`,
  each left out when empty, and `[[profiles.include_tables]]`, below). An entry is an exact name or a `*`/`?` glob,
  matched in Rust ignoring case (`db::include::matches`) and never sent as
  `LIKE`; empty means everything. `Target::levels` says which list a target
  uses, and a list its level does not use is kept and ignored. The
  connection's own database and active schema always show. The lists sit
  outside `ConnectionConfig`, so changing them never reconnects. A list is
  narrowed where each answer is read (`Connection::databases(.., &Shown)`),
  so nothing stores an unnarrowed answer, and a database it hides is neither
  drawn nor opened. Completion and Go to Object read that narrowed catalog,
  so they offer nothing the filter hides, though a statement still reaches
  it: an unnarrowed copy for them would cost the whole-server read the
  filter exists to avoid on MySQL, MariaDB and ClickHouse, which push it
  into the catalog SQL. A tab, a pin or a saved query on a hidden object
  survives: a restored routine tab whose schema is hidden stays pending
  (`Profile::filter_hides`), and so does one whose catalog, its own
  database's or another's, was read under lists saved over since
  (`Profile::catalog_under_saved_filter`, `catalog_include`,
  `database_catalogs_shown`), until the read under the saved ones lands; a
  pin there is drawn hidden, not missing
  (`Shortcut::Member::hidden`), a relation's opening by its name. `Databases::left_out` carries how many it hid, which
  `SidebarTree::totals` turns into the connection row's `1 of 2` while no
  search text is typed.
  Save and load both pass the lists through `Include::from_stored` (entries
  trimmed, blanks dropped, at most `ENTRIES_CAP`, 500, per list), so what a
  profile holds is what its file holds and the picker's preview counts only
  what Save keeps. A table list is the exception: each tick is an entry, so
  one past the cap is refused at Save, with the reason in the preview line,
  rather than cut short.
  Where the catalog lists databases as schemas (MySQL, MariaDB, ClickHouse),
  the hidden count comes from the listing the picker reads
  (`Connection::catalog_databases`: on MySQL and MariaDB every database but
  the system ones, as the catalog draws them; on ClickHouse the databases
  holding a relation), so shown plus hidden is the unfiltered count.
  `include_tables` is one list per schema (`db::TableFilter`: `database`,
  `schema`, `tables`, left out when none): the relations of that schema the
  tree shows, matched like the other lists. Its key is the database that
  holds the schema where the tree draws databases over schemas
  (`DatabaseThenSchema`, `DatabaseHoldsObjects`: the real database name and
  the schema's), and no database where it does not (`Flat`: the schema;
  `DatabaseIsSchema`, MySQL, MariaDB and ClickHouse: the database's name as
  the schema). On a keyed shape whose own database is unknown no list
  applies. It covers every relation kind the tree lists under a schema,
  because the sidebar lists them all there; routines and sequences are never
  filtered, and a partition follows its parent. Narrowing drops the unlisted
  relations and keeps their names in `Catalog::hidden_relations`, the
  deliberate exception to "nothing stores an unnarrowed answer": a schema's
  relations are read whole on every engine anyway, so the names cost no read,
  and the filter picker lists them so a hidden table can be ticked again
  without a second one. They live apart from `schemas`, so nothing that
  offers objects can see them: the tree, completion, Go to Object and the
  diagrams all read the narrowed catalog. A tab, a pin or a saved query on a
  hidden table survives as for a hidden schema (`Shown::lists_object` takes
  the relation).
- **A profile's `introspection_depth` chooses which connect-time loads run**
  (`Profile::behaviour.depth`, `session::Depth`; `relations`, `routines` or
  `sizes`, left out at the default `sizes`, which is every load): relations
  always, then routines and sequences, then sizes, which also need Show sizes.
  It lives on `Profile::behaviour`, outside `ConnectionConfig`, so changing it
  re-reads over the open session (`Workspace::set_behaviour`) and never
  reconnects. The one rule governs the connection's own catalog, every other
  database's and Refresh. A skipped routines read lands `Routines::Skipped`,
  which is not an error: no notice is written, and a restored routine tab
  stays pending as it does for `Failed`. A slug this build cannot read reads
  as `sizes`, costing that one field.
- **New Query Here opens a tab bound to a database** (`QueryTab::binding`,
  `session::Binding`), from the connections tree's menu. A database row binds
  that database; a schema row binds by its connection's levels
  (`Binding::for_schema_row`): where the catalog lists databases as schemas
  the row is the database, and under a database the row is the schema, kept
  only where the engine picks one. A connection row names no database, so it
  opens an ordinary tab, and so does a target that switches none. Plain New
  Query is an ordinary tab in both modes and keeps Commit, Roll Back,
  auto-commit and reads at once. A bound tab runs on the (profile, database)
  session in `profile.bound`, shared by every tab bound to that database;
  when none is open the run opens it (held to reads when the profile is
  Read-only) and keeps it (`Workspace::keep_session`) before anything is sent
  on it. Before every run the session is put back on the binding by the
  driver's own call, in the same acquisition of its lock as the statement
  (`Connection::query_bound`): the database where the session can move
  (DuckDB, MySQL, MariaDB, ClickHouse, Redis), the schema where the target picks one
  (Postgres, DuckDB, Snowflake, which sends it with the request). Two tabs on
  different schemas of one session therefore each run in their own. No `USE`
  or `SET` is written into the buffer or the statement, and the profile's own
  database, schema, `in_transaction` and `session_changed` never move. An edit
  applied from a bound tab's grid goes to the same session
  (`Connection::generated_bound`), and a Cancel is a token that stops that
  session only while it runs this tab's statement. A statement that ends a
  transaction goes as it is, because a session inside one cannot be moved and
  applying the binding first would stop the `COMMIT` that frees it. The
  binding is stored with the tab (`StoredQueryTab.{database, schema}`, each
  absent for an unbound tab) and read back as data: after a relaunch the tab is
  bound again, and a database the server no longer has fails the run with the
  open's own words and never retargets the tab. A `USE` or `SET` the user runs
  in a bound tab is reset, not rewritten: the binding stays what the tab was
  opened for, the run's notice says `The next run in this tab starts again on
  {database}.` (`Binding::label`), and the next run puts the session back
  there. A bound session is auto-commit and its tabs never
  run reads at once (`ponytail:` upgrade: a session of the tab's own, which
  would also give a tab its own transaction and queue). A bound tab completes
  from the profile's own catalog (`ponytail:` upgrade: a provider per
  (profile, database) catalog). A raw filter bar takes its names from there too,
  but its columns and enum values from its tab's database
  (`completion::ColumnCaches`), so a relation only that database
  has gets none. Exporting every row of a bound tab's result is
  refused with a sentence (`Workspace::refetch`): that re-read runs on the
  profile's own session, which is another database's.
- **An object tab carries its database** (`ObjectTab::database`, stored as
  `StoredObject.database`, absent for the connection's own). Clicking a table
  under another database in the connections tree opens it through the catalog
  read for that database (`Workspace::open_object_on`), never the profile's
  own, so `main.t` under two databases is two tabs: the tab's identity and its
  grid snapshot key include the database (`matching_tab`,
  `store::object_grid_key_in`). **One accessor routes every tab-scoped read and
  write** (`Profile::connection_for(tab)` -> `Routed`, resolved on the blocking
  pool; `Workspace::run_routed` for the reads that are not a run): the
  preview, page and count, the structure and references, the check behind a
  reference arrow, Export, Import Rows (the dialog carries its table's
  database), a grid edit and the re-read after it, and the filter bars'
  completion columns. A query tab's bound run goes through the same accessor
  (`Profile::route`). The profile's own session keeps what is the connection's:
  refresh, Select Database, disconnect, `set_schema`, its catalog chain, Copy
  DDL (until it is routed by database), the transaction readout, a data file
  opened into a new tab, and the database opens themselves. Select Database
  closes the object tabs of the database it leaves; a tab of another database
  stays, and its session opens again on its next read. A restored tab of
  another database comes back by name before any connection, and a routine of
  one waits for that database's catalog.
- **A bound tab makes its connection the one in front.** Running or opening
  one is acting on a row of that connection (`Workspace::new_query_here`
  activates it), because the gate, the mode and the engine a statement meets
  are the front connection's, never the binding's. So the titlebar names that
  connection, the status bar shows that profile's mode, the palette's Objects
  and Commands scopes act on that profile, and in simple mode the explorer
  shows that profile's own tree, its own database and schema and not the
  tab's binding. The profile's own database and schema do not move: a tab's
  binding is where its statements run, not where the connection is.
- **In complex mode the tab strip lists every connection's tabs**
  (`Workspace::strip_chips`; `views::render_tab_strip`): connections in the
  order the profiles are kept, each one's chips in its own strip order. A chip
  names its connection, and for a bound tab its database
  (`views::chip_context`, `Binding::label`); in simple mode the strip is the
  front connection's alone and only a bound chip says where it runs. A chip of
  a connection that is not in front is clicked through
  `Workspace::activate_chip`, which brings the connection forward and then the
  tab, so the gate, the mode and the engine of what runs next are that
  connection's; a middle click or the close button does the same
  (`close_chip`), because a close acts on the front connection and two
  connections' tab ids collide. A right click opens `Workspace::tab_menu`
  without switching tabs. Its actions target that chip's connection alone.
  Close Left and Close Right follow the dragged order, empty groups are
  disabled, and all group closes share Close All's edit and save prompts.
  Menu hints use `ui::chord_hint` for the full configured chord. Close
  Others, Close Left and Close Right start unbound. Assigned shortcuts
  target the focused tab using the same strip order as a right click.
  Group closes keep running queries open. If activation would resume a
  parked batch, the menu asks for an explicit connection switch first.
  Next Tab and Previous Tab walk the whole strip
  and bring a connection forward when they step onto its chip. A coloured
  connection's chips carry its colour only while `color_titlebar` is on: every
  chip's icon in its ink, and the rail under the front chip in that ink
  instead of the accent (legibility: `a_tab_rail_reads_in_every_theme`). No
  chip has a fill but the one being dragged, so a tab never reads as one more
  of the pill toggles under the strip. In the flat strip, horizontal reordering uses
  connection-local keys and is limited to the front connection. Any chip
  can be dragged to an edge because `DragTab` carries its owner.
- **Split the active pane** with the split button beside New Query or
  Cmd/Ctrl+K followed by an arrow. Each leaf of `TabSplit` owns a tab
  order, selection and focus handle. `Workspace.active_pane` identifies
  the group. Each `PaneTab` pairs a profile ID with a connection-local
  tab. Focus sets the front profile and its `Session.active` for the
  title bar, sidebar and commands without resuming a parked SQL batch.
  Choosing a connection brings its unplaced tabs into the focused group. Splitting a
  scratch query copies its SQL, binding and row limit into a fresh query.
  File and object views share a tab, so only the final close retires it.
  Cycling and reordering use the full group. Close Others only affects
  the same connection within that group (`pane_tabs`). The
  connection still persists one flat list of documents.
  Drag a tab to an edge to move it into a new group, or to the centre or
  strip to join a group. `tab_drag::landing` drives both preview and drop.
  Cmd/Ctrl+K then Shift+Arrow focuses the pane across the middle of
  that edge using the measured layout. Each direction is rebindable.
  A conflicting saved shortcut or prefix leaves that default unbound.
  Hide Pane moves its tabs into a neighbour. Exit split screen restores
  the connection strip.
- **The titlebar's All connections button opens the palette on Connections**
  (`Workspace::open_connections`, also `SwitchConnection`, no default chord).
  Breadcrumbs use the palette's fuzzy matcher on local rows. A project
  switches to its first available connection, keeping the current one
  within its own project. An empty project opens New Connection there.
  Refresh uses Select Database's list or reloads the catalog without
  clearing the filter. An empty database list loads on open because the
  simple sidebar does not request it.
  A form opened from search keeps the search through the background
  credential read for a duplicate. Cancelling reconciles the catalog
  before restoring the list, since it can finish loading behind the form.
  The Connections scope is a tree
  (`palette::tree`, over the rows `palette::listed_connections` builds): the
  connections in no project first, under No project ("Connections" when
  there are no projects and another group stands beside them), then under
  Projects each project as a row of its own -- folder tile, name, connection
  count, chevron -- with its connections indented beneath it on a hairline
  guide and the projects nested in it below those, one guide a level
  (`Item::depth`), then Manage (New connection…, New project…) at the bottom whatever
  is typed. Connection rows carry their engine's logo (in their colour when
  they have one), a status dot read as the row is drawn, and the one in
  front is marked current; an empty project holds one "New connection in…"
  row. While a profile is in front, "Disconnect from <name>" heads the tree
  whatever is typed (`palette::disconnect_row`), and is never the row the
  list opens on unless nothing else matches: its label holds the name of the
  connection in front, and typing that name and `enter` must not close it.
  A profile on an engine this build lacks (`Workspace::unavailable`) is
  listed in its project greyed, its reason as the hint, with no status dot
  and never under All; `enter` goes straight to the Remove confirmation, and
  with no supported profile ⌘⇧P opens this scope to reach them
  (`palette::without_a_connection`). With connections but none in front, the
  scope opens over the welcome surface too, with the lists its rows put up,
  and any search but Commands and All lands on it. `enter` on a project's
  row folds or unfolds it
  (`Command::ToggleProject`, the one row the palette stays up for); what is
  folded is `Workspace::collapsed_projects`, by name, kept for the session,
  starting unfolded, and the project in front is unfolded whenever a palette
  opens. With something typed nothing is folded: a connection that matches
  brings the row of every project it is in above it as context (highlighted
  only where the project's own name matched), a project that matches brings
  everything it holds, the project holding the best match comes first, and
  the list opens on the best match rather than on the context row above it.
  Rows are told apart by what they are (`palette::Group`, and a project's row
  by its command), never by the header's text, so a project called "Manage"
  is its own project. A connection also matches on its host (`Item::also`),
  scored apart so a match never runs from its name into it, but highlights
  only in its name. Under All the tree is not drawn: only the other
  connections in the project in front appear, as a flat group.
  `shift-enter` (`palette_row_actions`), the trailing actions button and a
  right click open a `PopupMenu` beside a connection, project or custom theme.
  Anchor the menu outside the row's layout so opening it keeps the list and
  search in place. Dismissal returns focus to the search field. The Commands
  scope offers the actions for the connection in front plus Rename/Delete
  project over `Mode::Projects`. On a row with no
  actions `shift-enter` is `enter`. Removing a connection or deleting a
  project goes through a one-row `Mode::Confirm`, which is the only arming
  they get: it opens with nothing selected, and a click there only selects,
  so neither a held `enter` nor a double click goes through it. Nothing that
  removes or deletes, and no connection, is remembered under Recent
  (`palette::remembered`). New Project and renames take the name in the
  palette's own field (`Mode::NameProject`, checked by
  `projects::project_name_refusal` as it is typed, and offering no row for a
  rename to the name it has). File → New Project (`NewProject`, no default
  chord) opens that, or the welcome surface's name field while no
  connection is in front.
- **A profile is hidden from agents until its owner says otherwise.**
  `Profile::agent_visible` is false for every profile, including each one
  written before the flag existed. The dedicated Chat files connection
  becomes visible only after the user confirms the selected files and
  whether to remember them, or approves an agent's `open_files`, which
  remembers them. Apply that change under the profile save lock,
  invalidate old agent calls and capture the exact file identities in chat.
  File grants never imply consent to save or replay past messages.
  For existing profiles, `Command::ShowToAgents` opens the
  `agent-visibility` dialog. Its `Make visible` is the only caller that
  passes `true` to `Workspace::set_agent_visible`. It opens with
  the ring on Cancel (`first_choice`), so an `enter` held or repeated from the
  palette row that raised it cancels instead of grants, and it states the
  engine's server-side hold while the profile is Read-only
  (`Engine::read_only_hold`) and that rows an agent reads leave the machine --
  static facts, so opening it connects to nothing. Hiding is one action with no
  dialog (`Command::HideFromAgents`), because narrowing needs no consent.
  Neither command is remembered under Recent. A visible profile carries a bot
  marker on its palette rows and beside its name in the titlebar; a hidden one
  is drawn as it always was. The agent-side lookup filters to visible profiles
  before it compares names (`Workspace::agent_profile`), so a hidden profile and
  a missing one answer alike. The one other route to a change is a save in
  `save_profile` that changes where the profile connects
  (`ConnectionConfig::needs_reconnect`, an engine change included). That save
  hides a visible profile and says so, because the dialog's consent and facts
  were about the old target. A restore (`restore_profile`) that reads a visible
  profile as Postgres, because this build cannot read its engine, hides it for
  the same reason; `Workspace::new` saves that hide once every profile and
  project is in, so it waits in `AgentState::visibility_choices` until then.
  Ordinary saves write the window’s whole list of profiles. A window's
  flags are the file's
  (`Workspace::adopt_saved_visibility`, on every save and every agent call)
  except where it made a choice of its own that no save has written yet
  (`AgentState::visibility_choices`): a grant made in one window's dialog, or a
  hide, is neither undone by another window's save nor missed by the window
  serving agents.
- **Connection removal starts from the saved list.** Under the profile
  lock, verify the selected entry, target and number of owners before
  removing it. Restore can move an unsupported transport to the unavailable
  list, so a displayed index alone cannot identify an entry on disk.
  `save_removal` also commits pending policy choices and deferred view
  changes for matching owners. Only after the save succeeds may the last
  owner’s local files be deleted and keychain cleanup queued. Never schedule
  a second whole-list save just because a split pane closed.
- **An agent's call reaches the window only through the pump, and ends
  through one of three doors.** The socket's threads send `Inbound` messages
  on a channel and a foreground task hands each to
  `Workspace::on_agent_message`; a call is addressed by its `CallId`, never by
  its place in a list. A read that ran ends with its own result, through
  `land_agent_read` into `finish_read`; an approved write ends with its own
  result alone, through `finish_write`, which finds it by its bridge session
  as well as its id, since a write outlives its bridge; and everything from
  outside the call (a denial, an expiry, a hangup, a deadline, the kill
  switch) ends it through `finish_call`, which reaches a lane's read through
  `finish_read` too and only notes a hangup on a running write. Each removes
  the call by id before it replies, so a call ended by two things at once
  answers at most once, and each writes the call's one log line, so a hangup
  that arrives after the answer adds nothing; a change to what a call's end
  replies or audits has to be made on all three. A statement
  that waits for a person is drawn in the approval dialog
  (`agent-approval`): the first entry of every `dialog_layer` list, so it is
  drawn behind every dialog the user is already answering, and below the
  titlebar. Deny is its one ring stop and Approve is a single mouse click that
  works only after it has been on screen for `ARM_DELAY`, uncovered by another
  dialog or the palette, counted afresh each time it is shown again; every key
  denies, so no keystroke already in flight can approve what the person has
  not read.
  Two records are kept of a call, for two readers. The Agent activity dialog
  reads the in-memory log (`AgentState::log`, at most `AUDIT_CAP`), this
  session's own: names, a code, a time, the statement cut at `AUDIT_SQL_CAP`
  and never a row, and an approved call is labelled as one. What outlives the
  window is `agent-audit.jsonl`, beside `profiles.toml` and one per storage
  variant. Unix uses `0600` and Windows inherits the profile directory ACL.
  DBDelve appends an `outcome` line for every call and a `started` line for
  each call about to be sent to the server, a catalog listing's included, with
  no statement (`AgentState::record`, `note_started`). An approved read's is
  written at Approve, before it waits its turn on the lane, so one that a hide
  or the kill switch ends while it waits has a `started` line and was never
  sent. The two
  are paired by `(session, id)` and appended in the order the window handled
  them, never sorted by time. A statement a person approved is kept whole and
  its `started` line is written before anything is opened, and a write that
  cannot be recorded is not run; a plain read's statement is cut as it is in
  memory and its `started` line is best effort. If appending the outcome
  fails, Agent activity shows an audit warning alongside the original status.
  For a dispatched write the window also shows a notice and warns the caller
  against retrying, preserving the database status even if the file has only
  the `started` line. No line holds a row value: a
  failed call keeps only the first line of the server's error, scrubbed and cut
  where it starts to quote or bracket something (`agent::audited_error`), since
  that is where a server puts the value it names, Postgres's `DETAIL` a line
  later. The agent's answer keeps the whole scrubbed error. A value a server
  writes unquoted in its own words is the one thing the cut cannot tell apart.
  `store::AuditLog` counts the lines once and keeps the count, and past
  `AUDIT_SLACK` lines rewrites the file to its newest `AUDIT_KEEP`, verbatim;
  the cut is by count, so a call that runs across it can keep its `outcome` and
  lose its `started` line.
  A line a crash left without its end is ended before the next is written. A
  hangup withdraws a call that is still waiting for approval, and an approved
  write that is already running finishes. Quitting does not wait for one, and
  its `started` line is the trace it leaves. Hiding or removing a profile
  rejects the calls waiting on it, and the kill switch answers every pending
  call before it drops the bridge, so a waiting client reads a whole answer and
  not a bare end. The bridge, and the serving lock with it, goes only once
  `agent_access = false` is saved; a save that fails keeps both, refuses every
  call that arrives, and says so, and the kill switch retries the save. A read
  waiting its turn on a lane is checked again when it is about to start
  (`start_next`): one whose profile was hidden, here or in another window's
  saved file, one admitted for a target the profile no longer reaches, and one
  whose gate verdict changed with the mode are answered and never sent; a
  running read is left to finish. Wire version 8 nests each call’s
  arguments under `args` as `CallArgs`. The chat shim tags every request,
  including every member of a schema batch, with the private chat session.
  Only an active turn may use it. Ending the turn withdraws pending approvals,
  queued actions and reads from that turn and prevents late dashboard edits
  from landing. Already dispatched writes still finish and are audited.
  Standalone MCP calls are independent. Restart older shims after updating
  because the bridge refuses older wire versions. AI Features is gated by `Settings::ai_features` (default false, with
  no migration from `agent_access`) and configured in Settings tab "05 · AI
  FEATURES" (master switch, MCP server On/Off button pair mapping to
  `agent_access`, reachable connections with per-connection switch/remove/add,
  and the agent registration snippet with Copy for Claude Code, Codex,
  Antigravity CLI and Antigravity App). Policy lives in `Settings::agent_policy`
  (`agent::policy::AgentPolicy`) as one row per kind of call, never per tool,
  because a person decides how far to trust an agent by what a call can do:
  Schema and plans (every catalog tool, `explain_query` and `list_tabs`) and
  `execute_sql` reads default to `Auto`; `execute_sql` writes, Read query tabs
  and Open tabs (`open_query_tab`, `open_table`, `render_dashboard`,
  `update_dashboard`) default to `Ask`
  (`execute_sql` writes switching to `Auto` asks in `agent-writes-auto` with
  Cancel default); and `execute_sql` sensitive reads default to `Deny`
  (offering `Deny` and `Ask` only). Missing or unknown entries fall back to
  each row's default, never more permissive. Every workspace tool filters
  strictly through `agent_reachable_profiles` (never disclosing hidden
  profiles) and never modifies an existing user SQL buffer (`open_query_tab`
  opens a new untitled tab without executing it). There is no tool that
  closes, switches, disconnects or rearranges what the user has open: an agent
  that needs one of those asks the user. An approved write that lands reads the
  profile's catalog again if it is connected, so the sidebar shows what the
  agent created. Window-requiring workspace actions queue onto
  `AgentState::pending_ui_actions`,
  drained via `window_handle.update` and `Workspace::render` (and swept on hangup,
  hide or kill switch). A denied tool or class is answered `refused_by_policy` and audited
  before anything is sent, `list_tools` in the shim reads `[settings.agent_policy]`
  from `profiles.toml` to omit denied tools, and an `Ask` tool
  waits in `agent-approval` showing the tool name and its arguments.
  For listing, inspecting and updating live dashboards, the user grants
  access explicitly per tab. A Deny on schema, ordinary reads or Open tabs
  still wins. Creating a Luau dashboard always needs Open dashboard.
  The titlebar
  mark has three states and is the same in all three titlebars: nothing while
  `ai_features` is off or no bridge runs, the MCP logo dim while one listens
  alone, and lit with the count of waiting calls once a shim is attached or a
  call waits. Hovering the mark shows a compact preview; clicking toggles the MCP
  popover (`render_agent_popover`, dismissed by Escape in `tabs.rs` returning
  focus) with status, waiting calls and Review, the policy rows, the registration
  command, Activity log, AI settings and Disconnect agents. Nothing in it
  animates. The approval dialog starts below the titlebar, so while one waits the
  mark and its popover can still be clicked; the popover pauses Approve arming
  while covering the dialog, and the keyboard stays with the dialog, where every
  key denies.
- **One window serves agents, and the lock beside the socket says which.** The
  window that binds on Unix holds an exclusive `flock` on `agent/s.lock` for as long as
  it serves, and the kernel lets go of it if the process dies. A window that
  cannot take it is told another one serves; one that takes it owns the path,
  so a socket already there is a crash's leftover and is replaced, and the
  socket it removes on stopping is its own. A connect is never what decides
  this: a socket with a full backlog refuses a connect as a stale one does. A
  Windows listener holds an exclusive file lock and publishes a fresh local
  pipe name beside it, so a stale name cannot route a call to another variant
  or a previous session. While holding the lock it can reclaim a leftover
  32-digit hex ID or an empty or zero-filled discovery file up to 32 bytes.
  It leaves the file alone if it is a reparse point or has unrecognized
  content. The pipe DACL
  grants only the current user access, and
  the shim checks the pipe owner before sending SQL. On every platform a
  connection's first frame must arrive whole within its time, not each read
  within it, so a peer sending a byte at a time is closed as a silent one is.
- **No connection is a state, not a prompt.** With no profile in front
  (`Workspace::active` is `None`) and no form open, the window is the welcome
  surface (`Workspace::render_welcome`): New project, New connection, each
  project with an Add connection of its own, and a Theme row whose button
  opens the theme palette, so a first launch can leave the opaque default
  before connecting anywhere. Once there are connections it is home: they are
  listed first, ahead of the engines, grouped as the Connections scope groups
  them (No project, then each project with its own hung beneath it), each
  row the palette's (logo in its colour, name, endpoint, a status dot while
  it is open in the background), and a click or `enter` on one activates it.
  An agent's approval and the visibility dialog a row opens are drawn there
  too, since the connections they are about are listed.
  ⌘⇧P there opens Commands on the surface's own verbs
  (`palette::welcome_items`: new connection, data file, project, imports,
  themes, fonts, Settings), plus the connections, and nothing that needs a
  connection in front is listed. `profiles.toml`'s `active` names the profile
  in front; written without one, the next launch starts home and connects
  nothing.
  Importing from DBeaver or TablePlus starts there too, or from the File menu
  and the palette once connections exist, never from over the connection form
  (its root does not answer `ImportConnections`, so nothing typed into it is
  lost). Import deduplication treats a blank port as the engine default only
  without a service: beside one, the file supplies it, so even an explicit
  default port can name a different server. Before anything is added,
  `render_import_choice` asks which project the new connections join
  (`PendingImport`): "Imported from <client>" by default, made if it is new
  and joined if not, an existing project, or none. While it asks, the
  palette draws over it, so it lists nothing that could change the answer or
  take away the project it names (`palette::waits_for_import`): the
  Connections scope is empty and says why, and the rows for New Project,
  Rename and Delete project, moving a connection to or out of a project,
  New connection in a project, and Remove connection are left out, as are
  the lists they open. A palette opened before the question came up is
  checked again when a row is confirmed. The welcome surface's New Project
  is refused too.
  Nothing forces a connection on a first launch, the form can always be
  cancelled, and removing the last connection lands back there. Settings opens
  there too. `note` writes to `welcome_notice` while it is in front, and a
  refused project name gets a line of its own (`project_name_error`) so it
  never covers that notice.
- **Whatever closes over a surface hands focus back by name**
  (`Workspace::refocus_front`): `editor_needs_focus` for a tab,
  `welcome_needs_focus` for the welcome surface. Reading what holds focus
  instead does not work: that is checked against the last frame, where the
  field that just closed still sat inside the same `track_focus` floor, and a
  window left focused on a dead field has every binding dead.
- **The keyboard has a route between every surface of a tab.** Toggle
  Editor / Results Focus (`secondary-k r`) moves it between the buffer and the
  grid in front (`Workspace::front_grid`: one drawn, with a row in it; a plan
  or the run's messages have nothing to step through, so it stays put), and
  `result_grid::take_keyboard` hands the library the ring's row so its arrows
  step from where the ring is. A structure tab's grid takes focus like a data
  tab's, its handle held by the loading line until the grid is drawn, and a
  relation's by the message that stands in for an empty result. Focus
  Sidebar (`secondary-k e`) puts the keyboard in the explorer's tree, which
  the library draws with a handle of its own; `Workspace::explorer_focus`
  wraps it so `escape` and Toggle Sidebar can tell the keyboard is in there.
- **The e2e harness (`src/workspace/e2e.rs`) has gotchas.** A test never
  waits on a statement that is still running: a running tab re-arms its clock
  and streaming timers, the test scheduler fires them at once, and
  `run_until_parked` (so `simulate_keystrokes` too) never returns. Assert on
  what a chord resolves to instead, or run to completion first.
  `simulate_keystrokes` sends key-down only, so a focused button, which clicks
  on release, needs `press` (down and up). A queue of plain reads runs each on
  a connection of its own, on threads the scheduler does not own, so a test
  that runs more than one statement calls `cx.executor().allow_parking()`
  first. Focus moves that wait for the next frame need `settle`.
- **Per-profile timers are one-shot tasks on the profile**
  (`src/workspace/timers.rs`). Keep-alive is the first: `Profile.keep_alive_task`
  holds a `background_executor().timer`, replaced to re-arm and dropped to
  cancel, and it is re-armed after each round lands rather than repeating. It
  is off unless the profile sets `keep_alive_seconds` (10 to 3600; the form refuses
  outside it and a stored value outside it restores as off), so a
  profile that never asked arms nothing. A round pings every session in
  `Profile::sessions_to_ping` (its own and each one open for another database)
  through `spawn_blocking`, each by `try_lock`, so a session a statement holds
  is skipped and never waited on; it is skipped whole while
  `Profile::any_transaction_open` holds; and a failed
  ping stops the keep-alive until the next connect without a word, the lost
  session being found on its next use. Only engines with `EngineSpec.keeps_alive`
  are pinged (Postgres, MySQL, MariaDB, SQL Server, Redis); each ping is
  `try_lock`, leaves a session never logged in or dialled alone, and a Redis
  session with a `MULTI` open too, where a `PING` would be queued. A Postgres
  or Redis ping with no answer within `db::PING_WITHIN` closes its session
  before letting go of it, so the next statement finds it lost instead of
  waiting behind the ping. A MySQL or MariaDB `COM_PING` gets the same bound
  and the same close by setting its socket's timeouts for the ping alone, on
  Unix only: the driver exposes no socket on Windows, where the ping has no
  bound. A ping writes no profile field: it is not
  the user's activity. In the e2e harness `run_until_parked` does not jump to
  timers but `advance_clock` fires them, and a test that then blocks on a
  future must drop an armed timer first (`set_behaviour` with `keep_alive:
  None`), because the scheduler jumps to the next timer when it would park.
  `advance_clock` also runs every task that is ready, so a test that needs a
  call still in flight when a timer fires holds it open on something that
  only the clock or the test releases, never on the scheduler's order.
  The idle close (`idle_timeout_minutes`, 1 to 1440 by the same rule,
  `Profile.idle_task`) is the second:
  it shares `disconnect`'s state change (`close_sessions`) but keeps the tabs,
  the buffers and the profile's place in front. Idle time counts from `Profile.last_activity`, read from
  `background_executor().now()` so `advance_clock` moves it, and only the user's
  own work moves it (`mark_activity`: a statement's start and landing in
  `execute_unchecked`, `run_routed`, the catalog reads, a connect landing);
  keep-alive pings never do. The timer sleeps to the deadline
  and checks it then, so use moves it with no re-arm per event, and the deadline
  closes only a connected profile: one whose session was lost keeps its failure
  and drops the timer, as `keep_alive_due` does. The deadline
  passing does not close a profile that has work unfinished, front or not
  (`idle_blocked`): a transaction, a bound session's transaction, a running
  statement, a queue awaiting or holding statements, an import into it, an
  export from it, a grid with unapplied edits (`unapplied_edits_of`, of that
  profile, not the front-only helper). A
  blocked profile waits a whole timeout more, counted from then: re-arming
  from `last_activity` would be a wait already over and fire at once, for ever.
  An idle-closed profile comes back by use: a plain Run in its query tab is
  parked on `runs_on_connect` and `begin_connect` starts, the landing's
  `run_waiting_files` then hands the statement to `execute_sql`, so the mode
  gate judges it when it runs; a connect that fails drops it and the text stays
  in its tab. A relation tab visited on it (`load_relation`) and a tree expand
  connect it too, and the status bar offers Reconnect as it does for a failed
  connection. A confirmed Refresh of restored rows parks the saved read and
  its result slot on `refresh_on_connect`. A different chip may be in front
  by the time it lands, so it rechecks the original grid, statement, binding
  and pending edits before going through the mode gate. Other refreshes,
  Explain and an edit's read-back still need an open connection.
- **A dialog's keyboard is its ring** (`Workspace::dialog_layer`): the layer
  holds focus, and `left`/`right`/`tab` step a ring across its buttons and
  then its one other control, the "Don't ask again" box (`enter` or `space`
  ticks it; on the unreadable prompt it is the app-wide opt-in, set only when
  Run once is pressed with it ticked) or the import question's project (`enter` lists the projects in
  the palette). `space` never presses a button: a space typed on as a prompt
  takes the keyboard would otherwise press Run. Import Rows has fields and
  lists of its own, so it has no ring: Tab moves real focus through it,
  kept inside the dialog and passing over the preview grid and the SQL,
  which bind `tab` themselves and would never let it out, and `enter`
  propagates to whatever control holds focus, so in a field it never imports.
- **A profile owns a `Session`**, and a session owns two lists of tabs:
  `queries: Vec<QueryTab>` and `objects: Vec<ObjectTab>`. `Tab` is
  `Query(u64) | Object(u64)` and `active: Tab` says which is in front.
- **A dropped session turns the profile `Failed`, not just the statement.**
  After a run fails, `Connection::is_lost` asks the driver whether the
  session survived (Postgres's closed flag, MySQL/MariaDB's `COM_PING`; the
  other engines redial on their own and answer `false`). A lost one sets
  `ProfileState::Failed`. With Auto-reconnect enabled, a lost primary session
  gets one fresh connection after the failed run lands and its queue stops.
  The startup script runs as on a manual connect. Never replay the failed
  statement (its effects may have committed) or reload a preview into a retry
  loop. A transaction, manual commit or unfinished work (`idle_blocked`) leaves
  recovery to the user. A lost bound session still reopens on its next use.
  A failed profile offers `ui::reconnect_button`
  (dispatching `RefreshConnection`) beside the status bar's message and under
  a query's error, where the failure is already being read. `ui::status_dot` draws a
  profile's state the same way in the status bar and on each connection row in
  the palette.
- **Disconnect closes the connection in front and leads home**
  (`Workspace::disconnect`: the palette's Commands and Connections scopes,
  File → Disconnect, and `disconnect`, unbound by default). Only that one:
  others open in the background stay, as a switch leaves them. It is refused,
  as Select Database is, while a grid of the profile holds unapplied cell
  edits, an import runs into it, or an export of every row runs on it (home
  has no status bar to cancel it from). Otherwise the buffers are written, an
  import dialog not yet running is closed (its column lookup answers by file,
  not generation), data files waiting on the connect are forgotten (their
  statements stay in their tabs), every query and relation tab's run and
  count are cancelled over the connection before it goes, since a task left
  going holds a clone of it, the generation moves on so a connect or an
  answer still out is dropped (`issued_to`), and the connection is dropped,
  which rolls back an open transaction, said in the notice. Tabs, buffers and snapshots stay, the
  relation tabs' rows marked stale, so picking it again opens where it was.
  Editing an idle profile never opens it; the edited config is used when it
  is next picked.
- **The editor keeps its session during the initial catalog read.** On native
  SQL Server, Postgres, MySQL and MariaDB, the relations, routines and database
  list share one short-lived login from the live connection. A clone alone
  would queue Run behind the catalog's session lock. If the extra login fails,
  Refresh can still use the open session. The profile's last list of schemas
  and relations can fill the explorer and completions after login, while the
  server answers. The list belongs to the same target, resolved filters and
  startup script. Service profiles can change targets behind a name, so they
  skip the cache. The file lives with the profile's grid snapshots and holds
  no comments, routine text or rows. Only a live answer resolves routines or
  supplies the hidden tables for the filter picker.
- **Refresh keeps the session; only a dead one is replaced.**
  `RefreshConnection`, from `Cmd+Shift+R`, the palette and the titlebar's button
  alike, runs `Workspace::refresh_schema`: the relations and routines are read
  and land together, sizes follow, and the object tabs go stale as they do on a
  reconnect. An open transaction, a `SET` and a temporary table survive it: the
  read runs over the open session, or beside it during a transaction, which a
  failed read would otherwise abort. The sidebar keeps its rows, folds and
  selection because `explorer::tree` ids rows by name. A failed read leaves
  everything as it was and says why, unless `Connection::is_lost` says the
  session is gone, when it reconnects. With no session at all it connects, which is how
  `ui::reconnect_button` still works through the same action. The palette's
  Reconnect is the explicit replacement, for a socket that hangs.
- **A profile's database is the one it opens, and Select Database moves it.**
  On an engine where `Engine::switches_database`, `Workspace::set_database`
  writes the picked name into the profile's config, persists it and
  reconnects, so the next launch opens there too; blank is the server's
  login default. It closes every object tab first, and their grid snapshots
  and `pending_objects` with them, because those are keyed by schema and name
  within the profile, not by database, and would name relations of the
  database left behind. Query tabs keep their SQL but drop their results,
  queued ones and snapshots included, because those rows belong to the old
  database and an edit staged on them would be applied to the new one. A
  switch with unapplied cell edits on any grid is refused rather than
  discarding them. On DuckDB (`Engine::switches_database_in_session`) the
  databases are the ones attached to the instance, which reopening the file
  would detach, so the same switch is a `USE` on the connection already open
  (`Workspace::use_database`): no reconnect, a new generation and a fresh
  catalog, and a `USE` that fails puts the profile back where it was. The
  database the file opens as is stored blank, so a renamed file still opens.
- **Where `Engine::picks_schema` (Postgres, Snowflake, DuckDB), the titlebar
  picks the schema unqualified names resolve in**, without a reconnect: tabs,
  results and staged edits stay, since every name DBDelve writes names its
  schema. `Workspace::set_schema` records it on the profile and on the live
  connection, which applies it to the sessions open and to every one it opens
  later. Postgres puts it in front of the session's own `search_path`, and
  refuses inside a transaction, since a `ROLLBACK` would undo it;
  Snowflake sends it with the user's statements only; DuckDB `USE`s
  `database.schema`, which a `ROLLBACK` does not undo. MySQL and MariaDB have
  no schema apart from the database, and SQL Server's default schema is the
  login's (`ALTER USER … WITH DEFAULT_SCHEMA`), with no per-session setting.
  A picked schema that is gone when a Postgres or Snowflake profile connects is
  kept, and names resolve past it or fail in the server's words; DuckDB's
  `USE` refuses one, so its connection opens where nothing is picked, or on the
  picked database without the schema, and the profile drops what was not
  there and says so (`Connection::unpicked`). A dropped database closes what
  the profile held of it on the next frame (`Profile::left_database`), as a
  switch does. An attached database always goes this way after a restart,
  since `ATTACH` lasts as long as the instance.
- **Both kinds are addressed by id, never by index.** A result comes back
  carrying the `Tab` it was issued for, and an id that no longer resolves drops
  the result rather than landing it somewhere. Indexing would put a slow query's
  rows into whatever tab had slid into that slot.
- **A `QueryTab` owns its own editor, grid, `QueryState`, file binding
  (`file`) and `last_query`.** Do not reintroduce a single shared editor
  for anything.
  Results visibility is per tab and not persisted. The first streamed result
  reveals a hidden pane; hiding it again lasts through later batches while
  fetching continues. Completion reveals readable results again.
- **A selection holding more than one statement runs each of them in turn, one
  chip per result set, unless every one is a plain read, when they run at
  once.** `sql::queued_statements` splits it and `Queue` on
  the tab is the queue: `remaining` is what has not gone out, `done` holds a
  `Finished` per result kept, and `showing` says which of them the tab's one
  `query`/`results` pair is displaying. A SQL Server batch or a MySQL or
  MariaDB `CALL` can land several sets from one submission. Every statement
  in a multi-statement run has a chip from the moment Run is pressed. Those
  not yet sent read "queued" and cannot be selected. Each
  statement goes out through
  `execute_sql` separately, so `sql::classify` and `sql::gate` answer for each
  one on its own and a statement the gate stops parks a `PendingRun` the rest
  wait behind. Nothing else changes: one statement -- selected, or the one
  under the cursor with no selection -- takes the old verbatim path, comments
  and spacing intact, so this adds a case rather than rewriting the one that
  was there. Two consequences are worth stating. The split costs the implicit
  transaction a single Postgres `simple_query` submission used to give a
  multi-statement selection, so a failure part way leaves the statements
  before it committed, and its error says how many
  (`Queue::committed_note`), only when that is certain: no transaction open,
  no session setting changed (one may have turned autocommit off), no
  transaction control in the queue, and no procedure call, block or
  statement sqlparser cannot read before the failure (`sql::runs_unseen`),
  since its body may have done either. An explicit `BEGIN`/`COMMIT` in the
  selection still works, since the session holds it across submissions. And a statement that
  fails raises a Stop/Continue decision (`Session::queue_failure`) rather
  than deciding for the user, while a Cancel ends the queue without asking,
  because a cancel was already the decision.
- **A queue of plain reads runs at once, each on a connection of its own**
  (`session::runs_at_once`, `Workspace::run_at_once`). Plain is
  `sql::plain_read`: every statement a query `classify` reads as a read, so no
  `SET`, `USE`, transaction control, declaration or `SELECT … INTO`, no call
  whose answer is the session's (`nextval`, advisory and named locks,
  `LAST_INSERT_ID`, `SCOPE_IDENTITY`, `@x := …`), and on MongoDB a read with
  no `$out` or `$merge`. And only while `Profile::in_turn` is `None`: what the
  user's statements left on the session (`sql::leaves`) -- a transaction
  still open (`in_transaction`, opened by `BEGIN`, ended by `COMMIT` or
  `ROLLBACK`, read off what was sent rather than asked of the server; an end
  is marked only once it lands, and not at all when a Cancel dropped it
  unsent, `Profile::end_landed`), or a
  `SET`, `USE`, temporary table or one of those session calls
  (`session_changed`, until the next connect)
  -- which a fresh connection would not see. A read, a `SHOW`, an `EXPLAIN`,
  a statement nothing can parse and an autocommitted write or DDL leave
  nothing. A queue of reads held in turn this way says why in the notice.
  Every entry is in `done` from the start, in `Idle`, and runs through
  `execute_unchecked` with its `session::Lane`: the profile (by id and
  generation) and run (its shared token) it was issued for, and where it
  starts in `Queue::sql`. It lands in its own entry, found by that key and
  never by position, because a SQL Server batch landing several sets puts
  results ahead of those still running, and only while the tab still runs
  that same run; a switch to another profile meanwhile changes nothing about
  where it lands. Each statement's blocking call runs on `blocking`'s capped
  pool (`spawn_blocking`), as every blocking call does, not on GPUI's
  background executor, which has a thread per core and would be filled by
  them; a Cancel runs on a thread of its own (`spawn_cancel`).
  `Connection::query_alongside` opens the connection the way the
  profile's was (its tunnel, password and timeout; Postgres and MySQL share
  its side session; the Read-only hold is put on it too) and drops it when the
  statement ends; Snowflake and MongoDB run it on the profile's own, which
  already runs statements side by side, and so does any engine whose server
  refuses another connection, behind the profile's other statements. There
  Cancel stops it only once it holds that connection (`Fetch::held`); while
  it still waits its turn, Cancel drops it unsent and leaves the statement
  ahead of it alone. At most `STATEMENTS_AT_ONCE` (8) are
  out together; the rest start as those land. Each is the lone statement on
  its connection, so it streams and stops at the row limit as a single run
  does. A failure stays on its own chip and the rest carry on, with no
  Stop/Continue to raise. The tab's own slot is `Running` under a
  `CancelToken::alongside` that only names the run; each statement runs under
  one of its own. So Cancel stops the statement on screen and the rest carry
  on, while with a finished result on screen it stops every one still out, as
  closing the tab does, and drops those not yet sent. Nothing else runs on or
  is written over the tab (a refusal goes to the notice) until the last has
  landed and `land_lane` gives the slot the last statement's result, as a
  queue run in turn leaves it. The slot streams nothing meanwhile, so the
  status bar reads the statement on screen instead (`Queue::at_once`).
- **A run's server messages ride on `QueryState::Complete { messages }`**, so
  they follow the state wherever it goes: into a queue's `done`, through a
  lend and back, onto a restored tab. `QueryTab::messages` reads them
  statement by statement (the slot's live state for the slot, `done` for the
  rest), and the switcher offers a Messages chip once any statement said
  something, with or without a queue.
- **History is what a buffer sent, each statement once, with its last run.**
  `store::HistoryEntry` is a line per event in `.history.jsonl`: one as a run
  is sent (`sql` and `at`) and one as it lands, under the same pair, with its
  time, rows or server count, cap, error (cut to 500 characters) or cancel.
  Reading keeps each statement's latest run by `at`, the later line on a tie
  and an untimed line below any timed one, so the outcome supersedes the
  start with no id between them, an earlier run of the same statement that
  lands last never stands in for the later one, the file stays append-only,
  and a run the app quit under keeps its start. The session's list
  (`sql::remember_statement`) keeps the same rule. A line from before runs were timed is a
  bare JSON string and reads as an entry with only its statement. Only a run
  recorded as it was sent gets an outcome, so the rules for what is history
  (`execute_unchecked`) are the rules for both lines, and each statement of a
  queue lands its own. The outcome is written before anything asks whether
  the tab, the count or the session it ran for is still there, since a run
  closed or reconnected under still ran; with no tab to count what streamed,
  its rows are left unknown (`queries::answered`). The palette's History scope hints each row with these
  (`history_hint`), and offers a Status filter (a cancelled run is neither
  Succeeded nor Failed) and a Sort (Newest is the list's own order, by match
  while typing; Slowest and Most rows put unmeasured runs last). `secondary-k f`
  and `secondary-k o` cycle them, scoped to `Palette > Input`: an Option
  chord types a character on macOS and would take it from the field, and the
  unscoped `secondary-shift-f` (Format Query) and `secondary-shift-s` would
  each win over a scoped binding. Both
  reset when the palette opens, so a filter left on cannot hide a run later.
- **`showing_messages` is a tab flag beside `showing_plan`, not a value of
  `Queue::showing`.** Selecting Messages leaves the selected result to return
  to, and a no-queue run can still offer the chip. It resets when a run
  starts, not per statement, and is read through `messages_shown`, so a flag
  left on over a run that said nothing falls back to the result. While shown it
  stands in for the result, so `query_insert_target` yields nothing.
- **An empty MongoDB result survives a restart.** `StoredGrid::empty_document_rows`
  identifies a document result even when it has no fields to infer columns
  from. Explain can save a plan before the first read, and server messages
  can survive on their own. Neither supplies a query for Refresh. A fresh command
  with no results or messages removes the previous result's snapshot.
- **`Queue::awaiting` is load-bearing.** A finished queue stays on the tab so
  its results can still be switched between, and every completion on that tab
  reaches `advance_queue`. Without the flag an ordinary Run, a header sort or
  a grid edit on such a tab would land in `done` as another of the queue's
  statements. A restored queue has it false and `remaining` empty for the same
  reason: it is a strip to read, not a run to resume.
- **A view's sorting is its own (`session::Sorting`).** `Server` is the header
  click `AGENTS.md` hard rule 1 describes. `Client(keys)` reorders the rows already held
  (`ResultGrid::sort_in_memory`) and runs nothing, so a relation sorts only the
  page on screen. A view starts from the Default sorting setting and is
  switched from the status bar. Client keys are column expressions
  (`filter::sort_expression`) resolved against each result as it lands
  (`ResultGrid::with_client_sort`), so a page turn or a re-run comes back
  sorted the same way. They are never written into a relation's `sort` or a
  snapshot's `order_by`: those rebuild the statement, and an in-memory sort
  must not reach the server unasked. Rows are reordered in place rather than
  through a display permutation, so every row index in the grid names the row
  on screen; pending edits move with their rows.
- **A view's edit mode is its own (`session::EditMode`).** `Classic`, the
  default, is how editing worked before a view had a mode: cell edits are held
  until Save shows their `UPDATE`s (the review on a table, and on a query tab
  whose apply is verified; the buffer on a query tab whose apply is not,
  `Target::reviews_query_apply`). `Draft` holds every edit until Apply goes through the review; `Row`
  sends a row's `UPDATE` as the row is left (a ring move off it, or a step key
  past the grid's edge from a cell's input) or saved, with no dialog
  (`AGENTS.md` hard rule 1 says what that send still passes). The send is
  re-read and compared before its `UPDATE` (`Refresh::Row::verify`, the one
  step of `lone_verification`). It lives on a relation tab beside `sorting`, is
  switched from the status bar's `Edit: <mode>` menu (`actions::SetEditMode`)
  or the palette, starts from the Default edit mode setting
  (`StoredSettings::edit_mode`, `Classic` unless chosen, and the only part of
  this that is persisted; a slug this build cannot read is `Classic`), and the
  menu is offered on every target whose relations are edited
  (`Target::edits_relations()`, `views::view_edit_mode`). Row is among its
  modes only where `Target::keeps_edits()` holds (`EditMode::on` turns Row
  into Draft anywhere else, and `EditMode::offered` is what it leaves):
  Postgres, MySQL, MariaDB, SQLite files, Turso, DuckDB, SQL Server and a MongoDB
  collection (the verified send is one `updateOne` re-read by its `_id`,
  `sql::row_read`'s MongoDB arm). Every target that offers Row verifies its
  applies, so a Row send has one path: a `Refresh::Row` with no
  `Verification` is refused in `execute_unchecked` and nothing is sent. A
  Snowflake table has no menu because its keys are unenforced. A MongoDB
  query tab never offers Row. A profile saved
  onto another target puts each open table in a mode that target offers
  (`Workspace::save_profile`). Staged edits are never turned into Row sends by
  a switch: a switch into Row is refused while the grid holds edits, so a
  multi-row draft is not sent unreviewed one row at a time
  (`Workspace::set_edit_mode`). Cell edits carry between Classic and Draft.

  A Row send that is refused, whether its row drifted, was gone, or its
  `UPDATE` counted other than one row, keeps the row's edits and the ring,
  says what happened (`Nothing was applied. Row id = 1 does not match the row
  as it was read.`) before `ROW_KEPT`'s sentence, and Esc puts the row back as
  it was read. A success replaces the row from the read-back taken inside the
  transaction.

  The one writer of a Row send is `Workspace::save_row`; Save and the funnel
  are its callers. The funnel is `ResultGrid::take_left_row`, which marks the
  row the ring leaves while it holds edits or an input, and
  `Workspace::flush_left_row`, which runs on the grid's `SelectRow`,
  `ClearSelection` and `SelectColumn` events. It first stages the text of an
  input the move closed (`ResultGrid::commit_closed_input`) in every view and on
  a query tab's grid alike, and sends only in a Row view. Every close of a
  cell's input (Enter, Tab, Shift-Tab, Up or Down, a Row view's edge key, a click
  away) commits by `ResultGrid::commit_text`, where text equal to the input's
  seed (`edit_seed`) is nothing typed, on every row: an untouched input leaves a
  NULL, a staged NULL or DEFAULT (each seeds empty) and an added row's untouched
  cell alone, stages nothing, sends nothing in a Row view and asks nothing of
  the mode. The empty string over a NULL is written by `SetEmpty`
  (`Set Value to Empty` in the cell menu where `offers_empty` holds,
  `Set cell to empty` in the palette). A step key
  at the grid's edge with an input open is handed to the workspace as
  `StepPastEdge`: in a Row view it commits the input and sends the row, the ring
  left on the cell, and in a Draft view or on a query tab it leaves the input
  open. The send is `Refresh::Row`: it writes
  the `UPDATE` and, in the same verified step, reads the row back by its key
  (`sql::row_read`). The landing replaces that row where it stands
  (`ResultGrid::replace_row`) and clears the cells that were sent
  (`clear_sent`), so a cell staged while the send was out stays staged. The
  grid knows the cells that are out (`ResultGrid::begin_send` to `end_send`):
  one put back to its fetched value meanwhile stays staged, since the landing
  writes the sent value over it, and is dropped if the send is refused; Esc
  leaves that row alone until the server answers. A vanished or unreadable
  row has its sent cells cleared all the same and reads the table again
  instead, unless a row of the tab still holds edits: that read would send
  them, and nothing is sent without the user's act, so those rows are kept,
  the tab is marked stale and the status line says the rows were not read
  again. A step's read-back
  is checked with `sql::is_generated_select` before anything is sent; one that
  fails the gate refuses the whole step, so the `UPDATE` does not run either. A send is refused while a review
  covers the tab, and a tab sends one row at a time.

  A refused send (the server's, the gate's, or a mode that stopped it) never
  sets `Failed`. The row keeps its edits and is marked with the message
  (`ResultGrid::send_failure`, drawn on its number), the ring goes back to it
  (`result_grid::snap_back`) unless the user has moved on, and Esc puts the row
  back as fetched (`Workspace::revert_active_row`).

  Revert Cell (`Workspace::revert_cell`, the cell menu and the palette; no
  key, since Ctrl+Alt+Backspace ends an X11 session where that is enabled)
  drops one staged cell and leaves the row's other
  edits, in every edit mode and on a query tab alike, since they share the
  grid's pending set. It asks what staging asks (`may_stage_into`): a batch
  already on screen was generated from that set. It never touches an added
  row's cell, which has no fetched value to return to, nor a cell out in a Row
  send (`ResultGrid::can_revert`). A refused row keeps its mark until its last
  edit goes (`discard_cell`), since the message says why the server refused
  what is still staged. It changes the grid only: SQL an Apply already
  appended to a query tab's buffer is the user's text and stays.

  Every action that would replace or leave the rows saves the dirty row first
  and goes ahead only when that save lands: a page turn, row limit, sort,
  filter, refresh, tab switch, tab close, a switch to Draft. This is
  `Workspace::held_for_edits`' Row branch, so a Row view meets the discard
  prompt the next bullets describe only over a row the server has refused. The
  action travels with the send as data (`Refresh::Row::then`, an `AfterEdits`)
  and is released by the landing into `Session::resume_after`, which render
  drains through `Workspace::resume_released`; only a write that landed releases
  it, and every other way it can be dropped (a refused or stopped send, a
  closed connection, a landing behind another connection, an action already
  waiting, the prompts being cleared) restores what the action had already
  changed (`Session::put_back`).

  A row the server refused stays marked until it is edited, reverted or sent,
  so an action that meets the mark does not send the row again: it raises the
  Discard / Cancel prompt (`PendingDiscard::row`). Discard drops that row's
  edits alone and carries the action out, which sends any other dirty row
  first; Cancel keeps everything. The refusal's notice says Esc puts the row
  back.

  An `UPDATE` matches on the key alone, in both modes, but the apply that
  sends it first reads the row again and compares it with the row as it was
  fetched, so a row changed on the server since is refused and not overwritten
  (`Verification`). A stale edit (`StaleEdit`) is a different check, on a
  restored grid.
- **A draft holds added rows and marks.** In a Draft view of a relation tab on a
  `Target::keeps_edits()` target (`row_edits()`, or MongoDB below), `NewRow` (Insert) adds a grid row and
  `DeleteRow` toggles a mark on the selected rows (the palette's `Mark row for
  deletion`, offered while `has_markable_row` holds, else `Delete row…`). A
  Classic view keeps the insert form and the `DELETE` review: one row's, or
  with several rows selected a `Delete rows` review of one `DELETE` each,
  written and checked as marks are (`Workspace::delete_rows`); Row mode
  reviews the same. What Delete row does on a grid
  (`queries::row_deletes`, a `RowDeletes`) is pushed into it beside its row
  washes, so the row menu offers it last, in a group of its own, under the
  name of what it does there (`ResultGrid::delete_label`: `Delete Row…`,
  `Delete N Rows…`, `Mark N Rows for Deletion`, `Unmark N Rows for
  Deletion`, `Remove N Added Rows`, each singular for one), and leaves it
  out where several rows are picked and only one is deleted at a time. The
  palette counts the same rows (`Workspace::nameable_rows`: `Delete row…` or
  `Delete N rows…`). A Delete row reads the selection, and the active cell's
  row only where no row has been picked. A
  Classic view paints no whole-row washes (`ResultGrid::set_row_washes`); a
  switch into
  Classic is refused while the grid holds an added row or a mark. Added
  rows live beside `pending` (`ResultGrid`'s added rows) and are never sorted
  or written into a `sort`; marks follow their rows through a sort. Deleting an
  added row removes it. The count is cells, added rows and marks together, and
  it drives the Apply/Discard cluster and the status bar's `N pending changes`,
  the palette, the switch refusals and the requery prompt. Apply opens one
  review titled `Apply draft`, whose text is `DELETE`s before `UPDATE`s before
  `INSERT`s (`sql::draft_batch`), gated as a whole and checked for key and table
  by `sql::draft_deletes_match` and against `marked_count`, so a dropped mark
  refuses the draft. A successful reviewed relation-tab apply clears the whole
  draft and re-reads; a failure keeps all of it and applies nothing (a MongoDB
  one keeps what did not apply, below). While a transaction the user opened is
  open on the connection, a verified apply is refused with a notice and the
  draft kept (`session::APPLY_IN_TRANSACTION`, see `docs/agents/gates.md`), as
  are a New row form and a Delete row review, before either opens, and a switch
  into Row, which sends nothing while it is open.
  A row is washed by its state in the theme's added, updated and deleted
  tokens, and its gutter carries the `debug_selector` `row-added-N`,
  `row-updated-N` or `row-deleted-N` for a test to find.
- **A MongoDB collection has a Draft view too (`ordered_edits`).** On a
  built-in MongoDB target that edits rows (`Target::ordered_edits()`, and so
  `Target::keeps_edits()`, which is `row_edits() || ordered_edits()`), a Draft
  view of a collection takes added documents (`NewRow`), marked documents
  (`DeleteRow`) and staged cells like a table's, and Apply opens the same
  `Apply draft` review, written by `mql::draft_batch` through
  `sql::draft_batch` and checked by `sql::draft_deletes_match` against the
  marks. The four call sites that decided by `row_edits()` (`kept` in
  `execute_unchecked`, `has_markable_row`, `new_row`'s in-grid row, `delete_row`'s
  marks) ask `keeps_edits()`, and so do `EditMode::on` and the Row control
  (a MongoDB `updateOne` is read back by its `_id`); only the
  conformance filters stay on `row_edits()`. The review carries a
  `Verification` (`Engine::verifies_applies` is true for MongoDB): each fetched
  cell with its `$type` tag, each `updateOne` and `deleteOne` with the `find` of
  its `_id`, applied by `Connection::apply_verified`'s MongoDB arm, which has no
  transaction. The apply is therefore ordered and not atomic: `deleteOne`s,
  `updateOne`s, `insertOne`s, one at a time, stopping at the first the server
  refuses or counts other than one. A MongoDB send no longer blanks the grid;
  a removal by identity takes its place: a send keeps the grid, a
  success clears the draft and reads the collection again, and a stop part way
  has the statements before the failed one on the server, so those rows leave
  the draft (`ResultGrid::drop_applied`, by the `_id` a marked or edited
  document was fetched with, or by the place of an added row among the added
  ones, since inserts run last and the applied ones are a prefix) and the rest
  is kept. The identities are taken when the review is written
  (`Verification::identities`), so a sort in memory while the apply was out
  cannot point the removal at another row. The review is dropped with them,
  because its text still holds the statements that applied; Apply writes the
  rest afresh. The error says which applied and which did not: `Statements 1 to
  2 were applied and have left the draft. Statement 3 (added row 1) failed:
  <server text>. Statements 4 to 5 were not sent.`, `INSERT`, `UPDATE` or
  `DELETE` and the count for a wrong count, and `Nothing was applied.` when the
  first stopped it. A drift wrote nothing and says what a SQL draft's does. The
  grid still shows an applied document as it was fetched until the collection is
  read again. A MongoDB query tab's Apply is unchanged
  (`reviews_query_apply()` is false there) and is appended to its buffer, but
  its send now keeps its grid and staged cells on a failure, as `kept` is the
  target's.
- **An edit send keeps the grid, on a transactional SQL engine.** Where the
  target answers `Target::row_edits()`, a statement dbdelve sends for a grid
  edit (an Apply edits batch, an Insert, a Delete row) leaves the rows, the
  ring and the pending edits where they are until the server answers, because
  the error pane that `QueryState::Failed` draws would cover the rows the
  edits are staged on. A failure or a refusal puts the tab's state back and is
  shown in the review (`ApplyReview::error`) or, with none over the tab, in the
  tab's notice, never as `Failed`. A success clears the cells it sent, read off
  the grid when it was sent (`ApplyReview::edits` says whether a reviewed send
  carried the draft), and re-reads; when edits remain (a query tab's Insert or
  Delete over a draft, an edit staged while the batch was in flight) it keeps
  them and does not re-read. On a relation tab an Insert or Delete row over a
  draft is Row mode's case, or a Draft view's added row or mark (the next
  bullet), never a send. A reviewed relation-tab apply clears the whole draft.
  A query tab's Apply and New row on a target answering
  `Target::reviews_query_apply()` are reviewed and, where the target verifies
  applies, sent through the same verified apply (the manifest is built from the
  query's projection by real column name); nothing is appended to the buffer and
  the history leaves out that generated run, where a recalled copy would run
  unverified. On every other target (ClickHouse, Databricks, Redis, Generic SQL, a plugin,
  Snowflake) an edit send clears the grid as it starts and a failure
  is `QueryState::Failed`: a batch with no transaction that failed part way has
  already applied some of a draft, and keeping it would send those rows again.
  MongoDB's is the exception the bullet above describes.
- **A grant review is over the tab, not run by it.** Show Grants' Review
  changes… (`Workspace::review_grant_changes`) puts an `ApplyReview` whose
  `grants` is set over whatever tab is in front, since a Show Grants opened
  from the explorer has no Users and roles tab, and through
  `review_slot_free` like any other. Its Run (`run_grant_review`) never goes
  through `execute_and_then` or the tab's `QueryState`: each database's
  batch goes to that database's session (`route_in`, `run_routed`) and runs
  on a session of its own (`generated_apart`), one after another, so the tab
  shows no spinner, its own failure is never the review's, and the history
  keeps none of it, as a role change's. `GrantRun::running` holds the run's
  Cancel: a second Run waits for it, and Cancel or Esc while it is out sends
  the cancel first (what was not sent is not sent) and closes on the second
  press.
- **A requery over a draft asks first.** An action that would replace a grid's
  rows over cell edits nobody has applied asks Discard / Cancel and does
  nothing until answered. `Workspace::held_for_edits` is the one guard,
  `session::AfterEdits` what it parks on `PendingDiscard` (the action's own
  values, as data, never a closure), and `resume_after_edits` runs it once
  Discard has emptied every grid the question read (`Session::tab_grids`: the
  slot, a lent slot and each finished result of a queue). It stands in
  `requery_relation` (page turn, Go to page, row limit, a relation's header
  sort, the filter bars), `refresh_relation` (Refresh, Run on an object tab,
  the palette), `apply_filter`, `set_view_sorting`, a query tab's header sort,
  `run_query` and `rerun_queued`. It is asked on every target whatever the send
  does there, because a requery replaces a draft the same way on all of them,
  and it is asked before any state moves: `requery_relation` asks its `change`
  of copies, the others at their own entry, and a filter bar changed by its
  caller is put back on Cancel (`AfterEdits::Filter { before }`, also when
  `clear_prompts` drops the prompt). An action that would change nothing, or a
  sort done in memory, asks nothing. While the tab's edits are in flight the
  action is neither run nor parked and the status line says so. A stale or
  restored tab with edits is not reloaded on a visit (`load_relation` returns,
  leaving `stale` set). `execute_and_then` is the fallback: a run with no
  refresh and no explain over a grid holding edits is not sent and the tab's
  notice says so, so a path nobody guarded costs a notice, not a draft.
- **`queries` can be empty.** Any buffer can be closed, the last one
  included, and a profile with no tab open shows an empty pane and relaunches
  that way. A new connection, and one written before buffers were tabs, opens
  on one empty buffer instead. `active` may
  then name a tab that is gone, which every lookup by id already answers with
  `None`, and focus falls back to the window so the bindings that open a tab
  still work.
- **A query tab is untitled or bound to a `.sql` file** (`QueryTab::file`,
  a `FileBinding`: the path, the text as last read or written, whether
  the file began with a byte order mark, and its `sql_file::Stamp`, the
  modification time and length that read or write left). The path is resolved through every
  link (`sql_file::canonical`), and one file has one tab across the whole
  app: opening a path already open brings that tab and its connection
  forward (`Workspace::bring_up_file`), and Save As refuses a path another
  tab holds. A tab is dirty while its text differs from the saved text
  (`session::is_dirty`), compared rather than flagged so an undo back clears
  it; `QueryTab::dirty` caches it from the editor's change event, because the
  strip and the window's edited mark read it every frame. An untitled tab is
  never dirty. The chip names the file, extension and all, with its folder
  beside it while another open file shares the name (`explorer::file_label`,
  as the Files group names it; a saved query reads as `name.sql` there and in
  the palette), the full path on hover, and a dot
  in the close button's place that gives way to it under the pointer.
  **Save writes the buffer as it is** (`sql_file::write`): no formatting, no
  added newline, line endings as the editor holds them (the input keeps
  CRLF), the byte order mark put back, staged beside the file and renamed
  over it, the file's permissions kept and a link written through to its
  target. A read-only file and a link that leads nowhere are refused rather
  than replaced, which the rename alone would do. Save on an untitled tab is Save As, which asks with the save panel
  (`.sql` added when no extension was typed, refused when that names a file
  already there, since the panel asked only about the name typed), writes,
  and binds the tab there;
  the old file of a file tab is left as it was. Open SQL File, the palette and
  a drop open each file in a tab bound to it, under the 4 MB cap and UTF-8
  check (`sql_file::read`). Every bound path is resolved
  (`sql_file::canonical`): at open, at adoption, in the sidebar and at
  restore, so a link and its file are one tab; two restored tabs that meet
  leave the later one untitled with its text (`Session::unbind_duplicates`).
- **Closing a file tab with unsaved changes asks Save / Don't Save /
  Cancel** (`PendingDiscard::unsaved`), after the
  unapplied-edits question and only once it is answered Discard. It and the
  Overwrite question are the window's own prompt (`window.prompt`, through
  `Workspace::ask`), not a DBDelve dialog: an NSAlert sheet on macOS and a
  task dialog on Windows, Save the default that takes Return and Cancel the
  one that takes Escape. Linux has no native one, so DBDelve draws its own
  (`src/prompt.rs`, installed by `main` as GPUI's prompt builder only off
  macOS and Windows, since a builder replaces a native dialog too): the
  dialog card over the window, holding its mouse, with the message and the
  answers stacked full width, the `ok` one primary, taking the keyboard
  while it is up and handing it back after. GPUI's own stand-in ignores the
  theme and the keyboard and lets clicks through. The answer calls the same
  handlers a button did, each of which hands the keyboard back; a prompt
  dropped unanswered changes nothing. Tests answer it with
  `simulate_prompt_answer`. Close All
  Tabs closes everything else first and asks once about every dirty file
  tab, its Save saving each; with cell edits too, the edits question holds
  the dirty file tabs as well and the Save question follows it. Don't Save
  closes, which deletes the scratch file. Save writes each file and closes
  only the ones written: a refused write keeps its tab and says why, last,
  so the notices of the saves after it do not hide it
  (`Workspace::save_each`), and a
  file changed on disk goes to the Overwrite question first, whose
  Overwrite then closes it. An untitled tab never asks, being kept anyway.
  A clean file tab is stat'ed before a close decides
  (`Workspace::look_before_closing`): one behind another is looked at only
  when it comes forward, so a file deleted behind it would otherwise close
  with the only copy of its text. A file changed rather than gone leaves
  nothing of the user's in a clean buffer, so that closes unasked. Quit
  never asks: that is hot exit, below. Deleting a saved query closes its tab
  without this question, the Delete having been asked, and its dialog says
  so wherever the tab is.
- **A file changed on disk is noticed on focus, not watched.** The front
  tab's file is stat'ed when the window becomes active
  (`observe_window_activation`) and when a tab reaches the front, which
  render notices (`Workspace::file_looked_at`) since a tab gets there by
  more paths than `activate_tab`: one stat per look, none per frame, on the
  window's thread. A stamp that differs from the binding's
  (`FileBinding::settle`) reloads a clean tab silently, keeping the cursor
  offset, and refreshes its dirty mark by hand, since `set_value` emits no
  change; under unsaved text it raises a bar on the tab, "Changed on disk",
  with Reload and Keep Mine, either of which hands the keyboard back to the
  buffer, since a button pressed from the keyboard goes with the bar. Keep
  Mine takes the file as the saved text and its stamp but leaves
  `Conflict::KeptMine`, so the next Save asks. Save asks Overwrite / Cancel
  whenever the file's stamp is not the one the tab last read or wrote, its
  text and byte order mark are not the saved ones, or Keep Mine was chosen
  (`FileBinding::overwrites`). The text is compared because an equal stamp
  is no proof: a coarse clock, or a tool that keeps timestamps, leaves a
  same-length edit with the old one. A file that has gone has nothing to
  overwrite, Keep Mine or not; one that will not stat asks only over a known
  conflict, and the write says what is wrong. The look on focus trusts the
  stamp alone, and an edit made outside while DBDelve keeps focus is missed
  until the next look (a `ponytail:` on `check_front_file`); Save's
  comparison is what keeps either from being overwritten unasked.
- **A conflict outlives a relaunch.** A dirty file tab stores the hash of
  the text its edits were written against (`StoredQueryTab::saved_hash`,
  `sql_file::text_hash`, FNV-1a because std's hasher may change between
  releases), whether Keep Mine was chosen (`kept_mine`) and whether the bar
  was up unanswered (`asking`), its own flag because a tab that came back
  asking holds the file's new text as its saved text. A file that reads
  differently at relaunch raises the bar, as does one left asking; Keep
  Mine comes back as it was, so Save still asks (`restored_conflict`). Either flips with the
  dirty mark or an answer to the bar, which marks the profiles unsaved so a
  quit writes them.
- **A file deleted on disk keeps its tab bound and dirty**, its saved
  text `None`, and the tab says "Deleted on disk" in the same bar. Save
  writes the file again. A file missing at relaunch comes back the same
  way, so the label needs nothing of its own there. One written again
  while its tab holds unsaved text says "Changed on disk" with Reload and
  Keep Mine, as any change does.
- **Saved queries are files where they already are.** A profile's saved
  queries stay under `queries/<profile id>/` until moved, and are listed in the
  sidebar's Files group and the palette (`Session::saved_queries`), which a Save As
  into that directory refreshes; opening one opens
  a file tab on that path, and a tab stored by a build before file tabs, with
  a `name` and no `path`, is bound to it at load (`session::adopted`).
  `Session::query_directory` is that directory resolved as a tab's path is, so
  `Session::saved_query_of` can tell a tab on one. Closing a tab never deletes
  a file. Only an explicit Delete (the sidebar row's menu, or "Delete saved
  query…" in the palette, both through one dialog) removes a saved query, and
  closes a tab bound to it on whichever connection holds it, brought to the
  front first; a tab holding cell edits nobody applied asks first,
  as any close does (`AfterEdits::Close { deleting }`), and the file stays until it
  is told. A query that is a link goes alone, leaving the file it led to
  and any tab on that (`Session::deleted_with`). A file already removed outside the app counts as deleted, so its
  stale library row and open tab can still be removed. Rename… on a sidebar row
  turns the row into a field (`Session::query_rename`) that moves the file
  (`store::rename_saved_query`), its bytes and permissions untouched, and
  repoints a tab bound to it on any connection, whose unsaved text stays
  unsaved, and redraws that connection's Files group. A name another tab
  holds, one left on a query deleted on disk, is refused, or two tabs would
  share a file. A rename is one native atomic
  no-overwrite move, never a write under the new name and a delete of the old
  one: on a case-insensitive filesystem `daily` and `Daily` are one file. A
  name taken in any case is refused. Staging files are private to each writer.
- **The Files group lists a connection's files and its saved queries.**
  Its row id is still `queries` (`explorer::FILES_GROUP`), so the fold
  stored for the old Queries group applies. Its files are the profile's
  recent files, then any file open in a tab they no longer hold, by name
  (`Profile::listed_files`); a saved query's file is listed as the query
  instead. Opening a file in a tab, Save and Save As put its resolved path
  first in the connection's list (`session::remember_recent`: most recently
  used first, once, at most 20, the least recently used evicted); so does
  the move, for the connection each query was on. A launch reads the stored
  list the same way (`session::restored_recent`), compared as written
  rather than resolved, so no path is statted on the window's thread.
  Whatever changes what a connection lists redraws its group, a tab closing
  on a file it alone kept listed included. A row is named by its file,
  with its folder beside it where two listed share a name, and shows the
  full path on hover; its id is `file:` and the path's `Debug` spelling,
  which keeps bytes that are not UTF-8 apart where `display` would merge
  them, matched against the listed paths rather than parsed back.
  Open brings a file already open forward; otherwise the file is read off
  the window's thread and opens in a file tab whatever its extension, since
  Save As binds any name typed. Reveal is named as each platform names it: Reveal in Finder,
  Reveal in File Explorer, and Open Containing Folder elsewhere. Remove from List takes the path off the list and never touches
  the file; deleting stays the file manager's. Which listed files are gone
  is looked at off the window's thread at launch and whenever the window
  comes forward (`Workspace::look_at_recent_files`), never per frame or
  per rebuild; a gone row is greyed, and opening it asks whether to remove
  it from the list (the "forget-file" dialog). A look carries the profile's
  `recent_generation`, bumped by every change to the list or to what is
  known of a file, and lands only if it still matches
  (`Profile::take_missing`), so a slow look never greys a file opened after
  it set out. The palette's Queries scope lists the same files beside the
  saved queries, named as the sidebar names them (`explorer::file_labels`),
  with the full path beside each.
- **The Files group's order is stable and the user's.** Its row's menu, in
  either tree, offers Sort by Name (the default: every row by its label,
  without case) and Sort by Date Added (the recent files in the order each
  entered the list, oldest first, then the open files and the saved queries
  by name), app-wide as `files_order` in `[settings]`, written only when
  not by name (`explorer::FilesOrder`). Neither moves a row when a file is
  opened or saved again, since a list that reorders on use moves rows under
  the pointer mid-click. A file's dates on disk are not offered: a save
  replaces the file, which resets its creation time and moves its
  modification time. Recency, which only eviction reads, and the order of
  adding are stored apart: `StoredProfile::recent_files` stays most
  recently used first, as an older build reads and evicts it, and
  `recent_added` holds the same paths in the order they were added (both
  left out when empty). A path
  `recent_added` lacks, which is every one of a list an older build wrote,
  counts as added in the order it was last used, so that list comes up
  oldest first.
- **The saved queries move to a folder only when asked.** A launch where a
  connection has saved queries left shows one line under the titlebar ("Your
  N saved queries are now files."), washed in the accent so it is not missed,
  with Move to Folder… (the accent button), Reveal and Not Now,
  until it is turned down or the move is made (`queries_move_dismissed` in
  `[settings]`); "Move saved queries to a folder…" stays in the palette
  while any are left, with or without a connection in front. The move asks for the folder with the system picker,
  directories only, so macOS asks for access to that folder and never to
  Documents at launch, and `Workspace::move_saved_queries` is the seam the
  tests call with the folder. Each connection gets `<folder>/<name>/`, its
  name made one safe folder name on every platform (a name Windows reads as
  a device before its first dot, `CON.reports` or `COM²`, gets a leading
  `_`) and suffixed ` 2`, ` 3`
  where two meet without case (`store::connection_folders`), over every
  loaded connection in list order so the suffixes do not move with which
  ones have queries left. Each folder the move makes is synced into its
  parent as it is made (`sql_file::create_dirs`), so no original goes while
  the path to its copy could still vanish in a crash. Each query is copied,
  never renamed, since a rename fails across volumes (`sql_file::copy_new`):
  the copy is made with create-new semantics, so a name taken there is
  skipped and reported and its query stays, as is a name a tab on a file
  deleted on disk still holds; the bytes are copied as they
  are and synced with their directory entry. Only once every copy has
  landed is any original removed (`sql_file::remove_moved`), and only those
  whose copy did. A copy that fails is removed and the original kept, as is
  one whose original will not go. A
  copy takes the folder's default permissions rather than the support
  directory's 0600: it is the user's file now. A query that is a link moves
  as the text it reads, and the file it led to stays. A tab bound to a moved
  file, on any connection, is rebound where its chip stands, its unsaved
  text and scratch file untouched; it takes the copy's stamp only if it had
  seen the original as it was, so a change it had missed still settles on
  the next look. A connection whose tab or recent files followed a moved
  file redraws its Files group too. The moved queries leave their folders
  and pins. The move
  runs on the window's thread (`ponytail:` on `move_saved_queries`), which
  is also what keeps a Save to an old file from landing between its copy
  and its removal. It ends on the same line: moved, skipped and failed
  counts and a Reveal of the folder. A profile this build cannot read is not
  touched.
- **Folders and pins are shortcuts** (`explorer::Shortcuts` on `Profile`,
  stored as the profile's `folders` and `pins`, left out when empty). Adding
  an object or a saved query to a folder, or pinning it, leaves its row where
  it was: the schemas always list the whole catalog, so an item can be in
  several folders and deleting a folder loses only the grouping. Folders are
  flat and their names unique per connection in any case. The sidebar lists
  Pinned (in the user's order; a pinned folder moves there with what it
  holds), then the other folders by name, then Files, then the schemas. A
  shortcut's row id is everything it is named by (database, kind and the row
  it repeats) behind `pinned/` or its folder's `folder:{len}:{name}/`, the
  length keeping a name with a `/` from running into its members' ids, so no
  two members share a row, folds survive a rebuild, and the row opens through
  the same `ExplorerLeaf`. An object is named by schema, name and kind, and by
  its database only where `Engine::catalog_is_per_database`: `public.users`
  is in every Postgres database, so without it a folder would show another
  database's table after Select Database, while MySQL, MariaDB and ClickHouse
  list every database as a schema already, and keying on the session's
  database there would hide shortcuts whose objects are still listed. A member
  of another database is left out, not greyed. The database is the one the
  shown catalog was read from where the catalog says (`Catalog::database`,
  DuckDB's, read under the same lock as its objects), ahead of the database
  list and the profile: a user's `USE` moves a DuckDB session without the
  profile hearing of it, and a shortcut names what the sidebar shows. SQL
  Server needs none, since it moves a `USE` back. While a per-database engine's
  database is not known, nothing is named by it (Add to Folder and Pin are
  greyed on objects) and no member naming one is shown: a shortcut without
  its database would match any. One stored without a database there is
  greyed, never matched, for the same reason. One the catalog or the saved
  queries no longer list stays, greyed, offering only Remove from Folder and
  Unpin: a dropped table may come back and a permission be granted, and
  losing the user's grouping to a refresh would be worse than a grey row. A
  saved query is named by its name alone; a rename follows it into folders
  and pins and a delete takes it out. A duplicated connection takes the
  folders and pins less its saved queries, which a duplicate does not copy.
  New Folder makes one under an unused name and opens the rename field on its
  row, named after it exists so the field has a row to sit on; a filter is
  cleared first, since a field focused on a row the filter hides takes the
  keyboard nowhere.
  Any object, saved query or folder row drags (`DragShortcut`, a static
  label for its preview); the state change is `Shortcuts::drop_on`. Dropped
  on a folder's row, a member taken out of another folder moves, and one from
  anywhere else (the schemas, Files, Pinned) is added and stays where it
  was: a folder is shortcuts, so taking a row out of the schema tree is never
  what a drop does, while a folder-to-folder drag is the one place a copy
  would leave behind something nobody asked to keep. On the Pinned group's
  row anything is pinned; on a member's row in a folder or Pinned it goes
  before or after that row by the pointer's half, which on a folder means
  added or moved there by the same rule. A folder holds no folders, so a
  folder dropped on a pinned folder is reordered among the pins. Nothing
  lands where no row takes it, and an object dragged while its database is
  unknown carries nothing. The Pinned group exists only while something is
  pinned, so pinning the first thing is the menu's.
- **The sidebar opens on the active schema and keeps the user's folds.** A
  schema row starts open only when it is the schema the connection works in
  (`Profile::explorer_opens_on`): `Profile::active_schema`, or, where
  `Target::catalog_lists_databases` (MySQL, MariaDB, ClickHouse, whose
  schema rows are databases), the row named like `Profile::active_database`.
  Gated on that ability rather than matched by name everywhere, so a schema
  sharing the database's name on another engine is not taken for it. When
  neither names a listed row, the only schema there is opens. So a database
  of many schemas is not a wall of open trees, and one of a single schema is
  not a lone closed row. Every other schema starts closed, and every row
  that is not a schema (Pinned, folders, Files) open
  (`explorer::root_folds`). Opening or closing a top-level row (a schema, a
  folder, Pinned, Files) is recorded from the tree's own `TreeEvent` (`Workspace::remember_fold`), keyboard, click and
  `reveal_item` alike, in the profile's `folds`, row id to open, saved as
  `[profiles.folds]` and left out when empty. A row it does not name gets the
  default, so a schema created since stays closed and a new folder opens.
  Every rebuild without a filter puts `folds` over what was kept, which is
  how Collapse All and Expand All Schemas (the filter row's buttons and the
  palette, no default chords) and Set as Active Schema show at once: Set as Active Schema
  records the schema it picks as open and the one it leaves as it was, since
  that one was open only for being active, and its rebuild opens the picked
  row over what was kept, so it opens under a filter too. Nothing is recorded while the
  filter has text: a filter opens every row it keeps so that matches show,
  and those are not the user's folds. Clearing it rebuilds from `folds` and
  the defaults; Collapse All Schemas clears it first, or nothing would close;
  Expand All leaves it.
  Category folds are kept across a refresh but not saved. Stale ids are left
  in `folds`: harmless, and a dropped schema may come back. A duplicate takes
  the folds with the folders.
- **Every buffer persists to its own `.scratch-{id}.sql`; only Save writes a
  file tab's file.** A connection switch, opening another query, and quit or
  window close write each untitled buffer, and each file tab's text while it
  is dirty, to the tab's scratch file, and remove a clean file tab's (`write_buffer`).
  That is hot exit: quitting asks nothing and loses nothing, and on relaunch a
  file tab reads its file as the saved text and its scratch, when there is
  one, as its buffer, so it comes back dirty (`stored_text`, which reads a
  file tab's scratch without the legacy fallback below). A file gone at
  relaunch leaves its tab bound, holding its last scratch text or nothing,
  dirty and saying "Deleted on disk"; one that cannot be read unbinds the tab, since Save would write
  over text nobody has seen. A scratch file that cannot be read back is
  renamed aside to `.scratch-<id>.unread-<n>.sql`, which nothing writes or
  deletes, and the restore notice names it; the tab then keeps its unsaved
  text as any other. A rename needs only the directory, so it works where
  the file will not read. Where even that fails the file is left alone
  (`QueryTab::scratch_unread`) for the tab's life: never written, and
  removed by neither Save nor a close, while the tab still asks on close.
  A file tab left dirty always stores `saved_hash` (of nothing, its file
  gone), so a scratch beside a file tab stored without one, over a file that
  reads, is not the tab's: a build before file tabs ignores `path`, shows
  the tab untitled and empty, and writes that buffer on quit, and taken as
  unsaved text it would come back dirty and a Save would empty the file. The
  tab comes back clean from its file; that scratch is deleted when empty or
  the file's own text, and otherwise set aside to an `.unread-<n>.sql` name
  with a notice, as one that will not read is. A tab adopted from `name` is
  not one: that build showed it holding the saved query, so its scratch is
  its buffer, and the adopted tab keeps `name` for the check. A tab's path is `StoredQueryTab::path`, left out
  for an untitled tab, and `name` is read for the adoption and never written.
  Writes are synchronous at those boundaries; typing schedules no disk
  writes, timers or retries. A crash or forced termination can lose edits
  since the last write. Closing a tab deletes its scratch, once a file
  tab's unsaved text has been asked about. A successful Save or Save As
  removes the tab's scratch. Save runs on the window's thread, as quit's
  writes do, so a quit cannot land part way through one.
  `store::read_scratch(id, 0)` migrates the single `.scratch.sql` an older
  build left behind, and `StoredProfile::open_query` is still read for the same
  reason and never written.
- **Grids are snapshotted to disk and restored on relaunch.** The first edit on
  a restored grid asks first, because its rows may be stale. A queue's results
  are snapshotted too, one key each (`store::queued_grid_key`), each carrying
  its own statement as the snapshot's `last_query` -- which is what a restored
  chip is labelled from. Refresh requires a grid result and a single plain
  read, and keeps the saved rows if that read fails. An unfinished entry
  removes the old snapshot at its position unless its grid still holds
  restored rows. How many there
  are is `StoredQueryTab::queued_results`, without which a tab that ran five
  statements and later two would restore three results it no longer has:
  the later run overwrites the first two files and leaves the rest. The count
  is also what keeps the startup prune off them. `hydrate_tab` rebuilds the
  strip, which is why it takes a `&mut Window`: a grid per result cannot be
  built without one. The final result's chip and the tab's primary slot share
  their grid, so a refresh there is also visible after switching Plan to Data.
  A save while another batch is running can leave the old primary snapshot
  in place. A shared grid requires the same saved batch and result.
  A query tab's plan rides in its own snapshot
  (`StoredGrid::plan`) as the rows it was parsed from, never the parsed tree,
  and is parsed again on restore: a typed `EXPLAIN`'s are the snapshot's own
  rows, the Explain command's are kept beside the grid's, which still hold the
  last real run. Whether the pane was showing it comes back too.
  `store::write_grid` streams JSON to a buffered staging file. The row cap
  does not bound the size of a single cell. Flush before installing the file
  so a failed write leaves the previous snapshot intact.
- **A diagram tab comes back as it was left, and its arrangement lives
  beside `profiles.toml`.** The tab is a `StoredObject` with `diagram = true`
  and a `diagram_view` table (view, centre, Keys only, zoom and pan); the cards
  the user moved or sized go to `diagrams/<profile>/d-<database>.<schema>.toml`
  (`store::write_diagram`), written at the end of a drag, so that however many
  there are they never grow the file that is moved aside when it breaks. Names
  are values in it, never keys, and the file name escapes both as a grid key
  does; a pair whose escaped name would pass 255 bytes with its staging
  suffix keeps a prefix and ends in `~` and a hash of the whole. The database is the one a pin names (`Profile::shortcut_database`):
  blank where the catalog lists every database as a schema or the profile has
  one, and while it is not known nothing is read or written, so a same-named
  schema in another database never takes the arrangement. It belongs to the
  schema, not the tab: closing the tab or switching database and back keeps
  it, a dropped table leaves it on the next write, and it goes with the
  profile. One that will not read is no arrangement. The
  restored tab reads its graph again when shown and applies both then. Zoom
  and pan change on every wheel and pinch event, too often to write each, so
  those (and the keyboard's and a layout's moves) mark the profiles unsaved
  and write them half a second after the last
  (`Workspace::remember_profiles_soon`, one timer, replaced by each event);
  quit and window close write `profiles.toml` only while that is pending, so
  a session that never moved a diagram never puts its copy over one another
  instance saved since. Every way in
  (the palette, a schema's or a table's sidebar menu, a Structure tab's
  Diagram button) goes through `Workspace::open_diagram`, which fronts the
  schema's one tab; a table's way in also shows its neighbourhood
  (`DiagramView::centre_on`), held as the restored centre until the first
  read lands. Each is offered where `Profile::draws_diagrams` says, which asks
  the live connection: a plugin draws only once it offered `graph`, which its
  `Target` cannot know. So a restored diagram stays pending until the profile
  says it draws, which on a plugin is after connecting; on a connection that
  does not, it stays pending and on disk rather than being dropped.
- **`clip` reads only the window a cell shows, not the whole value.**
  `ResultGrid::shown` clips a cell as it is drawn, on the frame thread, for
  every visible cell of every frame. Nothing clipped is kept: a stored second
  copy of every cell (up to 300 characters each) was built for all of them
  before the first frame. A line break early in a mostly blank value stops the
  scan at `CLIP_SCAN_LIMIT` bytes, so it never walks a whole value per frame.
  Numbers paint as stored, with no thousands separators: the row panel, where
  a value is edited, shows it that way too. `clip` used to scan each whole value for line
  breaks before keeping `CELL_DISPLAY_LIMIT` (300) characters, so a result of
  large documents (5,000 rows of 51 columns, 206 MB, values up to 1.85 M
  characters) cost 11 s in a debug build and 0.15 s in release. `clip` now
  looks for a line break only in that window: it returns
  `clip_to(value, 300)` unchanged if there is none, and otherwise a single
  streaming pass reproduces the old split/trim/drop-empty/join-with-space
  flattening and stops one character past the limit. The cost follows the
  number of cells drawn, not their size.
- **A grid selection is rows, or cells and columns for a copy.** The gutter
  picks whole rows, and a cmd-click (Ctrl elsewhere) or shift-click on a cell
  then toggles or extends those rows, as the gutter would. Otherwise a
  cmd-click on a cell adds or removes that cell, and a shift-click adds the
  rectangle from the anchor. The same clicks on a header pick whole columns,
  and a plain header click still sorts. The library holds one row or column
  at a time, so the grid keeps the set (`cell_picks`, `selected_cols`, by
  result index, carried in `GridSelection`). A pick is one click's row range
  under its columns, never an entry per cell, so a rectangle down half a
  million rows is one entry.

  A copy (`cmd+c`, in the tab's export format; Copy Rows As, in its own) takes the values where the covered rows and
  columns cross (`ResultGrid::covered`). The rows are each row with a picked
  cell, or every row once a column is picked. The columns are each shown
  column with a picked cell or picked whole. INSERT SQL keeps its rows
  whole, because an `INSERT` that names some columns fails on a `NOT NULL`
  column without a default. The grid paints the same cells that a copy
  takes (`ResultGrid::cell_picked`), including the crossings nobody clicked.
  So a cmd-click on a painted cell takes it out, and where that cell would
  still be covered (inside a rectangle, or a crossing), its row goes with it
  (`ResultGrid::unpick`). Under picked columns a cmd-click starts a cell pick
  instead: the columns drop, and the ring's cell and the clicked one remain.

  The rows of picked cells are the row selection, so Delete row and marks
  act on the rows the gutter tints. Picked columns pick no row. While cells
  are picked, the library holds no row, because its highlight paints the
  whole row. So `up`, `down` and the page keys first get the ring's row
  (`result_grid::ring_to_library`) and step from it. `left`, `right` and
  `tab` drop the picks and leave the ring's row selected, as `up` and `down`
  do; rows the gutter picked stay picked.
- **One export format per tab, and one serializer behind every copy and
  export.** `ExportFormat` (`src/export/format.rs`) is the only list of
  formats. The status bar's "Export as" selector sets it on the tab
  (`QueryTab::export_format`, and the object tab's), not persisted, and kept
  across runs in that tab like its sorting. The Export menu's Copy to
  Clipboard and Export to File, the explorer's Export submenu, `cmd+c` and the
  palette all write it, so a new format is one variant, never a new menu entry
  per action. TSV is the default because a spreadsheet splits it into cells on
  paste.

  HTML is the one format a copy offers as more than text: the same markup
  goes on the clipboard as HTML and as text (`views::put_on_clipboard`),
  because a mail or a document only makes a table of what the clipboard says
  is HTML, while a text editor pastes the markup the user chose, as a file
  export writes it. GPUI's clipboard cannot say "HTML", so that copy goes
  through `arboard` and every other copy stays on GPUI's. On Wayland arboard
  writes through the data-control protocol, or through XWayland's X11
  clipboard where the compositor has none; only where neither takes it does
  the markup go through GPUI as text alone, and the status line says so. The
  system clipboard has no room for `CopiedRows` beside the HTML, so DBDelve
  keeps the rows of the last copy as HTML itself, and a paste back takes them
  while the clipboard still holds that markup (`views::read_clipboard`), as it
  takes the rows of every other format's copy.
  Like the other tables, a copy past 16 MiB is refused.
  The table spells out only what a default gets wrong (`export::html::row`):
  a `<td>` is left-aligned already, so only numbers say `align="right"`.

  INSERTs are the engine's own: `INSERT` on SQL, `insertOne`/`insertMany` on
  MongoDB, and the command that adds a row on a browsed Redis key. A result
  with nowhere to insert (a Redis `KEYS *`) greys it out and is written as
  TSV (`ExportFormat::effective`), without changing the tab's choice. One-Row
  spells each value as an INSERT would (`insert_literal`) on one line, so it
  pastes into `WHERE … IN (…)`. Values are joined as the engine joins
  arguments: with commas on SQL and with spaces on Redis. A line break in a
  value never ends the line. It is spelled as an escape where the literal has
  one, and otherwise pieced together with the engine's function
  (`BreakText`), as `chr(10)` is on Postgres and on a plugin's generic dialect.

  Of the fixed keybindings, `copy_rows_*` keep one format each (`FixedCopy`),
  because the ids are a contract in users' keymaps, so what they write is
  byte-identical to what it was before the selector. Text stays literal, where
  TSV escapes, and INSERT SQL ends on no line break, where an export ends each
  statement on one. `copy` follows the selector, and a single cell still
  copies its raw value without waiting on anything.

  The Export menu's Copy to Clipboard takes the rows or cells picked in the
  grid, and the whole result when none are picked or another view hides the
  grid. The palette's Copy Results and the `copy_results` binding always take
  the whole result. A whole result that fell short (the row limit, a cancel, a
  snapshot) is never copied short unasked: the dialog Export to File uses asks
  first (`ExportTo::Clipboard`). It offers only the rows shown, because every
  row on the clipboard would be held in memory past the row limit. The dialog
  answers only for the rows it was asked over (`PendingExport::rows_id`), since
  a batch can bring another result to the front under it. A whole column picked
  while rows are arriving is refused, and picked rows or cells copy. Picking an
  "Export as" format moves the keyboard to the grid only while rows are picked
  there, so `cmd+c` copies them and nobody typing in the editor is interrupted.

  A copy as INSERTs of a table needs what the server fills of it, which one
  read on a session of its own tells (`knowing_the_table_then`). Three things
  about that wait are easy to break:
  - The selection is taken before the wait, and the copy is dropped if its
    grid is replaced meanwhile. A rerun or a sort changes what an index in the
    selection names, so a copy written after it would hold other rows.
  - The copy is also dropped if anything else was put on the clipboard while
    it waited. Not every writer counts copies, and a slow lookup landing last
    would overwrite the newer text.
  - A failed read is remembered as knowing nothing, so one table the server
    will not describe costs one lookup. On ODBC each lookup starts a process.

  A file is written in the selected format whatever its name says. An
  extension that names another known format asks first
  (`ExportFormat::extension_conflict`), and "Go back" asks for a path again in
  the folder the user had picked. The warning lives on the profile that
  asked (`pending_extension`), because the save panel is modeless and another
  profile can be in front by the time it closes. An unknown extension is the
  user's choice. Markdown streams without padding, and HTML row by row. The
  Unicode and ASCII tables pad each column to its widest cell, unknown until
  the last row, so an export of every row spools the rows beside the file
  while measuring and writes the table from the spool (`Writer::spooling_in`). The 16 MiB limit is
  the clipboard's only. A cancelled or failed export leaves no `.partial` file
  and no spool, and nothing under the name the user chose.

  CSV Options (delimiter, header, NULL text, quoting, line ending) are
  app-wide (`Settings.csv_export`, saved as `[settings.csv_export]` with only
  the fields that differ from the default, and not at all while none do).
  They apply to every Export to File in CSV and TSV, TSV keeping its tab
  (`Delimited::for_format`), through `Writer::delimited` in `file_writer`,
  snapshotted when the write starts: options applied meanwhile are the next
  export's. They never reach the clipboard or `copy_rows_*`, because a paste
  into the grid and users' keymaps read those bytes. The delimited header is
  written with the first row, or at `finish`, so the options can still turn
  it off. Text that reads as the NULL word (trimmed, as Import Rows matches
  it) is quoted, so it reads back as text. `Delimited::check` refuses options
  Import Rows could not read back, and the dialog's Apply waits on it.

  An export of every row shows its progress at the right end of the notice
  line, above the Export buttons, and a click on it cancels the export. A
  notice shows beside it, so a refusal made while the export runs is read at
  once. The outcome then takes the line, so the start, the count and the
  result are read in one place.
- **Parse As draws a binary column's bytes and reads an edit of them; nothing
  else reads it.** A
  column the engine types as bytes (`Engine::is_binary_type`, by the column's
  type or, on MongoDB, any cell's) offers Hex, Text (UTF-8) and Base64 from
  its header's and its cells' menus, once one of its cells reads back as
  bytes: the type names are matched loosely. The grid holds only the server's string,
  so each drawn cell and the row panel's field read the bytes back out of it
  (`Engine::bytes_of`, spelled per engine by `EngineSpec::binary_text`, with
  `0x…` accepted everywhere because a plugin writes bytes that way whatever
  dialect it speaks), decoding only as many as the cell or field can show.
  It is a transform at paint time, never a rewrite of `result.rows`: copy,
  Copy As, export, the in-memory sort, the filter bar, insert and import
  literals and the row panel's copy all keep the server's spelling, the one
  form every engine reads back. An edit is seeded with the whole value in
  the column's form and read back by it (`BinaryForm::read`): Text is the
  UTF-8 bytes, Base64 decodes, Hex takes the driver's spelling or bare hex.
  The bytes are staged (`NewValue::Bytes`), never the text, and written as
  the engine's literal; text that reads as no bytes keeps the input open
  and says why (`RefuseEdit`), and a new form closes an input open on the
  column, whose text was typed in the old one (`result_grid::parse_as`). A binary cell is editable only where
  `Target::edits_bytes` holds (a built-in driver on an engine with a bytes
  literal: Postgres, MySQL, MariaDB, SQLite, SQL Server), its row is not
  named by a binary value (a binary key, or an engine naming rows by every
  value), and, parsed as Text, its whole value, staged or else fetched, is UTF-8; `bytes_refusal`
  says which failed. Text is a strict UTF-8 decode; bytes that are
  not UTF-8, or a value that is not the engine's spelling (a MongoDB UUID,
  a Snowflake session set to base64), keep the server's text in the muted
  colour. Hex where bytes already arrive as hex stores nothing, so the
  default is the server's text exactly. The choice is per column, by name,
  and rides `ColumnView` across re-runs and pages and into the snapshot
  (`StoredGrid::parsed`). Redis is left out: its non-UTF-8 values are tagged
  `bytes`, not a binary type, and shown in redis-cli's escapes.


## Completion

`src/completion.rs` offers the schemas, relations and routines the loaded
catalog holds, the columns of the relations a statement actually names, the
keywords that carry a statement's shape, and the dialect's built-in functions
and values. It is a `CompletionProvider` implementation and nothing else: the
popup, its scroll and its keys all belong to gpui-component.

The query editor also offers common table definition words and column types.
These suggestions stay out of raw filters and the lexer's list of keywords,
since a name like `text` can still refer to a relation or alias.

`catalog_matches` scores borrowed names and materializes at most `MAX_ITEMS`
per group, preserving catalog order on ties. Declared joins still look at the
full catalog because they can outrank every ordinary suggestion. The final
ranking merges the groups with columns, keywords and joins. Where the bytes
before the caret rule out a name and a column's value
(`sql_completion_possible`), the provider clears the menu without copying the
editor buffer.

The built-ins are data, one table per dialect under `src/db/builtins/` read
through `Engine::builtins`, offered wherever keywords are and never where a
relation belongs; a keyword spelled like one is offered once, as the built-in,
which writes a function up to its open parenthesis and a value bare.

**Columns are not in the catalog, and must not be put there.** Fetching every
column of every relation at connect is unbounded: on a large schema it is a
multi-million-row result the driver buffers whole, held for the life of the
connection and duplicated into the provider's snapshot, all paid before anyone
has asked a question. A relation's columns are fetched when a statement first
names it, through `Connection::structure`, which the Structure tab already
runs; so completion adds no SQL of its own to any engine. `Session::completion_columns`
holds the cache, one per database, dropped whenever that database's catalog
reloads (all of them with the connection's own), and a miss is marked
`Loading` before the request so a relation is asked about once rather than once
per keystroke. A name the catalog does not list is never fetched at all,
otherwise a typo puts a describe on the wire for as long as it is on screen.

Two things about that cache are load-bearing and easy to undo by accident.
**`load_structure` fills it too**, because opening a relation's Structure tab
makes exactly the call completion would make; dropping that line costs a
duplicate round trip per relation. And **a failed fetch is retried, but only
`FETCH_ATTEMPTS` times.** Never retrying lets one blip (or one statement
timeout) kill completion for a relation for the rest of the connection; always
retrying puts a describe on the wire per keystroke, each queued behind the last
on the connection mutex, which freezes the profile rather than degrading it.

A relation completed after `FROM` or `JOIN` is written with an alias, the
initials of its name (`order_items oi`), numbered when the statement already
uses them or they spell a keyword. After `JOIN` the relations a foreign key
ties to the ones the statement already holds lead the list, written with the
condition (`order_items oi ON oi.order_id = o.id`). Both are one setting,
`alias_completions`, on by default, and neither reaches a filter bar. No alias
is written after `DELETE FROM`, `UPDATE` or `INTO`, nor in front of text that
already is one. The keys ride in the column cache, as `Described`, so a join
costs no fetch the statement's columns had not already made; who points back at
a relation is `Connection::references`, a second query the fetch only makes
while the setting is on, which is why turning it on clears the cache. A
`ForeignKey` is one column and does not name its key, so `foreign_keys` in
`completion.rs` guesses where one key ends: see its comment before trusting it
with something new.

Two rules it exists under. **It is a lexer, not a parser**: half-typed SQL is a
parse error by definition, and `SELECT * FROM ` is both the text a user most
wants completed and the text the grammar returns an `ERROR` node for. And **it
must offer nothing inside a string literal or a comment**, which a token scan
cannot do by itself and is the one place accepting a row rewrites data rather
than a query. The one literal it does complete is an enum column's value.

An enum column's values (`ColumnDefinition::choices`, carried in `Described`, so
they cost no query) are offered after `<col> =`, `<>` or `!=`, a `SET`'s
included, and in an `IN` list. They are offered before a quote is typed, and
there alone nothing typed is a question, because the list is short and the user
would otherwise have to know the column is an enum to ask for it. They lead the
columns and keywords, which stay. Before a quote the edit ends at the caret, so
the next token must leave room for the value. Skip comments and check for
a boundary or a following clause, since even a space can precede a value
already there (`SET status =  DEFAULT`). Straight behind a
list's parenthesis or comma typing opens nothing until the next keystroke:
Enter breaks the line there, and an open menu would take it. Show Completions
(`ctrl-space`) asks outright and is offered them there too. The decisions behind
them:

- **The edit covers the whole literal**, quotes included, spelled by
  `Engine::quote_literal`. So its end has to be right, and the next quote may be
  the one that opens another literal (`status = 'dr AND name = 'x'`).
  `literal_extent` says which it is, and where it cannot tell, nothing is
  offered: a wrong end takes part of the statement with it.
- **The column is found as the server finds it** (`scopes`): in the innermost
  query around the caret that has one, and for a raw filter last in the tab's
  relation. A relation not in the catalog, one written with a database that is
  not the columns' own, a CTE or one whose columns have not landed may be the
  one that has it, and two that have it may not hold the same values; each of
  those offers nothing. A table function can return different columns from a
  table of the same name, so it too offers nothing, as does a source whose
  alias renames its columns. The same holds for a
  name an outer query has too where the two differ in case or quotes: the
  engines fold differently. So does a name without its schema where the table
  meant may not be shown: the table filter hides one so called, or the bar is on
  another database, whose tables the catalog does not list. `sources` skips a
  comma's second relation, a subquery and a quoted name with a space, which is
  harmless when it only costs a column and not here, so `spelled_out` puts
  something in the place of each first.
- **Literals and comments are read by the engine's rules** (`literal_end`,
  `enclosing`, `code`): its backslash, a prefix that moves a literal's end
  (`E'…'`, `r'…'`, `q'[…]'`), `"…"` where that is a string, `#` where that opens
  a comment, and nested block comments, with a quoted name read whole. Or on
  MySQL a `'it\'s'` or a `"it's"` earlier in the statement turns the rest of it
  inside out. Dollar-quoted strings end at the identical delimiter. A body
  introduced by `DO` or `AS` retains name completion, but its contents cannot
  supply an enum value site or a table to the surrounding statement.
- **What is typed inside a literal is matched as it stands** (`Query::literal`).
  The palette's `$`, `!`, `^` and `'` are characters of a value there, and read
  as operators they hide the value being typed.
- **The menu is closed by hand once the caret is past the literal**
  (`close_past_literal`). Typing over the quote the editor closed by itself
  edits nothing, so the input asks no provider, and the next Enter would replace
  the finished literal instead of breaking the line or applying the filter.

A Redis buffer offers command names only, in the first word of a line, from
`redis_cmd::names` (the classify tables, less the refused commands), tagged
read, write or destructive; a name whose subcommand decides that (`CONFIG`,
`CLIENT`) has no tag. Key names are not offered.

A MongoDB buffer (`Engine::syntax`) is read by `mql::completing` instead, a
scan of the same kind: collections and database methods after `db.`, the
collection methods `mql.rs` reads after `db.<collection>.`, cursor methods
after `find(…).` or `aggregate(…).`, and inside a document the `$` operators
with the collection's sampled field names, which arrive through the same
column cache.

The provider is a snapshot, replaced whole when the catalog reloads
(`Workspace::install_completions`), and installed on every buffer rather than
the visible one.

A raw filter bar completes too, through `FilterCompletions`: a `WHERE` names no
relation, so the tab's schema and relation are handed to the same provider (on
another database's tab, a copy over that database's columns) as its
scope, whose columns lead the list. The name is never written into the text
the scan reads, where a `'`, a `--` or a space in it would read as a literal, a
comment or two names. On MongoDB the text is read inside `db.c.find(`, since a
document is only one inside a call, and the ranges are shifted back. A Redis
filter is a `MATCH` glob and completes nothing. `install_completions` reaches
every raw bar as well, from `Session::completions`, the provider it last built,
which is also where a bar turned raw later takes it from. A new bar starts raw:
one waiting on a column ignores whatever is typed into it.

A column's bar on an enum column completes `ColumnDefinition::choices` through
`ValueCompletions`: the whole box under `=`, `!=` and the substring operators,
the item under the caret of an `IN` list (less the values it already names, and
any holding a comma, which the list would split), and nothing under an order, a
range or a pattern. A value the box cannot hold as written is offered nowhere:
one edged with spaces, which the bar trims, or holding a line break, which its
one row would hide. Values go in unquoted, as the bar quotes what it holds, so
the predicate and its gate are what they were. The provider looks its bar up as
it is asked rather than holding the values: a restored bar is built before its
structure lands, and a cancelled change puts the old column and operator back
under the same box. Switching a bar between a column and raw SQL gives it a new
box (`Workspace::switch_filter_shape`), so that a cancelled switch brings back
the old one with its text, highlighting and completions. Enter goes to an open
popup first, so typing opens none over an emptied box, an item deleted from a
list, an item that already is a value or any text under a substring operator,
where a fragment is the point; `ctrl-space` still does. Over any other text
Escape closes it and Enter then applies what was typed. Picking the column, or
one of `=`, `!=`, `IN` and `NOT IN` over it, opens the values and moves the
caret into the box (`Workspace::show_filter_choices`), but only while the box
is empty and holds no applied value, and only once the change has gone ahead: a
bar restored, put back or waiting on the tab's edits opens nothing.

- **Ctrl-click (Cmd-click on macOS) on a relation's name opens it.** It is the
  editor's own Go to Definition (`RelationLinks`, installed beside the
  completion provider on every query buffer): holding the modifier underlines
  a name the catalog lists, and the click opens it through
  `open_explorer_target`, as the explorer and Go to Object do, so it runs
  nothing but that tab's preview and never touches the buffer. The name is
  read from the dialect's parsed statement (`sql::name_at`) so a column or
  CTE with the same spelling does not open a table. A bound tab links only
  inside its database's loaded catalog. A bare name matches in any
  case and a quoted one exactly, and one listed in several schemas resolves to
  the session's schema (`Profile::schema_in`) or to nothing, never a guess.
  Anything else is an ordinary click. The link carries the byte range and
  hex-encoded names in a `dbdelve:relation/` URI. The editor is mid-update
  when its handler runs, so the deferred open resolves the range again to
  reject a stale hover after an edit.

## Storage and platforms

- **Storage** is decided in `store.rs`: Application Support on macOS,
  `XDG_DATA_HOME` (or `~/.local/share`) on Linux, `APPDATA` on Windows. Crash
  and diagnostic logs are state, not cache: `~/Library/Logs`, `XDG_STATE_HOME`,
  `LOCALAPPDATA` (`logging::directory`).
  A `profiles.toml` that will not load, whether it would not read or would not
  parse, is moved aside to `profiles.toml.broken` before anything can save
  over it; if it cannot be moved, nothing is saved for the rest of the session
  (`store_unreadable`). The keybinding read at launch uses `peek_profiles`,
  which moves nothing, so the move and its notice belong to the workspace's
  own load. A profile on an engine this build cannot read is kept whole as its
  TOML table (`store::UnavailableProfile`), written back in its place, listed
  greyed, and can only be removed; nothing filed under its id is deleted while
  it holds that id, and a file with none decodes and saves exactly as before.
  A plugin profile is stored as `engine = "plugin:<id>"` with its dialect in
  `speaks` (`Engine::as_str()`) and its string as typed in `connection`, so an
  older build reads the whole tag as an engine it lacks and holds the profile
  back. One this build cannot open is held back the same way, with the reason
  `unavailable_reason` gives as its hint: "Needs the odbc plugin" when no
  discovered plugin has the id, "Made by a newer DBDelve (dialect `x`)" for a
  dialect it does not know, the dialect's own refusal for one no plugin may
  carry, or the string's `storable()` refusal for a hand-edited secret; a
  `generic` engine with no plugin gets the Generic refusal.
- **SSM profiles have a downgrade guard.** `StoredProfile` serializes its
  engine as a table containing a required `ssm` table and the original engine
  inside it. Old readers' `Option<String>` engine cannot decode that table,
  even when the unavailable-profile reader falls back to plain deserialization.
  Current readers require the tunnel payload before normalizing the engine;
  unknown guard shapes remain unavailable. The guard is derived from `ssm`
  on every serialization, including held-back profiles, so earlier development
  profiles gain protection on save. Direct and SSH profiles keep their format.
  A proxied profile has a guard of its own (`engine = { proxy = { … } }`),
  for the reasons in `ssh-tunnels.md`'s Proxy section.
- **The window's frame** is `window.toml` beside `profiles.toml`
  (`store::window`): GPUI's `window_bounds()` and the display's UUID,
  tracked by `observe_window_bounds` and written on quit and window close.
  Launch passes them back to `open_window`; with the display gone, the size
  is centred on the primary display.
- **Passwords** go through `keyring`, never into `profiles.toml`: Keychain on
  macOS, Secret Service on Linux, Credential Manager on Windows. So do an
  SSH key's passphrase, an SSH password and a proxy's password, each as an
  item per profile in a service of its own.
- **An edit form never holds a saved secret.** It says which are saved
  (`saved_secrets`, a background read whose values are dropped on its
  thread, then `ConnectionForm::show_saved`), so a saved one is the
  placeholder "Saved" over an empty field: the eye toggle has nothing to
  reveal to whoever sits at an unlocked machine. Leaving the field empty
  keeps it, as an edit always has; typing replaces it; the button at the
  field's end marks it "Removed on save", and back (`removed`,
  `Workspace::forget_secrets`), which a Test honours too. Secrets are read
  for use only at Connect and Test. The read is matched to the form by when
  it opened, so a slow answer never lands in a later one.
- **Keybindings** are spelled `secondary-`, which GPUI reads as Cmd on macOS and
  Ctrl elsewhere. Never `cmd-`: on Linux that is Super, which the window manager
  takes first. Every binding is rebindable from Settings (`keybindings.rs`), and
  a rebind or reset takes effect as soon as the profile write succeeds.
  A failed save leaves the previous shortcut and menus in place and shows
  an error in Settings. Each edit checks the saved overrides under the
  profiles lock and changes just one action. Other saves carry the file's
  overrides forward, including on quit. `keybindings::rebind` preserves
  the widgets' bindings ahead of the registry's and the workspace reinstalls
  the menu bar so AppKit picks up the new shortcuts. The recorder intercepts keys
  before GPUI can assemble a chord, so it waits for another stroke when
  the keys so far start a longer binding. It ignores repeats until the
  prefix key is released or the window loses focus. Enter saves just
  the prefix. Saving warns if either shortcut may block the other.
  Escape cancels. Linux XKB reports shifted punctuation as the resulting
  symbol, so Previous Connection uses Ctrl+~ there and yields to an existing
  override starting with that stroke.
  Minimize, Hide and Hide Others are macOS-only (`@macos`); each such default
  (Cmd-M, Cmd-H, Opt-Cmd-H) yields to any valid override starting with that
  chord, including a multi-stroke one.
  Collision checks compare parsed keystrokes (`secondary-m` and `cmd-m` are
  equivalent there), and Settings reads the same effective chords as startup,
  so a suppressed macOS default is shown as unbound, not as a conflict.
  `secondary-s` is Save in the query editor (`Editor > Input`) and Apply Edits
  everywhere else. Apply Edits is scoped to the workspace's root
  (`Workspace`) rather than left global, because a global binding outranks
  every scoped one and Save could never take the chord; the conflict check
  treats `Workspace` as on every path and lists the pair in `INERT_IN`. Save
  As has no default chord, since `secondary-shift-s` is Toggle Sidebar's;
  Open SQL File is `secondary-o`.

## Opening files from the desktop

A SQLite or DuckDB file handed over by the desktop (a double-click, Open With,
a path on the command line, Finder sending one on macOS, or one dropped on the
window) connects at once (`workspace::launch`). Each path is decided by
`launch::opening` and nowhere else:

- **A saved profile on the same file is reused**, matched by canonical path
  (`sql_file::canonical`, with `~/` expanded), whatever its engine. It keeps
  its own mode and settings, so one the user put in Full opens in Full.
- **Otherwise a profile is made and saved**, named after the file's stem, in
  Read-only like every new connection, holding the absolute path the desktop
  gave. The engine comes from the file's first bytes (SQLite's 16-byte header,
  DuckDB's `DUCK` after its checksum), never from the extension alone: `.db`
  is DuckDB's as often as SQLite's, and `Thumbs.db` is neither. An empty file
  is SQLite's only when named as one, since SQLite makes a database in it and
  DuckDB refuses it. A DuckDB path with spaces at either end is refused too,
  since DuckDB trims what it opens and would open another file.
- **A regular data file** with no database signature or saved profile goes
  to `open_data_tabs` just like a drop. This happens after registering the
  databases but before connecting the restored profile at launch, so the
  file opens in front and an unrelated connection stays idle.
- **Anything else is refused** without making a profile. Keep the reason from
  the metadata check so a missing file, a directory and an inaccessible path
  are distinguished from an unsupported format without another disk read.
  A database that fails to open shows the usual connection failure.

A drop is sorted by extension alone (`launch::named_as_database`), since it is
sorted on the window's thread: a dropped database without one of the
extensions goes to the data files and is refused there, and a dropped `.db`
that is no database is refused by its bytes as above. What `opening` needs
from the disk, the paths and every saved profile's file resolved, is read by
`launch::resolve` on the blocking pool (`Workspace::open_sorted`), so a stalled
mount never holds the window, and apart from the drop's SQL files, so a stalled
one of those holds no database back; only at launch, with nothing on screen
yet, is it read in place. A profile made since that read began, by a drop that
overlapped it, is matched by the path as written (the `ponytail:` on
`launch::opening`). The databases are
opened before the drop's SQL and data files, which then open in front of them,
and what any of them refused is said once, after all have opened, since each
new tab clears the notice.

Several paths at once are each found or made, and the last comes to the front.
At launch it replaces the profile the last session was left on, after the
`PG*` environment's, before anything connects, and the tabs restored for every
profile stay as they were. On macOS that takes the files Finder sends before
the window exists (`Opener::take_waiting`), since AppKit sends them before
launch finishes; opened later, they would connect after the restored profile
already had.

**One DBDelve per variant.** Two processes on one support directory each save
`profiles.toml` and their tabs' buffers whole, and the last to save drops the
other's. On Linux and Windows, where the desktop starts a process per Open
With (on Windows per selected file), `crate::instance` makes the first launch
hold `<support directory>.instance.lock` and listen on a loopback port it
writes, with a random token, to `<support directory>.instance`, both beside
the directory a Nightly import moves aside; a later launch hands it the paths (none brings the
window forward, and a path that is not Unicode goes as the OS spells it) and
exits before touching the data directory. If no answer
comes within five seconds it runs alone, as before. macOS needs none of it:
AppKit keeps one app per bundle and sends a running one the files.
`launch::Opener` takes both and holds anything that comes before the window
exists.

## Optional native drivers

An optional native driver keeps its original engine and profile format.
`Target::driver_id` only names a download when this build needs it. A plugin
speaking that dialect still uses its own executable. A missing native driver
never puts a profile into the unavailable-profile fallback. It stays editable
and idle, and `begin_connect` stops before reading secrets or opening tunnels.
The connection form also gates Test and Connect while an installation is
missing. Saving a profile, new or existing, remains possible.

The in-app updater prepares installed drivers for the new app release.
After an external upgrade the workspace checks the installed inventory
against the running release at launch, even for drivers without saved
profiles. Only working installations participate in this background pass.
It never opens a connection. A missing or damaged installation is handled
by saved-profile migration or explicit repair.

On first launch with an extracted engine, capture only its previously
saved native profiles before environment or file opens. The per-variant
`driver-migrations.json` records the original profile IDs while setup is
pending. It also records completed and deliberately removed engines.
The profile lock protects that small read-modify-write. Downloads run in
the background under a separate lock. A failed download can retry on the
next launch for those same profiles. New profiles and imports do not
become background download requests.

The setup prompt groups missing drivers. Dismissing it is stored as
`driver_setup_dismissed`. The active profile can still install its own
driver. Only an explicit Install and connect or the original startup
connection blocked on migration may resume after setup. Check the profile
identity, generation and target again at completion. Installing in Settings
or the connection form alone never starts a session.

## The connection form

Pick the engine first, from the searchable picker the engine pill in the form's header opens; it decides which fields exist.
Then paste a URL into the form's URL row, which fills the fields as it lands (one
typed rather than pasted fills them on Enter), or fill the fields in. Where
`Target::takes_service` (a built-in driver only), a service stands in for the
host and username, which are otherwise required; what it leaves unset fails on
connect, naming the key.
`secondary-enter` connects, or saves an edit (`submit_connection`, scoped to
`ConnectionForm`): it is Run Query's chord, and the unscoped Run Query reaches
the form first, finds no handler there and lets it through
(`keybindings::INERT_IN` is what tells the conflict check so). **Test** opens
the connection the way **Connect** would (keychain password, Read-only hold)
and throws it away, so a profile can be checked before it is saved.
**Save**, on a new connection, checks the form and writes the profile as
**Connect** does and leaves it idle: what was in front stays there, the
welcome surface included, which lists the new profile to open later. It needs
no driver, and it is refused when a load or restore failure disables profile writes
for the session
(`Workspace::store_unreadable`), where Connect opens the profile for the
session alone.
**Tunnel** picks one way in, `Transport`: None, SSH, AWS SSM
(`Target::takes_ssm_tunnel`), Proxy (`Target::takes_proxy`), Kubernetes
(`Target::takes_k8s_tunnel`) or Cloud SQL (`Target::takes_cloud_sql`). One selector
rather than a switch each, so a profile saved from the form never names two
(`tunnel::selected` refuses one that does); the fields of the transports not
picked keep what was typed, unread, and only the picked one is saved.
Where `Target::takes_password_command`, Password command and Expires after
sit under Password, always drawn for those engines so neither leaves the screen
holding focus. While the command holds anything, Password is disabled with
"From the command" as its placeholder; what was typed in it stays but is not
read, so the config's password is blank and nothing reaches the Keychain. The
command is stored as typed (`password_command`, `password_expires` in
`profiles.toml`), and restore drops one from an engine that does not take it.

**The ODBC tile** is one tile per discovered plugin (`Target::tiles`, after the
built-ins, wearing one generic plug icon), shown only when the bridge is
staged or bundled. Its fields are fixed (`Fields::ConnectionString`):
Connection (a DSN, or `key=value;` pairs, stored as typed), User, Password (the
keychain, as everywhere) and SQL dialect, Generic first, which decides quoting,
paging and the Read-only hold. There is no URL row and no host or database of
DBDelve's to draw: the address is the driver's, inside the string. Picking the
tile again keeps the dialect picked under it. Save refuses a string
`odbc_string::storable` refuses, so no secret reaches `profiles.toml`; the
password goes in its own field. With SSH, AWS SSM or a proxy picked under
Tunnel, the line under Connection says what the forward will reach and which
keys it points at it, or why it cannot, from the same parser `open` uses, and
Save refuses what it refuses. Test reports what the driver reached ("Connected to DB2/LINUXX8664
through …") and, when that names a built-in dialect other than the one picked,
offers it in one click, never switching unasked. An unnamed profile is called
"ODBC (Generic SQL)", since the string can carry nothing safe to name it by.
