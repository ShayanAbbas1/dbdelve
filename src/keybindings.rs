//! The keybinding registry: every action a user can put a chord on, its
//! shipped default (if any), and the scope it fires in.
//!
//! `profiles.toml` stores only the overrides a user actually set, keyed by
//! [`KeybindingSpec::id`] -- a default that changes in a later build still
//! reaches anyone who never touched that row.
//!
//! Defaults are spelled `secondary-`, which GPUI reads as Cmd on macOS and
//! Ctrl everywhere else. `cmd-` would parse too, but it sets the platform
//! modifier, which on Linux is Super -- a key the window manager takes before
//! the app ever sees it. An override already on disk in the older `cmd-`
//! spelling still parses and still wins; it just carries that macOS meaning
//! with it.
//!
//! GPUI shares one keymap between DBDelve and the widgets. Tag the registry's
//! entries so a live rebind can replace just those, including any defaults
//! that now yield to an override.

use std::collections::HashMap;

use gpui::{App, KeyBinding, KeyBindingMetaIndex, Keystroke};

use gpui_component::input::ShowCompletions;

use crate::actions::CloseRelative;
use crate::{
    actions::{
        About, AcceptCompletion, AddFilter, ApplyEdits, CancelQuery, CheckForUpdates, ClearFilter,
        CloseAllTabs, CloseTab, CollapseAllSchemas, CommandPalette, CommitTransaction,
        ConfirmDialog, CopyCell, CopyDiagnostics, CopyPlan, CopyResults, CopyRow, CopyRows,
        CopySelection, CycleMode, DeleteRow, DiagramFindNext, DiagramFindPick, DiagramFindPrevious,
        DiagramFocusDown, DiagramFocusLeft, DiagramFocusRight, DiagramFocusUp, DiscardEdits,
        Disconnect, DisconnectAgents, EditCell, EditText, ExpandAllSchemas, ExplainQuery,
        FindInDiagram, FocusPaneDown, FocusPaneLeft, FocusPaneRight, FocusPaneUp, FocusSidebar,
        FollowForeignKey, FormatQuery, FuzzyOpen, GoToColumn, Hide, HideColumn, HideOthers,
        HidePane, ImportConnections, ImportRows, ImportRowsFromClipboard, Minimize, MoveTabLeft,
        MoveTabRight, NewConnection, NewProject, NewQuery, NewRow, NextDialogButton, NextEdit,
        NextPage, NextProfile, NextResult, NextTab, OpenDiagramStructure, OpenDiagramTable,
        OpenLogsFolder, OpenSettings, OpenSidebarItem, OpenSqlFiles, PaletteHistoryFilter,
        PaletteHistorySort, PaletteNext, PaletteNextScope, PalettePrevious, PalettePreviousScope,
        PaletteRowActions, PaletteScopeLeft, PaletteScopeRight, PreviousDialogButton, PreviousEdit,
        PreviousPage, PreviousProfile, PreviousResult, PreviousTab, Quit, RefreshConnection,
        RefreshRelation, ResetConfirmations, ResetEditorZoom, RollbackTransaction, RunQuery,
        SaveQuery, SaveQueryAs, SearchEverything, SelectDatabase, SelectTheme, SetDefault,
        SetEmpty, SetMode, SetNull, ShowAll, ShowAllColumns, ShowEditor, ShowMessages,
        ShowReferences, SortActiveColumn, SplitDown, SplitLeft, SplitRight, SplitUp,
        SubmitConnection, SwitchConnection, TickDialogBox, ToggleAgentPanel, ToggleAutoCommit,
        ToggleComment, ToggleJsonResults, ToggleMapResults, ToggleNextJoin, TogglePinColumn,
        ToggleResults, ToggleResultsFocus, ToggleRowEdit, ToggleRowPanel, ToggleSidebar,
        ToggleSplit, ToggleStructure, UsersListFirst, UsersListLast, UsersListNext,
        UsersListPrevious, ZoomEditorIn, ZoomEditorOut,
    },
    db::ExplainMode,
    export::FixedCopy,
    import::Source,
    sql::Mode,
};

/// One entry in the registry.
pub(crate) struct KeybindingSpec {
    /// Stable storage key. Never shown; changing it would orphan anyone's
    /// override, so treat it as append-only.
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    /// `None` means global. Scoped bindings can still share a focus path --
    /// see [`contexts_overlap`].
    pub(crate) context: Option<&'static str>,
    /// More than one only for `zoom_editor_in`, which ships both the shifted
    /// and unshifted key so `+` reads the same on every layout. An override
    /// replaces the whole list with a single chord.
    pub(crate) defaults: &'static [&'static str],
    /// Platform-specific actions stay out of the keymap and Settings on other
    /// platforms.
    pub(crate) macos_only: bool,
}

/// Whether `key` is a modifier held on its own. GPUI reports one as a
/// keystroke of its own when it is pressed and released alone, and "⌘" is not
/// a chord anyone means to bind.
pub(crate) fn is_modifier(key: &str) -> bool {
    matches!(key, "shift" | "control" | "alt" | "platform" | "function")
}

