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
        FilterRows, FindInDiagram, FocusPaneDown, FocusPaneLeft, FocusPaneRight, FocusPaneUp,
        FocusSidebar, FollowForeignKey, FormatQuery, FuzzyOpen, GoToColumn, Hide, HideColumn,
        HideOthers, HidePane, ImportConnections, ImportRows, ImportRowsFromClipboard, Minimize,
        MoveTabLeft, MoveTabRight, NewConnection, NewProject, NewQuery, NewRow, NextDialogButton,
        NextEdit, NextPage, NextProfile, NextResult, NextTab, OpenDiagramStructure,
        OpenDiagramTable, OpenLogsFolder, OpenSettings, OpenSidebarItem, OpenSqlFiles,
        PaletteHistoryFilter, PaletteHistorySort, PaletteNext, PaletteNextScope, PalettePrevious,
        PalettePreviousScope, PaletteRowActions, PaletteScopeLeft, PaletteScopeRight,
        PreviousDialogButton, PreviousEdit, PreviousPage, PreviousProfile, PreviousResult,
        PreviousTab, Quit, RefreshConnection, RefreshRelation, ResetConfirmations, ResetEditorZoom,
        RollbackTransaction, RunQuery, SaveQuery, SaveQueryAs, SearchEverything, SelectDatabase,
        SelectTheme, SetDefault, SetEmpty, SetMode, SetNull, ShowAll, ShowAllColumns, ShowEditor,
        ShowMessages, ShowReferences, SortActiveColumn, SplitDown, SplitLeft, SplitRight, SplitUp,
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
    label_key: &'static str,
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

