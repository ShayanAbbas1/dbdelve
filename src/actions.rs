//! Every action the keymap can dispatch.
//!
//! The ones carrying a field say which thing they act on, because the surface
//! they come from cannot always be inferred from focus. The rest are the
//! zero-field verbs `actions!` generates.

use gpui::{Action, actions};
use serde::Deserialize;

use crate::{
    db::ExplainMode, export::FixedCopy, filter::Operator, import::Source, session::EditMode,
    sql::Mode,
};

/// Close a group relative to the active tab, in strip order.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) enum CloseRelative {
    Others,
    Left,
    Right,
}

/// A header click. The column is the one in the grid; which statement it
/// belongs to is whatever surface is in front, because that is the grid the
/// click came from.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SortColumn {
    pub(crate) column: usize,
}

/// A grid's refusal of what was typed into a cell, which the grid has
/// nowhere to say.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct RefuseEdit {
    pub(crate) reason: String,
}

/// The column a filter bar narrows on, picked from the bar's dropdown. The bar
/// is named by position in the stack, which is how every one of these reaches
/// it: the stack is what the user is pointing at.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetFilterColumn {
    pub(crate) row: usize,
    pub(crate) column: String,
}

/// Turn a bar into one the user writes SQL into, which has no column and no
/// operator left to pick.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetFilterRaw {
    pub(crate) row: usize,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetFilterOperator {
    pub(crate) row: usize,
    pub(crate) operator: Operator,
}

/// Flip how a bar joins to the bar above it.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct ToggleFilterJoin {
    pub(crate) row: usize,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct RemoveFilter {
    pub(crate) row: usize,
}

/// Copy the active cell's row to the clipboard in the chosen shape.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct CopyRows {
    pub(crate) kind: FixedCopy,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct PreviewForeignKey;

/// The arrow on a key cell: find which relations hold rows that reference the
/// key in the active cell, and offer them.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct ShowReferences;

/// Open a relation that points at the key in the active cell, filtered to the
/// rows that reference it. The index is into the tab's `Structure::referenced_by`.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct OpenReference {
    pub(crate) index: usize,
}

/// How many rows a relation's preview asks for, `None` for all of them.
/// dbdelve's own statement carries the limit, so the only thing to say is the
/// number.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetRowLimit {
    pub(crate) rows: Option<usize>,
}

/// Whose row limit a control sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LimitTarget {
    Query(gpui::EntityId),
    Relation(u64),
    Board(u64),
    /// The Settings row limit every new tab starts from.
    Default,
}

/// A menu can still be open after switching tabs or revising a SQL review.
#[derive(Clone, PartialEq, Eq, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetBoardLimit {
    pub(crate) revision: u64,
    pub(crate) rows: Option<usize>,
}

/// The Settings row limit, `None` for no limit.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetDefaultRowLimit {
    pub(crate) rows: Option<usize>,
}

/// Swap a row-limit menu for a field to type a number of one's own into.
#[derive(Clone, PartialEq, Eq, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct CustomRowLimit {
    pub(crate) target: LimitTarget,
}

/// A popover can outlive a pane switch. The editor entity identifies its
/// owner even across connections with matching numeric tab ids.
#[derive(Clone, PartialEq, Eq, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct QueryMenu {
    pub(crate) editor: gpui::EntityId,
    pub(crate) choice: QueryChoice,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryChoice {
    Explain(ExplainMode),
    Limit(Option<usize>),
}

/// How many rows a query tab keeps of what its statements return, `None` for
/// all of them. The statement is never changed: see AGENTS.md, hard rule 1.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetQueryLimit {
    pub(crate) rows: Option<usize>,
}

/// How the view in front sends its edits, picked from the status bar's menu.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetEditMode {
    pub(crate) mode: EditMode,
}

/// Ask the server how it would run the statement under the cursor. The mode
/// travels with the action because it is the user's choice at the menu, and the
/// difference between the two is whether the statement is executed.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct ExplainQuery {
    pub(crate) mode: ExplainMode,
}

/// Change what this connection is allowed to do, picked from the titlebar's
/// mode menu. The mode travels with the action because it is the user's
/// choice at the menu, not something the handler can infer.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct SetMode {
    pub(crate) mode: Mode,
}