/// XKB reports a translated symbol on key-up. GPUI omits the scan code,
/// so also accept the shifted and plain symbols of the same US layout key.
/// This comparison only ends repeat suppression. Bindings keep their symbols.
pub(crate) fn released_prefix_key(held: &str, released: &str) -> bool {
    if held == released {
        return true;
    }
    let ([down], [up]) = (held.as_bytes(), released.as_bytes()) else {
        return false;
    };
    const PLAIN: &[u8] = br#"`1234567890-=[]\;',./"#;
    const SHIFT: &[u8] = br##"~!@#$%^&*()_+{}|:"<>?"##;
    PLAIN
        .iter()
        .zip(SHIFT)
        .any(|(a, b)| (down == a && up == b) || (down == b && up == a))
}

/// Whether GPUI can read `chord` back. `KeyBinding::new` panics on one it
/// cannot, and the overrides come off disk -- a hand-edited `profiles.toml`
/// gets its default back rather than a launch that dies on the keymap.
pub(crate) fn is_parseable(chord: &str) -> bool {
    !chord.is_empty()
        && chord
            .split_whitespace()
            .all(|stroke| Keystroke::parse(stroke).is_ok())
}

// The action is matched as a token sequence rather than an `ident` so that one
// carrying a field can be bound too: `expr` cannot be followed by the closing
// paren of the row, and every action is spelled here as a literal value.
macro_rules! registry_spec {
    (($id:literal, $label:literal, $context:expr, [$($default:expr),*], @macos, $($action:tt)+)) => {
        KeybindingSpec {
            id: $id,
            label: $label,
            context: $context,
            defaults: &[$($default),*],
            macos_only: true,
        }
    };
    (($id:literal, $label:literal, $context:expr, [$($default:expr),*], $($action:tt)+)) => {
        KeybindingSpec {
            id: $id,
            label: $label,
            context: $context,
            defaults: &[$($default),*],
            macos_only: false,
        }
    };
}

// Zero has the same precedence as GPUI's untagged bindings.
const REGISTRY_SOURCE: KeyBindingMetaIndex = KeyBindingMetaIndex(0);

macro_rules! registry_binding {
    (($id:literal, $label:literal, $context:expr, [$($default:expr),*], @macos, $($action:tt)+), $overrides:ident, $bindings:ident) => {
        if cfg!(target_os = "macos") {
            let spec = registry_spec!(($id, $label, $context, [$($default),*], @macos, $($action)+));
            for chord in chords_for(&spec, $overrides) {
                $bindings.push(KeyBinding::new(chord, $($action)+, $context).with_meta(REGISTRY_SOURCE));
            }
        }
    };
    (($id:literal, $label:literal, $context:expr, [$($default:expr),*], $($action:tt)+), $overrides:ident, $bindings:ident) => {
        let spec = registry_spec!(($id, $label, $context, [$($default),*], $($action)+));
        for chord in chords_for(&spec, $overrides) {
            $bindings.push(KeyBinding::new(chord, $($action)+, $context).with_meta(REGISTRY_SOURCE));
        }
    };
}

macro_rules! registry {
    ($(($($entry:tt)+)),* $(,)?) => {
        pub(crate) const REGISTRY: &[KeybindingSpec] = &[
            $(registry_spec!(($($entry)+))),*
        ];

        /// Every `KeyBinding` DBDelve registers: a user's
        /// override where one was set, the shipped defaults otherwise.
        pub(crate) fn build_bindings(overrides: &HashMap<String, String>) -> Vec<KeyBinding> {
            let mut bindings = Vec::new();
            $(
                registry_binding!(($($entry)+), overrides, bindings);
            )*
            bindings
        }
    };
}

/// GPUI can only clear the whole map. Restore widget bindings in their
/// original order before ours so ties resolve exactly as they do at launch.
pub(crate) fn rebind(overrides: &HashMap<String, String>, cx: &mut App) {
    let mut bindings: Vec<_> = cx
        .key_bindings()
        .borrow()
        .bindings()
        .filter(|binding| binding.meta() != Some(REGISTRY_SOURCE))
        .cloned()
        .collect();
    bindings.extend(build_bindings(overrides));
    cx.clear_key_bindings();
    cx.bind_keys(bindings);
}

// GPUI on Linux takes the shifted symbol from XKB and drops Shift for
// punctuation. On a US layout Ctrl+Shift+grave therefore arrives as Ctrl+~.
const PREVIOUS_PROFILE: &str = if cfg!(target_os = "linux") {
    "ctrl-~"
} else {
    "ctrl-shift-`"
};