impl KeybindingSpec {
    pub(crate) fn label(&self) -> &'static str {
        crate::i18n::t(self.label_key)
    }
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
            label_key: $label,
            context: $context,
            defaults: &[$($default),*],
            macos_only: true,
        }
    };
    (($id:literal, $label:literal, $context:expr, [$($default:expr),*], $($action:tt)+)) => {
        KeybindingSpec {
            id: $id,
            label_key: $label,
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
    ("run_query", "keybindings.run_query", None, ["secondary-enter"], RunQuery),
    // Only the planning mode gets a chord. The other one runs the statement,
    // and a keystroke away from `secondary-enter` is too close to reach for by
    // accident when reaching for it is a write.
    ("explain_query", "keybindings.explain_query", None, ["secondary-shift-enter"], ExplainQuery { mode: ExplainMode::Plan }),
    ("format_query", "keybindings.format_query", None, ["secondary-shift-f"], FormatQuery),
    // Scoped to the window's root rather than left global: a global binding
    // outranks every scoped one, and Save takes this chord in the query
    // editor, which sits deeper (see `INERT_IN`).
    ("apply_edits", "keybindings.apply_edits", Some("Workspace"), ["secondary-s"], ApplyEdits),
    ("save_query", "keybindings.save_query", Some("Editor > Input"), ["secondary-s"], SaveQuery),
    // No chord: `secondary-shift-s` is Toggle Sidebar's.
    ("save_query_as", "keybindings.save_query_as", None, [], SaveQueryAs),
    ("open_sql_files", "keybindings.open_sql_files", None, ["secondary-o"], OpenSqlFiles),
    ("new_query", "keybindings.new_query", None, ["secondary-t"], NewQuery),
    ("new_connection", "keybindings.new_connection", None, ["secondary-shift-n"], NewConnection),
    ("new_project", "keybindings.new_project", None, [], NewProject),
    ("close_tab", "keybindings.close_tab", None, ["secondary-w"], CloseTab),
    ("close_other_tabs", "keybindings.close_other_tabs", None, [], CloseRelative::Others),
    ("close_tabs_left", "keybindings.close_tabs_left", None, [], CloseRelative::Left),
    ("close_tabs_right", "keybindings.close_tabs_right", None, [], CloseRelative::Right),
    // Zed's chord for closing every item in a pane.
    ("close_all_tabs", "keybindings.close_all_tabs", None, ["secondary-k w"], CloseAllTabs),
    ("refresh_relation", "keybindings.refresh_relation", None, ["secondary-r"], RefreshRelation),
    ("refresh_connection", "keybindings.refresh_connection", None, ["secondary-shift-r"], RefreshConnection),
    ("next_tab", "keybindings.next_tab", None, ["ctrl-tab"], NextTab),
    ("previous_tab", "keybindings.previous_tab", None, ["ctrl-shift-tab"], PreviousTab),
    ("next_profile", "keybindings.next_profile", None, ["ctrl-`"], NextProfile),
    ("previous_profile", "keybindings.previous_profile", None, [PREVIOUS_PROFILE], PreviousProfile),
    ("show_editor", "keybindings.show_editor", None, ["escape"], ShowEditor),
    // Still keyed by the id of the cycle this replaced, so an override saved
    // against it keeps working.
    ("cycle_theme", "keybindings.cycle_theme", None, ["secondary-k t"], SelectTheme),
    ("select_database", "keybindings.select_database", None, ["secondary-k d"], SelectDatabase),
    ("open_settings", "keybindings.open_settings", None, ["secondary-,"], OpenSettings),
    // Keyed by the id it had as a search across everything, so an override
    // saved against it keeps working.
    ("fuzzy_open", "keybindings.fuzzy_open", None, ["secondary-p"], FuzzyOpen),
    ("go_to_column", "keybindings.go_to_column", None, ["secondary-shift-o"], GoToColumn),
    ("command_palette", "keybindings.command_palette", None, ["secondary-shift-p"], CommandPalette),
    ("switch_connection", "keybindings.switch_connection", None, [], SwitchConnection),
    ("disconnect", "keybindings.disconnect", None, [], Disconnect),
    ("search_everything", "keybindings.search_everything", None, [], SearchEverything),
    ("cycle_mode", "keybindings.cycle_mode", None, [], CycleMode),
    ("toggle_auto_commit", "keybindings.toggle_auto_commit", None, [], ToggleAutoCommit),
    ("commit_transaction", "keybindings.commit_transaction", None, [], CommitTransaction),
    ("rollback_transaction", "keybindings.rollback_transaction", None, [], RollbackTransaction),
    ("palette_previous", "keybindings.palette_previous", Some("Palette > Input"), ["up"], PalettePrevious),
    ("palette_next", "keybindings.palette_next", Some("Palette > Input"), ["down"], PaletteNext),
    ("palette_next_scope", "keybindings.palette_next_scope", Some("Palette > Input"), ["tab"], PaletteNextScope),
    ("palette_previous_scope", "keybindings.palette_previous_scope", Some("Palette > Input"), ["shift-tab"], PalettePreviousScope),
    // The caret's keys too: they move it while it can move, and only at the
    // field's edge do they reach the scopes (`Palette::arrow`).
    ("palette_scope_left", "keybindings.palette_scope_left", Some("Palette > Input"), ["left"], PaletteScopeLeft),
    ("palette_scope_right", "keybindings.palette_scope_right", Some("Palette > Input"), ["right"], PaletteScopeRight),
    ("palette_row_actions", "keybindings.palette_row_actions", Some("Palette > Input"), ["shift-enter"], PaletteRowActions),
    // Alt and a letter, which neither the field nor any unscoped binding
    // holds: `secondary-f` is the field's search and `secondary-shift-f`
    // Format Query, which as an unscoped binding would win over these. Outside
    // History they are handed on to the field.
    ("palette_history_filter", "keybindings.palette_history_filter", Some("Palette > Input"), ["secondary-k f"], PaletteHistoryFilter),
    ("palette_history_sort", "keybindings.palette_history_sort", Some("Palette > Input"), ["secondary-k o"], PaletteHistorySort),
    ("zoom_editor_in", "keybindings.zoom_editor_in", None, ["secondary-+", "secondary-="], ZoomEditorIn),
    ("zoom_editor_out", "keybindings.zoom_editor_out", None, ["secondary--"], ZoomEditorOut),
    ("reset_editor_zoom", "keybindings.reset_editor_zoom", None, ["secondary-0"], ResetEditorZoom),
    ("edit_cell", "keybindings.edit_cell", Some("DataTable"), ["enter"], EditCell),
    // Unscoped: a cell, the row panel and the New row form share no context.
    ("edit_text", "keybindings.edit_text", None, ["secondary-e"], EditText),
    ("copy", "keybindings.copy", Some("DataTable"), ["secondary-c"], CopySelection),
    // Copy's chord before Copy copied rows, kept so a chord put on it still
    // copies the active cell alone.
    ("copy_cell", "keybindings.copy_cell", Some("DataTable"), [], CopyCell),
    // Not the spreadsheet's `ctrl-shift-n`: off macOS that is New Connection's
    // keys, and New Connection wins even with a cell focused -- which left
    // this unreachable there. Clearing a cell with the delete key is the
    // gesture anyway, and it collides with nothing on any platform.
    ("set_null", "keybindings.set_null", Some("DataTable"), ["secondary-backspace"], SetNull),
    ("accept_completion", "keybindings.accept_completion", Some("Input && mode == editor"), ["tab"], AcceptCompletion),
    ("toggle_comment", "keybindings.toggle_comment", Some("Editor > Input"), ["secondary-/"], ToggleComment),
    // Run Query's chord, which reaches the form first and finds nothing to
    // run there: see `INERT_IN`.
    ("submit_connection", "keybindings.submit_connection", Some("ConnectionForm"), ["secondary-enter"], SubmitConnection),
    ("confirm_dialog", "keybindings.confirm_dialog", Some("Dialog"), ["enter"], ConfirmDialog),
    // Not the buttons': a space typed into a prompt that has just taken the
    // keyboard must never press Run.
    ("tick_dialog_box", "keybindings.tick_dialog_box", Some("Dialog"), ["space"], TickDialogBox),
    ("previous_dialog_button", "keybindings.previous_dialog_button", Some("Dialog"), ["left", "shift-tab"], PreviousDialogButton),
    ("next_dialog_button", "keybindings.next_dialog_button", Some("Dialog"), ["right", "tab"], NextDialogButton),
    ("toggle_sidebar", "keybindings.toggle_sidebar", None, ["secondary-shift-s"], ToggleSidebar),
    ("toggle_agent_panel", "keybindings.toggle_agent_panel", None, ["secondary-i"], ToggleAgentPanel),
    // The kill switch for agent access. Unscoped, so it fires wherever focus is.
    ("disconnect_agents", "keybindings.disconnect_agents", None, ["secondary-shift-k"], DisconnectAgents),
    ("split_right", "keybindings.split_right", None, ["secondary-k right"], SplitRight),
    ("split_left", "keybindings.split_left", None, ["secondary-k left"], SplitLeft),
    ("split_up", "keybindings.split_up", None, ["secondary-k up"], SplitUp),
    ("split_down", "keybindings.split_down", None, ["secondary-k down"], SplitDown),
    ("focus_pane_left", "keybindings.focus_pane_left", None, ["secondary-k shift-left"], FocusPaneLeft),
    ("focus_pane_right", "keybindings.focus_pane_right", None, ["secondary-k shift-right"], FocusPaneRight),
    ("focus_pane_up", "keybindings.focus_pane_up", None, ["secondary-k shift-up"], FocusPaneUp),
    ("focus_pane_down", "keybindings.focus_pane_down", None, ["secondary-k shift-down"], FocusPaneDown),
    ("hide_pane", "keybindings.hide_pane", None, [], HidePane),
    ("toggle_split", "keybindings.toggle_split", None, ["secondary-k s"], ToggleSplit),
    // The chord VS Code folds its bottom panel with.
    ("toggle_results", "keybindings.toggle_results", None, ["secondary-j"], ToggleResults),
    ("toggle_row_panel", "keybindings.toggle_row_panel", None, ["secondary-shift-i"], ToggleRowPanel),
    ("toggle_row_edit", "keybindings.toggle_row_edit", None, ["secondary-shift-e"], ToggleRowEdit),
    // Beside Toggle Results' `secondary-j`: both change what the results pane shows.
    ("toggle_json_results", "keybindings.toggle_json_results", None, ["secondary-shift-j"], ToggleJsonResults),
    ("toggle_map_results", "keybindings.toggle_map_results", None, ["secondary-shift-m"], ToggleMapResults),
    ("toggle_structure", "keybindings.toggle_structure", None, ["secondary-shift-d"], ToggleStructure),
    ("toggle_results_focus", "keybindings.toggle_results_focus", None, ["secondary-k r"], ToggleResultsFocus),
    ("focus_sidebar", "keybindings.focus_sidebar", None, ["secondary-k e"], FocusSidebar),
    ("collapse_all_schemas", "keybindings.collapse_all_schemas", None, [], CollapseAllSchemas),
    ("expand_all_schemas", "keybindings.expand_all_schemas", None, [], ExpandAllSchemas),
    ("open_sidebar_item", "keybindings.open_sidebar_item", Some("Explorer"), ["enter"], OpenSidebarItem),
    ("quit", "keybindings.quit", None, ["secondary-q"], Quit),
    // AppKit only wires Window > Minimize through the application menu on
    // macOS. Like every `@macos` default, it is omitted when a configured
    // binding already owns its chord (`chords_for`).
    ("minimize", "keybindings.minimize", None, ["cmd-m"], @macos, Minimize),
    // The application menu's Hide items, which AppKit gives every app but
    // GPUI does not: without them `cmd-h` does nothing.
    ("hide", "keybindings.hide", None, ["cmd-h"], @macos, Hide),
    ("hide_others", "keybindings.hide_others", None, ["alt-cmd-h"], @macos, HideOthers),
    ("show_all", "keybindings.show_all", None, [], @macos, ShowAll),
    // macOS's own stop chord. Unscoped, so it beats the input's `cmd-.` code
    // actions, which no editor here offers.
    ("cancel_query", "keybindings.cancel_query", None, ["secondary-."], CancelQuery),
    ("move_tab_left", "keybindings.move_tab_left", None, ["ctrl-shift-pageup"], MoveTabLeft),
    ("move_tab_right", "keybindings.move_tab_right", None, ["ctrl-shift-pagedown"], MoveTabRight),
    ("show_completions", "keybindings.show_completions", Some("Input && mode == editor"), ["ctrl-space"], ShowCompletions),
    // Click or command-palette only today; listed so they can be given a
    // chord for the first time.
    ("set_mode_read_only", "keybindings.set_mode_read_only", None, [], SetMode { mode: Mode::ReadOnly }),
    ("set_mode_read_write", "keybindings.set_mode_read_write", None, [], SetMode { mode: Mode::ReadWrite }),
    ("set_mode_full", "keybindings.set_mode_full", None, [], SetMode { mode: Mode::Full }),
    ("reset_confirmations", "keybindings.reset_confirmations", None, [], ResetConfirmations),
    ("open_logs_folder", "keybindings.open_logs_folder", None, [], OpenLogsFolder),
    ("copy_diagnostics", "keybindings.copy_diagnostics", None, [], CopyDiagnostics),
    ("check_for_updates", "keybindings.check_for_updates", None, [], CheckForUpdates),
    ("about", "keybindings.about", None, [], About),
    ("next_result", "keybindings.next_result", None, [], NextResult),
    ("previous_result", "keybindings.previous_result", None, [], PreviousResult),
    ("show_messages", "keybindings.show_messages", None, [], ShowMessages),
    ("copy_plan", "keybindings.copy_plan", None, [], CopyPlan),
    ("next_page", "keybindings.next_page", None, [], NextPage),
    ("previous_page", "keybindings.previous_page", None, [], PreviousPage),
    ("clear_filter", "keybindings.clear_filter", None, [], ClearFilter),
    ("add_filter", "keybindings.add_filter", None, [], AddFilter),
    // The grid's alone: the query editor's search and a diagram's Find Table
    // hold the same chord where they have the keyboard.
    ("filter_rows", "keybindings.filter_rows", Some("DataTable"), ["secondary-f"], FilterRows),
    ("toggle_next_join", "keybindings.toggle_next_join", None, [], ToggleNextJoin),
    ("new_row", "keybindings.new_row", None, [], NewRow),
    ("import_rows", "keybindings.import_rows", None, [], ImportRows),
    // A cell input open in the grid keeps its own paste: its binding sits
    // deeper on the focus path, and the deepest match wins.
    ("import_rows_from_clipboard", "keybindings.import_rows_from_clipboard", Some("DataTable"), ["secondary-v"], ImportRowsFromClipboard),
    // Scoped like `set_null` rather than left global: they act on the grid's
    // active cell, so a chord put on one later must not fire from the editor.
    ("set_empty", "keybindings.set_empty", Some("DataTable"), [], SetEmpty),
    ("set_default", "keybindings.set_default", Some("DataTable"), [], SetDefault),
    ("copy_row", "keybindings.copy_row", Some("DataTable"), [], CopyRow),
    ("copy_results", "keybindings.copy_results", Some("DataTable"), [], CopyResults),
    ("copy_rows_text", "keybindings.copy_rows_text", Some("DataTable"), [], CopyRows { kind: FixedCopy::Text }),
    ("copy_rows_csv", "keybindings.copy_rows_csv", Some("DataTable"), [], CopyRows { kind: FixedCopy::Csv }),
    ("copy_rows_csv_header", "keybindings.copy_rows_csv_header", Some("DataTable"), [], CopyRows { kind: FixedCopy::CsvWithHeader }),
    ("copy_rows_json", "keybindings.copy_rows_json", Some("DataTable"), [], CopyRows { kind: FixedCopy::Json }),
    ("copy_rows_insert", "keybindings.copy_rows_insert", Some("DataTable"), [], CopyRows { kind: FixedCopy::InsertSql }),
    ("hide_column", "keybindings.hide_column", Some("DataTable"), [], HideColumn),
    ("toggle_pin_column", "keybindings.toggle_pin_column", Some("DataTable"), [], TogglePinColumn),
    ("show_all_columns", "keybindings.show_all_columns", Some("DataTable"), [], ShowAllColumns),
    ("sort_active_column", "keybindings.sort_active_column", Some("DataTable"), [], SortActiveColumn),
    ("follow_foreign_key", "keybindings.follow_foreign_key", None, [], FollowForeignKey),
    ("show_references", "keybindings.show_references", Some("DataTable"), [], ShowReferences),
    ("delete_row", "keybindings.delete_row", None, [], DeleteRow),
    ("discard_edits", "keybindings.discard_edits", None, [], DiscardEdits),
    ("next_edit", "keybindings.next_edit", None, [], NextEdit),
    ("previous_edit", "keybindings.previous_edit", None, [], PreviousEdit),
    ("import_dbeaver", "keybindings.import_dbeaver", None, [], ImportConnections { source: Source::DBeaver }),
    ("import_tableplus", "keybindings.import_tableplus", None, [], ImportConnections { source: Source::TablePlus }),
    ("diagram_open_table", "keybindings.diagram_open_table", Some("Diagram"), ["enter"], OpenDiagramTable),
    // Run Query's chord, which a diagram hands on: see `INERT_IN`.
    ("diagram_open_structure", "keybindings.diagram_open_structure", Some("Diagram"), ["secondary-enter"], OpenDiagramStructure),
    ("diagram_find", "keybindings.diagram_find", Some("Diagram"), ["secondary-f"], FindInDiagram),
    // The find field's caret takes left and right first, being deeper on the
    // focus path, but hands them on at the end of its text; the diagram
    // ignores them while the field is open.
    ("diagram_focus_left", "keybindings.diagram_focus_left", Some("Diagram"), ["left"], DiagramFocusLeft),
    ("diagram_focus_right", "keybindings.diagram_focus_right", Some("Diagram"), ["right"], DiagramFocusRight),
    ("diagram_focus_up", "keybindings.diagram_focus_up", Some("Diagram"), ["up"], DiagramFocusUp),
    ("diagram_focus_down", "keybindings.diagram_focus_down", Some("Diagram"), ["down"], DiagramFocusDown),
    // Against the field, as the palette's are: a descendant predicate is what
    // takes the arrows back from the input (AGENTS.md, "GPUI hazards").
    ("diagram_find_next", "keybindings.diagram_find_next", Some("DiagramFind > Input"), ["down"], DiagramFindNext),
    ("diagram_find_previous", "keybindings.diagram_find_previous", Some("DiagramFind > Input"), ["up"], DiagramFindPrevious),
    // Its own rather than the input's submit, which hands the keystroke on to
    // Open Table behind it.
    ("diagram_find_pick", "keybindings.diagram_find_pick", Some("DiagramFind > Input"), ["enter"], DiagramFindPick),
    // The Users and roles list's own context, so a form's field or a dialog
    // on top keeps its arrows. Up and Down wrap, as the palette's do.
    ("users_list_previous", "keybindings.users_list_previous", Some("UsersList"), ["up"], UsersListPrevious),
    ("users_list_next", "keybindings.users_list_next", Some("UsersList"), ["down"], UsersListNext),
    ("users_list_first", "keybindings.users_list_first", Some("UsersList"), ["home"], UsersListFirst),
    ("users_list_last", "keybindings.users_list_last", Some("UsersList"), ["end"], UsersListLast),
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
/// dropped while another action's override starts with it in a context that
/// overlaps.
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
            || matches!(spec.id, "toggle_agent_panel" | "edit_text" | "filter_rows")
            || (cfg!(target_os = "linux") && spec.id == "previous_profile"))
            && available_registry().any(|other| {
                other.id != spec.id
                    && contexts_overlap(spec.context, other.context)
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
        .map(|spec| spec.label())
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
    fn filter_rows_yields_only_to_a_shortcut_that_reaches_the_grid() {
        let spec = available_registry()
            .find(|s| s.id == "filter_rows")
            .unwrap();
        let overrides = HashMap::from([("run_query".into(), "secondary-f".into())]);
        assert!(chords_for(spec, &overrides).is_empty());
        let overrides = HashMap::from([("toggle_comment".into(), "secondary-f".into())]);
        assert_eq!(chords_for(spec, &overrides), spec.defaults);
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
            Some(comment.label())
        );
        let overrides = HashMap::from([(completion.id.to_string(), "secondary-/".to_string())]);
        assert_eq!(
            conflict("secondary-/", comment.context, comment.id, &overrides),
            Some(completion.label())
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