/// Bring another client's connections in. One action for every source, so
/// each gets its own row in the keybinding settings without its own handler.
#[derive(Clone, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = dbdelve, no_json)]
pub(crate) struct ImportConnections {
    pub(crate) source: Source,
}

actions!(
    dbdelve,
    [
        RunQuery,
        CancelQuery,
        FormatQuery,
        ToggleComment,
        ShowEditor,
        ConfirmDialog,
        TickDialogBox,
        PreviousDialogButton,
        NextDialogButton,
        SelectTheme,
        SelectDatabase,
        SaveQuery,
        SaveQueryAs,
        OpenSqlFiles,
        NewQuery,
        NextProfile,
        PreviousProfile,
        NextTab,
        PreviousTab,
        MoveTabLeft,
        MoveTabRight,
        NextResult,
        PreviousResult,
        ShowMessages,
        CopyPlan,
        NewConnection,
        NewProject,
        ZoomEditorIn,
        ZoomEditorOut,
        ResetEditorZoom,
        NextPage,
        RefreshRelation,
        RefreshConnection,
        PreviousPage,
        ClearFilter,
        AddFilter,
        ToggleNextJoin,
        NewRow,
        ImportRows,
        ImportRowsFromClipboard,
        // The File menu's, bound to nothing: macOS takes an action's binding as
        // its menu item's key equivalent, scope and all, and would answer a
        // `cmd-v` nothing else took -- in the sidebar, say -- by importing.
        MenuImportRowsFromClipboard,
        EditCell,
        // The larger editor for a text or JSON value, on whatever is being
        // edited: a cell, a row panel field or a field of the New row form.
        EditText,
        CopySelection,
        CopyCell,
        HideColumn,
        TogglePinColumn,
        ShowAllColumns,
        SortActiveColumn,
        CopyRow,
        CopyResults,
        SetNull,
        SetEmpty,
        SetDefault,
        // Drops the active cell's staged edit alone, back to the value the
        // server sent; the row's other edits stay.
        RevertCell,
        RequestWriteMode,
        // Dispatched by the grid when a step key finds no cell to step to and an
        // input is open; no key binds it. The grid does not know the view's edit
        // mode, so the workspace decides what the edge does.
        StepPastEdge,
        ToggleAutoCommit,
        CommitTransaction,
        RollbackTransaction,
        FollowForeignKey,
        DeleteRow,
        ApplyEdits,
        DiscardEdits,
        NextEdit,
        PreviousEdit,
        FuzzyOpen,
        GoToColumn,
        CommandPalette,
        PaletteNext,
        PalettePrevious,
        PaletteNextScope,
        PalettePreviousScope,
        PaletteScopeLeft,
        PaletteScopeRight,
        PaletteRowActions,
        PaletteHistoryFilter,
        PaletteHistorySort,
        SwitchConnection,
        Disconnect,
        SearchEverything,
        CycleMode,
        CloseTab,
        CloseAllTabs,
        ToggleSidebar,
        ToggleAgentPanel,
        DisconnectAgents,
        ShowAgentActivity,
        ToggleResults,
        ToggleSplit,
        SplitRight,
        SplitLeft,
        SplitUp,
        SplitDown,
        FocusPaneLeft,
        FocusPaneRight,
        FocusPaneUp,
        FocusPaneDown,
        HidePane,
        ToggleRowPanel,
        ToggleRowEdit,
        ToggleJsonResults,
        ToggleMapResults,
        ToggleStructure,
        ToggleResultsFocus,
        FocusSidebar,
        CollapseAllSchemas,
        ExpandAllSchemas,
        OpenSidebarItem,
        AcceptCompletion,
        OpenSettings,
        ResetConfirmations,
        OpenLogsFolder,
        CopyDiagnostics,
        CheckForUpdates,
        About,
        SubmitConnection,
        Quit,
        Minimize,
        Hide,
        HideOthers,
        ShowAll,
        OpenDiagramTable,
        OpenDiagramStructure,
        FindInDiagram,
        DiagramFindNext,
        DiagramFindPrevious,
        DiagramFindPick,
        DiagramFocusLeft,
        DiagramFocusRight,
        DiagramFocusUp,
        DiagramFocusDown,
        UsersListPrevious,
        UsersListNext,
        UsersListFirst,
        UsersListLast,
        ColumnPickerNext,
        ColumnPickerPrev,
    ]
);