registry! {
    ("run_query", "Run Query", None, ["secondary-enter"], RunQuery),
    // Only the planning mode gets a chord. The other one runs the statement,
    // and a keystroke away from `secondary-enter` is too close to reach for by
    // accident when reaching for it is a write.
    ("explain_query", "Explain Query", None, ["secondary-shift-enter"], ExplainQuery { mode: ExplainMode::Plan }),
    ("format_query", "Format Query", None, ["secondary-shift-f"], FormatQuery),
    // Scoped to the window's root rather than left global: a global binding
    // outranks every scoped one, and Save takes this chord in the query
    // editor, which sits deeper (see `INERT_IN`).
    ("apply_edits", "Apply Edits", Some("Workspace"), ["secondary-s"], ApplyEdits),
    ("save_query", "Save", Some("Editor > Input"), ["secondary-s"], SaveQuery),
    // No chord: `secondary-shift-s` is Toggle Sidebar's.
    ("save_query_as", "Save As", None, [], SaveQueryAs),
    ("open_sql_files", "Open SQL File", None, ["secondary-o"], OpenSqlFiles),
    ("new_query", "New Query Tab", None, ["secondary-t"], NewQuery),
    ("new_connection", "New Connection", None, ["secondary-shift-n"], NewConnection),
    ("new_project", "New Project", None, [], NewProject),
    ("close_tab", "Close Tab", None, ["secondary-w"], CloseTab),
    ("close_other_tabs", "Close Other Tabs", None, [], CloseRelative::Others),
    ("close_tabs_left", "Close Tabs to the Left", None, [], CloseRelative::Left),
    ("close_tabs_right", "Close Tabs to the Right", None, [], CloseRelative::Right),
    // Zed's chord for closing every item in a pane.
    ("close_all_tabs", "Close All Tabs", None, ["secondary-k w"], CloseAllTabs),
    ("refresh_relation", "Refresh Rows", None, ["secondary-r"], RefreshRelation),
    ("refresh_connection", "Refresh Schema", None, ["secondary-shift-r"], RefreshConnection),
    ("next_tab", "Next Tab", None, ["ctrl-tab"], NextTab),
    ("previous_tab", "Previous Tab", None, ["ctrl-shift-tab"], PreviousTab),
    ("next_profile", "Next Connection", None, ["ctrl-`"], NextProfile),
    ("previous_profile", "Previous Connection", None, [PREVIOUS_PROFILE], PreviousProfile),
    ("show_editor", "Dismiss", None, ["escape"], ShowEditor),
    // Still keyed by the id of the cycle this replaced, so an override saved
    // against it keeps working.
    ("cycle_theme", "Select Theme", None, ["secondary-k t"], SelectTheme),
    ("select_database", "Select Database", None, ["secondary-k d"], SelectDatabase),
    ("open_settings", "Open Settings", None, ["secondary-,"], OpenSettings),
    // Keyed by the id it had as a search across everything, so an override
    // saved against it keeps working.
    ("fuzzy_open", "Go to Object", None, ["secondary-p"], FuzzyOpen),
    ("go_to_column", "Go to Column", None, ["secondary-shift-o"], GoToColumn),
    ("command_palette", "Command Palette", None, ["secondary-shift-p"], CommandPalette),
    ("switch_connection", "Switch Connection", None, [], SwitchConnection),
    ("disconnect", "Disconnect", None, [], Disconnect),
    ("search_everything", "Search Everything", None, [], SearchEverything),
    ("cycle_mode", "Cycle Access Level", None, [], CycleMode),
    ("toggle_auto_commit", "Toggle Auto-commit", None, [], ToggleAutoCommit),
    ("commit_transaction", "Commit", None, [], CommitTransaction),
    ("rollback_transaction", "Roll Back", None, [], RollbackTransaction),
    ("palette_previous", "Palette: Previous Row", Some("Palette > Input"), ["up"], PalettePrevious),
    ("palette_next", "Palette: Next Row", Some("Palette > Input"), ["down"], PaletteNext),
    ("palette_next_scope", "Palette: Next Scope", Some("Palette > Input"), ["tab"], PaletteNextScope),
    ("palette_previous_scope", "Palette: Previous Scope", Some("Palette > Input"), ["shift-tab"], PalettePreviousScope),
    // The caret's keys too: they move it while it can move, and only at the
    // field's edge do they reach the scopes (`Palette::arrow`).
    ("palette_scope_left", "Palette: Arrow to Previous Scope", Some("Palette > Input"), ["left"], PaletteScopeLeft),
    ("palette_scope_right", "Palette: Arrow to Next Scope", Some("Palette > Input"), ["right"], PaletteScopeRight),
    ("palette_row_actions", "Palette: Row Actions", Some("Palette > Input"), ["shift-enter"], PaletteRowActions),
    // Alt and a letter, which neither the field nor any unscoped binding
    // holds: `secondary-f` is the field's search and `secondary-shift-f`
    // Format Query, which as an unscoped binding would win over these. Outside
    // History they are handed on to the field.
    ("palette_history_filter", "Palette: Cycle History Status", Some("Palette > Input"), ["secondary-k f"], PaletteHistoryFilter),
    ("palette_history_sort", "Palette: Cycle History Sort", Some("Palette > Input"), ["secondary-k o"], PaletteHistorySort),
    ("zoom_editor_in", "Zoom In", None, ["secondary-+", "secondary-="], ZoomEditorIn),
    ("zoom_editor_out", "Zoom Out", None, ["secondary--"], ZoomEditorOut),
    ("reset_editor_zoom", "Reset Zoom", None, ["secondary-0"], ResetEditorZoom),
    ("edit_cell", "Edit Cell", Some("DataTable"), ["enter"], EditCell),
    // Unscoped: a cell, the row panel and the New row form share no context.
    ("edit_text", "Edit Text in Editor", None, ["secondary-e"], EditText),
    ("copy", "Copy", Some("DataTable"), ["secondary-c"], CopySelection),
    // Copy's chord before Copy copied rows, kept so a chord put on it still
    // copies the active cell alone.
    ("copy_cell", "Copy Cell", Some("DataTable"), [], CopyCell),
    // Not the spreadsheet's `ctrl-shift-n`: off macOS that is New Connection's
    // keys, and New Connection wins even with a cell focused -- which left
    // this unreachable there. Clearing a cell with the delete key is the
    // gesture anyway, and it collides with nothing on any platform.
    ("set_null", "Set Cell to NULL", Some("DataTable"), ["secondary-backspace"], SetNull),
    ("accept_completion", "Accept Completion", Some("Input && mode == editor"), ["tab"], AcceptCompletion),
    ("toggle_comment", "Toggle Line Comment", Some("Editor > Input"), ["secondary-/"], ToggleComment),
    // Run Query's chord, which reaches the form first and finds nothing to
    // run there: see `INERT_IN`.
    ("submit_connection", "Connect or Save Connection", Some("ConnectionForm"), ["secondary-enter"], SubmitConnection),
    ("confirm_dialog", "Dialog: Press Selected Button", Some("Dialog"), ["enter"], ConfirmDialog),
    // Not the buttons': a space typed into a prompt that has just taken the
    // keyboard must never press Run.
    ("tick_dialog_box", "Dialog: Tick Selected Box", Some("Dialog"), ["space"], TickDialogBox),
    ("previous_dialog_button", "Dialog: Previous Button", Some("Dialog"), ["left", "shift-tab"], PreviousDialogButton),
    ("next_dialog_button", "Dialog: Next Button", Some("Dialog"), ["right", "tab"], NextDialogButton),
    ("toggle_sidebar", "Toggle Sidebar", None, ["secondary-shift-s"], ToggleSidebar),
    ("toggle_agent_panel", "Toggle Agent Panel", None, ["secondary-i"], ToggleAgentPanel),
    // The kill switch for agent access. Unscoped, so it fires wherever focus is.
    ("disconnect_agents", "Disconnect Agents", None, ["secondary-shift-k"], DisconnectAgents),
    ("split_right", "Split Right", None, ["secondary-k right"], SplitRight),
    ("split_left", "Split Left", None, ["secondary-k left"], SplitLeft),
    ("split_up", "Split Up", None, ["secondary-k up"], SplitUp),
    ("split_down", "Split Down", None, ["secondary-k down"], SplitDown),
    ("focus_pane_left", "Focus Pane Left", None, ["secondary-k shift-left"], FocusPaneLeft),
    ("focus_pane_right", "Focus Pane Right", None, ["secondary-k shift-right"], FocusPaneRight),
    ("focus_pane_up", "Focus Pane Up", None, ["secondary-k shift-up"], FocusPaneUp),
    ("focus_pane_down", "Focus Pane Down", None, ["secondary-k shift-down"], FocusPaneDown),
    ("hide_pane", "Hide Pane", None, [], HidePane),
    ("toggle_split", "Toggle Split Screen", None, ["secondary-k s"], ToggleSplit),
    // The chord VS Code folds its bottom panel with.
    ("toggle_results", "Toggle Results", None, ["secondary-j"], ToggleResults),
    ("toggle_row_panel", "Toggle Row Panel", None, ["secondary-shift-i"], ToggleRowPanel),
    ("toggle_row_edit", "Toggle Row Panel Edit Mode", None, ["secondary-shift-e"], ToggleRowEdit),
    // Beside Toggle Results' `secondary-j`: both change what the results pane shows.
    ("toggle_json_results", "Toggle Table / JSON", None, ["secondary-shift-j"], ToggleJsonResults),
    ("toggle_map_results", "Toggle Table / Map", None, ["secondary-shift-m"], ToggleMapResults),
    ("toggle_structure", "Toggle Data / Structure", None, ["secondary-shift-d"], ToggleStructure),
    ("toggle_results_focus", "Toggle Editor / Results Focus", None, ["secondary-k r"], ToggleResultsFocus),
    ("focus_sidebar", "Focus Sidebar", None, ["secondary-k e"], FocusSidebar),
    ("collapse_all_schemas", "Collapse All Schemas", None, [], CollapseAllSchemas),
    ("expand_all_schemas", "Expand All Schemas", None, [], ExpandAllSchemas),
    ("open_sidebar_item", "Sidebar: Open Selected", Some("Explorer"), ["enter"], OpenSidebarItem),
    ("quit", "Quit DBDelve", None, ["secondary-q"], Quit),
    // AppKit only wires Window > Minimize through the application menu on
    // macOS. Like every `@macos` default, it is omitted when a configured
    // binding already owns its chord (`chords_for`).
    ("minimize", "Minimize Window", None, ["cmd-m"], @macos, Minimize),
    // The application menu's Hide items, which AppKit gives every app but
    // GPUI does not: without them `cmd-h` does nothing.
    ("hide", "Hide DBDelve", None, ["cmd-h"], @macos, Hide),
    ("hide_others", "Hide Others", None, ["alt-cmd-h"], @macos, HideOthers),
    ("show_all", "Show All", None, [], @macos, ShowAll),
    // macOS's own stop chord. Unscoped, so it beats the input's `cmd-.` code
    // actions, which no editor here offers.
    ("cancel_query", "Cancel Query", None, ["secondary-."], CancelQuery),
    ("move_tab_left", "Move Tab Left", None, ["ctrl-shift-pageup"], MoveTabLeft),
    ("move_tab_right", "Move Tab Right", None, ["ctrl-shift-pagedown"], MoveTabRight),
    ("show_completions", "Show Completions", Some("Input && mode == editor"), ["ctrl-space"], ShowCompletions),
    // Click or command-palette only today; listed so they can be given a
    // chord for the first time.
    ("set_mode_read_only", "Access Level: Read-only", None, [], SetMode { mode: Mode::ReadOnly }),
    ("set_mode_read_write", "Access Level: Read-write", None, [], SetMode { mode: Mode::ReadWrite }),
    ("set_mode_full", "Access Level: Full", None, [], SetMode { mode: Mode::Full }),
    ("reset_confirmations", "Reset Silenced Confirmations", None, [], ResetConfirmations),
    ("open_logs_folder", "Open Logs Folder", None, [], OpenLogsFolder),
    ("copy_diagnostics", "Copy Diagnostics", None, [], CopyDiagnostics),
    ("check_for_updates", "Check for Updates", None, [], CheckForUpdates),
    ("about", "About", None, [], About),
    ("next_result", "Next Result", None, [], NextResult),
    ("previous_result", "Previous Result", None, [], PreviousResult),
    ("show_messages", "Toggle Messages", None, [], ShowMessages),
    ("copy_plan", "Copy Plan", None, [], CopyPlan),
    ("next_page", "Next Page", None, [], NextPage),
    ("previous_page", "Previous Page", None, [], PreviousPage),
    ("clear_filter", "Clear Filter", None, [], ClearFilter),
    ("add_filter", "Add Filter", None, [], AddFilter),
    ("toggle_next_join", "Toggle Join Type", None, [], ToggleNextJoin),
    ("new_row", "Insert", None, [], NewRow),
    ("import_rows", "Import Rows", None, [], ImportRows),
    // A cell input open in the grid keeps its own paste: its binding sits
    // deeper on the focus path, and the deepest match wins.
    ("import_rows_from_clipboard", "Import Rows from Clipboard", Some("DataTable"), ["secondary-v"], ImportRowsFromClipboard),
    // Scoped like `set_null` rather than left global: they act on the grid's
    // active cell, so a chord put on one later must not fire from the editor.
    ("set_empty", "Set Cell to Empty", Some("DataTable"), [], SetEmpty),
    ("set_default", "Set Cell to Default", Some("DataTable"), [], SetDefault),
    ("copy_row", "Copy Row", Some("DataTable"), [], CopyRow),
    ("copy_results", "Copy Results", Some("DataTable"), [], CopyResults),
    ("copy_rows_text", "Copy Row as Text", Some("DataTable"), [], CopyRows { kind: FixedCopy::Text }),
    ("copy_rows_csv", "Copy Row as CSV", Some("DataTable"), [], CopyRows { kind: FixedCopy::Csv }),
    ("copy_rows_csv_header", "Copy Row as CSV with Header", Some("DataTable"), [], CopyRows { kind: FixedCopy::CsvWithHeader }),
    ("copy_rows_json", "Copy Row as JSON", Some("DataTable"), [], CopyRows { kind: FixedCopy::Json }),
    ("copy_rows_insert", "Copy Row as INSERT SQL", Some("DataTable"), [], CopyRows { kind: FixedCopy::InsertSql }),
    ("hide_column", "Hide Column", Some("DataTable"), [], HideColumn),
    ("toggle_pin_column", "Pin or Unpin Column", Some("DataTable"), [], TogglePinColumn),
    ("show_all_columns", "Show All Columns", Some("DataTable"), [], ShowAllColumns),
    ("sort_active_column", "Sort by Column", Some("DataTable"), [], SortActiveColumn),
    ("follow_foreign_key", "Follow Foreign Key", None, [], FollowForeignKey),
    ("show_references", "Show References", Some("DataTable"), [], ShowReferences),
    ("delete_row", "Delete Row", None, [], DeleteRow),
    ("discard_edits", "Discard Edits", None, [], DiscardEdits),
    ("next_edit", "Next Edit", None, [], NextEdit),
    ("previous_edit", "Previous Edit", None, [], PreviousEdit),
    ("import_dbeaver", "Import Connections from DBeaver", None, [], ImportConnections { source: Source::DBeaver }),
    ("import_tableplus", "Import Connections from TablePlus", None, [], ImportConnections { source: Source::TablePlus }),
    ("diagram_open_table", "Diagram: Open Table", Some("Diagram"), ["enter"], OpenDiagramTable),
    // Run Query's chord, which a diagram hands on: see `INERT_IN`.
    ("diagram_open_structure", "Diagram: Open Structure", Some("Diagram"), ["secondary-enter"], OpenDiagramStructure),
    ("diagram_find", "Diagram: Find Table", Some("Diagram"), ["secondary-f"], FindInDiagram),
    // The find field's caret takes left and right first, being deeper on the
    // focus path, but hands them on at the end of its text; the diagram
    // ignores them while the field is open.
    ("diagram_focus_left", "Diagram: Focus Card Left", Some("Diagram"), ["left"], DiagramFocusLeft),
    ("diagram_focus_right", "Diagram: Focus Card Right", Some("Diagram"), ["right"], DiagramFocusRight),
    ("diagram_focus_up", "Diagram: Focus Card Above", Some("Diagram"), ["up"], DiagramFocusUp),
    ("diagram_focus_down", "Diagram: Focus Card Below", Some("Diagram"), ["down"], DiagramFocusDown),
    // Against the field, as the palette's are: a descendant predicate is what
    // takes the arrows back from the input (AGENTS.md, "GPUI hazards").
    ("diagram_find_next", "Diagram: Next Match", Some("DiagramFind > Input"), ["down"], DiagramFindNext),
    ("diagram_find_previous", "Diagram: Previous Match", Some("DiagramFind > Input"), ["up"], DiagramFindPrevious),
    // Its own rather than the input's submit, which hands the keystroke on to
    // Open Table behind it.
    ("diagram_find_pick", "Diagram: Pick Match", Some("DiagramFind > Input"), ["enter"], DiagramFindPick),
    // The Users and roles list's own context, so a form's field or a dialog
    // on top keeps its arrows. Up and Down wrap, as the palette's do.
    ("users_list_previous", "Users: Previous Role", Some("UsersList"), ["up"], UsersListPrevious),
    ("users_list_next", "Users: Next Role", Some("UsersList"), ["down"], UsersListNext),
    ("users_list_first", "Users: First Role", Some("UsersList"), ["home"], UsersListFirst),
    ("users_list_last", "Users: Last Role", Some("UsersList"), ["end"], UsersListLast),
}

/// The bindings that exist on this platform. macOS-only actions stay out of
/// Settings and out of conflict checks everywhere else.
pub(crate) fn available_registry() -> impl Iterator<Item = &'static KeybindingSpec> {
    REGISTRY
        .iter()
        .filter(|spec| !spec.macos_only || cfg!(target_os = "macos"))
}

/// Whether both bindings can apply at the same focus path. The query editor
/// supplies both the surface's wrapper and the widget's editor-mode context,
/// and the workspace's root is on every path.
fn contexts_overlap(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, _) | (_, None) | (Some("Workspace"), _) | (_, Some("Workspace")) => true,
        (Some("Editor > Input"), Some("Input && mode == editor"))
        | (Some("Input && mode == editor"), Some("Editor > Input")) => true,
        (Some(a), Some(b)) => a == b,
    }
}

/// Actions that never take their chord inside a context, so a binding scoped
/// there may share it. GPUI tries the unscoped binding first (AGENTS.md,
/// "GPUI hazards"), nothing on the connection form handles Run Query (a
/// diagram's hands it on), and the keystroke goes on to the context's own
/// binding. Apply Edits is scoped to the root, so the query editor's Save,
/// deeper on the path, outranks it there.
const INERT_IN: &[(&str, &str)] = &[
    ("run_query", "ConnectionForm"),
    ("run_query", "Diagram"),
    ("apply_edits", "Editor > Input"),
];

fn inert(id: &str, context: Option<&str>) -> bool {
    INERT_IN
        .iter()
        .any(|&(action, within)| action == id && Some(within) == context)
}

fn same_chord(a: &str, b: &str) -> bool {
    let mut a = a.split_whitespace().map(Keystroke::parse);
    let mut b = b.split_whitespace().map(Keystroke::parse);
    loop {
        match (a.next(), b.next()) {
            (Some(Ok(a)), Some(Ok(b))) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// The chords currently in force for `spec`: its override if it has one,
/// its shipped defaults otherwise, except that a new platform default is
/// dropped while another action's override starts with it.
pub(crate) fn chords_for<'a>(
    spec: &'a KeybindingSpec,
    overrides: &'a HashMap<String, String>,
) -> Vec<&'a str> {
    match overrides.get(spec.id) {
        Some(chord) if is_parseable(chord) => vec![chord.as_str()],
        // An existing binding owns the chord even if one sequence is
        // a prefix of the other. Sharing just the leader is fine.
        _ if spec.id.starts_with("focus_pane_")
            && available_registry().any(|other| {
                other.id != spec.id
                    && overrides.get(other.id).is_some_and(|chord| {
                        is_parseable(chord)
                            && !chord.trim().is_empty()
                            && spec.defaults.iter().any(|default| {
                                chord
                                    .split_whitespace()
                                    .zip(default.split_whitespace())
                                    .all(|(a, b)| same_chord(a, b))
                            })
                    })
            }) =>
        {
            Vec::new()
        }
        // Preserve shortcuts assigned before this default was introduced.
        _ if (spec.macos_only
            || spec.id == "toggle_agent_panel"
            || spec.id == "edit_text"
            || (cfg!(target_os = "linux") && spec.id == "previous_profile"))
            && available_registry().any(|other| {
                other.id != spec.id
                    && overrides.get(other.id).is_some_and(|chord| {
                        is_parseable(chord)
                            && chord.split_whitespace().next().is_some_and(|first| {
                                spec.defaults
                                    .iter()
                                    .any(|default| same_chord(first, default))
                            })
                    })
            }) =>
        {
            Vec::new()
        }
        _ => spec.defaults.to_vec(),
    }
}

/// The recorder intercepts strokes before GPUI sees them, so it has to
/// recognize a prefix itself. Compare parsed keys so Ctrl-K on Linux and
/// Cmd-K on macOS both find the shipped secondary-k chords.
pub(crate) fn is_prefix(input: &str, overrides: &HashMap<String, String>) -> bool {
    available_registry().any(|spec| {
        chords_for(spec, overrides).into_iter().any(|bound| {
            let mut strokes = bound.split_whitespace();
            input
                .split_whitespace()
                .all(|key| strokes.next().is_some_and(|stroke| same_chord(key, stroke)))
                && strokes.next().is_some()
        })
    })
}

/// The label of whichever action already holds `chord` in a context that
/// would collide with `context`, if any. `exclude_id` is left out of the
/// search so re-saving an action's own binding unchanged never flags
/// against itself.
pub(crate) fn conflict(
    chord: &str,
    context: Option<&str>,
    exclude_id: &str,
    overrides: &HashMap<String, String>,
) -> Option<&'static str> {
    available_registry()
        .find(|spec| {
            spec.id != exclude_id
                && contexts_overlap(spec.context, context)
                && !inert(spec.id, context)
                && !inert(exclude_id, spec.context)
                && chords_for(spec, overrides)
                    .iter()
                    .any(|bound| same_chord(bound, chord))
        })
        .map(|spec| spec.label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn an_existing_ctrl_tilde_override_keeps_its_binding() {
        let overrides = HashMap::from([("run_query".to_string(), "ctrl-~".to_string())]);
        let keymap = gpui::Keymap::new(build_bindings(&overrides));
        let (bindings, _) = keymap.bindings_for_input(&[Keystroke::parse("ctrl-~").unwrap()], &[]);
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].action().partial_eq(&RunQuery));
        let previous = available_registry()
            .find(|spec| spec.id == "previous_profile")
            .unwrap();
        assert!(chords_for(previous, &overrides).is_empty());
    }

    #[test]
    fn agent_panel_yields_to_an_existing_shortcut() {
        let spec = available_registry()
            .find(|s| s.id == "toggle_agent_panel")
            .unwrap();
        let overrides = HashMap::from([("run_query".into(), "secondary-i x".into())]);
        assert!(chords_for(spec, &overrides).is_empty());
    }

    #[test]
    fn the_text_editor_yields_to_an_existing_shortcut() {
        let spec = available_registry().find(|s| s.id == "edit_text").unwrap();
        let overrides = HashMap::from([("run_query".into(), "secondary-e".into())]);
        assert!(chords_for(spec, &overrides).is_empty());
        assert_eq!(chords_for(spec, &HashMap::new()), ["secondary-e"]);
    }

    #[test]
    fn pane_navigation_yields_to_custom_chords_and_their_prefixes() {
        let left = available_registry()
            .find(|s| s.id == "focus_pane_left")
            .unwrap();
        let leader = if cfg!(target_os = "macos") {
            "cmd-k"
        } else {
            "ctrl-k"
        };
        for suffix in ["", " shift-left", " shift-left x"] {
            let overrides = HashMap::from([("run_query".into(), format!("{leader}{suffix}"))]);
            assert!(chords_for(left, &overrides).is_empty());
            assert_eq!(
                conflict(
                    &format!("{leader} shift-left"),
                    None,
                    "run_query",
                    &overrides
                ),
                None
            );
        }
        let mut overrides = HashMap::from([("run_query".into(), format!("{leader} shift-right"))]);
        assert_eq!(chords_for(left, &overrides), left.defaults);
        overrides.insert(left.id.into(), "alt-j".into());
        assert_eq!(chords_for(left, &overrides), ["alt-j"]);
    }

    #[test]
    fn same_context_collision_is_a_conflict() {
        let overrides = HashMap::new();
        assert_eq!(
            conflict("secondary-enter", None, "quit", &overrides),
            Some("Run Query")
        );
    }

    #[test]
    fn disjoint_specific_contexts_do_not_conflict() {
        let overrides = HashMap::new();
        // `enter` belongs to Edit Cell, but only inside "DataTable".
        assert_eq!(
            conflict(
                "enter",
                Some("Input && mode == editor"),
                "accept_completion",
                &overrides
            ),
            None
        );
    }

    #[test]
    fn completion_and_comment_overrides_conflict_in_the_query_editor() {
        let completion = available_registry()
            .find(|spec| spec.id == "accept_completion")
            .unwrap();
        let comment = available_registry()
            .find(|spec| spec.id == "toggle_comment")
            .unwrap();
        let overrides = HashMap::from([(comment.id.to_string(), "tab".to_string())]);
        assert_eq!(
            conflict("tab", completion.context, completion.id, &overrides),
            Some(comment.label)
        );
        let overrides = HashMap::from([(completion.id.to_string(), "secondary-/".to_string())]);
        assert_eq!(
            conflict("secondary-/", comment.context, comment.id, &overrides),
            Some(completion.label)
        );
    }

    #[test]
    fn override_is_what_gets_checked_against() {
        let mut overrides = HashMap::new();
        overrides.insert("quit".to_string(), "cmd-enter".to_string());
        assert_eq!(
            conflict("cmd-enter", None, "run_query", &overrides),
            Some("Quit DBDelve")
        );
    }

    #[test]
    fn a_captured_keystroke_is_stored_in_a_form_that_reads_back() {
        // What the capture stores is `Keystroke::unparse`. `to_string` is the
        // glyphs a menu draws -- `⌘⇧P` -- and nothing parses those back.
        let captured = Keystroke::parse("cmd-shift-p").unwrap();
        assert!(is_parseable(&captured.unparse()));
    }

    #[test]
    fn an_unreadable_override_falls_back_to_the_default() {
        let mut overrides = HashMap::new();
        overrides.insert("quit".to_string(), "⌘⏎".to_string());
        // `KeyBinding::new` panics on a stroke it cannot parse, so a
        // `profiles.toml` holding one used to take the launch with it.
        assert!(!build_bindings(&overrides).is_empty());
    }

    #[test]
    fn no_shipped_default_collides_with_another() {
        let overrides = HashMap::new();
        for spec in available_registry() {
            for chord in spec.defaults {
                assert_eq!(
                    conflict(chord, spec.context, spec.id, &overrides),
                    None,
                    "{chord} on {}",
                    spec.id
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn configured_macos_default_override_keeps_its_chord_until_removed() {
        let cases: [(&str, &str, &str, &dyn gpui::Action); 3] = [
            ("minimize", "Minimize Window", "m", &Minimize),
            ("hide", "Hide DBDelve", "h", &Hide),
            ("hide_others", "Hide Others", "alt-h", &HideOthers),
        ];
        for (id, label, key, action) in cases {
            let spec = available_registry().find(|spec| spec.id == id).unwrap();
            let native = format!("cmd-{key}");
            for chord in [native.clone(), format!("secondary-{key}")] {
                let mut overrides = HashMap::from([("run_query".to_string(), chord.clone())]);
                let keymap = gpui::Keymap::new(build_bindings(&overrides));
                let (bindings, _) =
                    keymap.bindings_for_input(&[Keystroke::parse(&native).unwrap()], &[]);
                assert!(bindings[0].action().partial_eq(&RunQuery), "{chord}");
                assert!(chords_for(spec, &overrides).is_empty(), "{chord}");
                assert_eq!(conflict(&native, None, "run_query", &overrides), None);
                assert_eq!(
                    conflict(&native, None, "new_query", &overrides),
                    Some("Run Query")
                );

                overrides.remove("run_query");
                let keymap = gpui::Keymap::new(build_bindings(&overrides));
                let (bindings, _) =
                    keymap.bindings_for_input(&[Keystroke::parse(&native).unwrap()], &[]);
                assert!(bindings[0].action().partial_eq(action), "{chord}");
                assert_eq!(chords_for(spec, &overrides), spec.defaults.to_vec());
                assert_eq!(conflict(&chord, None, "run_query", &overrides), Some(label));
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_default_prefix_yields_only_to_valid_multistroke_overrides() {
        let cases: [(&str, &dyn gpui::Action); 3] =
            [("m", &Minimize), ("h", &Hide), ("alt-h", &HideOthers)];
        for (key, action) in cases {
            let first = Keystroke::parse(&format!("cmd-{key}")).unwrap();
            for chord in [format!("cmd-{key} k"), format!("secondary-{key} k")] {
                let overrides = HashMap::from([("run_query".to_string(), chord)]);
                let keymap = gpui::Keymap::new(build_bindings(&overrides));
                let (bindings, pending) =
                    keymap.bindings_for_input(std::slice::from_ref(&first), &[]);
                assert!(pending);
                assert!(bindings.is_empty());
                let (bindings, pending) = keymap
                    .bindings_for_input(&[first.clone(), Keystroke::parse("k").unwrap()], &[]);
                assert!(!pending);
                assert!(bindings[0].action().partial_eq(&RunQuery));
            }

            let overrides =
                HashMap::from([("run_query".to_string(), format!("cmd-{key} bad-key"))]);
            let keymap = gpui::Keymap::new(build_bindings(&overrides));
            let (bindings, pending) = keymap.bindings_for_input(&[first], &[]);
            assert!(!pending);
            assert!(bindings[0].action().partial_eq(action));
        }
    }

    #[test]
    fn the_form_shares_run_querys_chord_and_nothing_else_does() {
        let mut overrides = HashMap::new();
        assert_eq!(
            conflict(
                "secondary-enter",
                Some("ConnectionForm"),
                "submit_connection",
                &overrides
            ),
            None
        );
        assert_eq!(
            conflict("secondary-enter", None, "run_query", &overrides),
            None
        );
        // Any other global action there would take the keystroke from the
        // form, Run Query moved off it or not.
        overrides.insert("run_query".to_string(), "secondary-k r".to_string());
        assert_eq!(
            conflict("secondary-enter", None, "quit", &overrides),
            Some("Connect or Save Connection")
        );
    }

    #[test]
    fn save_takes_its_chord_in_the_query_editor_and_apply_edits_everywhere_else() {
        let keymap = gpui::Keymap::new(build_bindings(&HashMap::new()));
        let chord = [Keystroke::parse("secondary-s").unwrap()];
        let path = |contexts: &[&str]| -> Vec<gpui::KeyContext> {
            contexts
                .iter()
                .map(|context| gpui::KeyContext::parse(context).unwrap())
                .collect()
        };
        let first = |contexts: &[&str]| {
            keymap.bindings_for_input(&chord, &path(contexts)).0[0]
                .action()
                .boxed_clone()
        };
        assert!(first(&["Workspace", "Editor", "Input mode=editor"]).partial_eq(&SaveQuery));
        assert!(first(&["Workspace", "DataTable"]).partial_eq(&ApplyEdits));
        assert!(first(&["Workspace"]).partial_eq(&ApplyEdits));
    }

    #[test]
    fn moving_an_action_off_a_chord_stops_it_holding_that_chord() {
        let mut overrides = HashMap::new();
        // Quit no longer sits on `cmd-enter` once this override is set, so
        // only `run_query` (excluded here, since it's the one asking) should
        // be found holding it.
        overrides.insert("quit".to_string(), "cmd-k q".to_string());
        assert_eq!(
            conflict("secondary-enter", None, "run_query", &overrides),
            None
        );
    }
}
