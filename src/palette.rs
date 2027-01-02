//! `cmd+p` and `cmd+shift+p`: one palette, one matcher, several scopes.
//!
//! The palette searches everything the active profile can reach -- its verbs,
//! its tables and routines, its saved queries, the statements it has run and
//! the other connections -- and the scope pills narrow it to one of those.
//! `cmd+p` opens on Objects, `cmd+shift+p` on Commands, and the titlebar's
//! Connections button on Connections, a tree of every project and the
//! connections in it; `tab` moves between scopes, and so do `left` and
//! `right` once the caret is at the field's edge. The pickers a command opens (themes, fonts, databases,
//! schemas, columns, projects) are the same card over a list of their own.
//! `shift-enter` opens a menu beside the row without replacing the list.
//!
//! The command scope offers only the verbs that apply to what is on screen: a
//! Run on a tab with no buffer is a row to read past.
//!
//! Neither surface decides anything. A row carries a [`Command`], the workspace
//! runs it through the same methods the buttons and keystrokes call, and the
//! palette is gone by the time it happens.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    rc::Rc,
};

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, ListSizingBehavior, MouseButton, ParentElement,
    Pixels, Render, ScrollStrategy, SharedString, StatefulInteractiveElement, Styled, Subscription,
    WeakEntity, Window, div, prelude::FluentBuilder, px, size,
};
use gpui_component::{
    Side, VirtualListScrollHandle,
    input::{InputEvent, InputState},
    menu::{PopupMenu, PopupMenuItem},
    v_virtual_list,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Workspace,
    actions::LimitTarget,
    actions::{
        PaletteHistoryFilter, PaletteHistorySort, PaletteNext, PaletteNextScope, PalettePrevious,
        PalettePreviousScope, PaletteRowActions, PaletteScopeLeft, PaletteScopeRight,
    },
    channel::Channel,
    db::{ConnectionConfig, ExplainMode, RelationKind, RoutineKind, Syntax},
    diagram_view::DiagramFile,
    explorer::ROW_LIMITS,
    explorer::{ExplorerTarget, ObjectKind},
    export::{ExportFormat, FixedCopy},
    fuzzy::{Fuzzy, Query},
    i18n::{self, Language},
    icons::{icon, saved_query_icon},
    import::Source,
    session::{
        CatalogState, ObjectBody, Profile, QueryState, ResultView, RowCount, Session,
        StructureState, Tab, routine_name,
    },
    sidebar::{
        ListingScope, NodeAction, SelectedNode, SelectionAction, ViewMode, connection_row,
        count_text, node_actions, scoped_row, selection_header,
    },
    sql,
    store::{HistoryEntry, StoredProject},
    structure_grid::Section,
    theme::{
        Appearance, ConnectionColor, FontSlot, Fonts, Theme, fonts, install_theme, layout,
        popup_theme, theme, user,
    },
    ui::{
        Control, Tone, chord_for, group_thousands, highlighted, icon_button, key_chip,
        keycap_parts, keycaps, kind_color, object_icon, one_line, raised_card, row_icon,
        row_icon_tinted, rows_label, search_field, status_dot,
    },
    update,
    workspace::{
        ReferenceSource, depth_of, opacity_for, parent_of, project_placed, project_short_name,
        project_within,
    },
};

/// How many rows each group shows under All, which is for reaching across
/// scopes in a few keystrokes rather than for reading one of them whole.
const ALL_SCOPE_GROUP_ROWS: usize = 5;
/// How many of the rows last run the Recent group shows.
const RECENT_ROWS: usize = 5;
/// How many confirmed rows the workspace remembers for the Recent group.
pub const RECENTS_KEPT: usize = 8;
const RECENT_GROUP: &str = "Recent";
/// The hover group of every row, for its actions button to show by.
const ROW_GROUP: &str = "palette-row";

/// What the search palette is narrowed to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    All,
    Commands,
    Objects,
    Queries,
    History,
    Connections,
}

impl Scope {
    pub const ALL: [Scope; 6] = [
        Scope::All,
        Scope::Commands,
        Scope::Objects,
        Scope::Queries,
        Scope::History,
        Scope::Connections,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Scope::All => i18n::t("palette.scope.all"),
            Scope::Commands => i18n::t("palette.scope.commands"),
            Scope::Objects => i18n::t("palette.scope.objects"),
            Scope::Queries => i18n::t("palette.scope.queries"),
            Scope::History => i18n::t("palette.scope.history"),
            Scope::Connections => i18n::t("palette.scope.connections"),
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Scope::All => i18n::t("palette.placeholder.all"),
            Scope::Commands => i18n::t("palette.placeholder.commands"),
            Scope::Objects => i18n::t("palette.placeholder.objects"),
            Scope::Queries => i18n::t("palette.placeholder.queries"),
            Scope::History => i18n::t("palette.placeholder.history"),
            Scope::Connections => i18n::t("palette.placeholder.connections"),
        }
    }

    fn step(self, delta: isize) -> Self {
        let at = Scope::ALL
            .iter()
            .position(|scope| *scope == self)
            .unwrap_or(0) as isize;
        Scope::ALL[(at + delta).rem_euclid(Scope::ALL.len() as isize) as usize]
    }
}

/// What a pick in the schema list does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaPick {
    Activate,
    Export,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The palette proper, narrowed to one scope.
    Search(Scope),
    /// Every family the text system knows, for one of the three slots. One mode
    /// with the slot in it rather than three: the list is the same list, and
    /// only the row's destination differs.
    Font(FontSlot),
    /// Every theme, then a row per app to import one from. The highlighted
    /// theme is installed as it moves, and only a confirmed one is kept. With
    /// a side, only that side's themes, for the theme worn while the system
    /// is light or dark.
    Theme(Option<Appearance>),
    /// The display language preference.
    Language,
    /// Every theme one app has on this machine, or one side's, previewed as
    /// the theme list previews, and imported when confirmed.
    ImportTheme(user::Source, Option<Appearance>),
    NameTheme(&'static str),
    LinkPalette,
    /// The databases on the active profile's server, as last fetched.
    Database,
    /// The schemas in the active profile's catalog, for what the pick is for.
    /// One mode with the purpose in it, as [`Mode::Font`] has its slot: the
    /// list is the same list, and only the row's destination differs.
    Schema(SchemaPick),
    /// The columns of the grid in front, to jump to one of them.
    Columns,
    /// The row limits the tab in front's menu offers, and a number of one's
    /// own.
    RowLimit,
    /// Every engine, to pick the connection form's.
    Engine,
    K8s(K8sPicker),
    /// Where the connections an import is asking about go.
    ImportProject,
    /// The relations holding rows that reference the key in the active cell,
    /// as the arrow on it lists them.
    References,
    /// The projects one connection can move into, and No project.
    MoveToProject(usize),
    /// The projects the one at this index can be nested in, and the top level.
    NestProject(usize),
    /// The field takes a project's name, and the one row confirms it: a new
    /// project, or the one at this index renamed.
    NameProject(Option<usize>),
    /// [`Mode::NameProject`] for a new project, its name begun with the one at
    /// this index, which is what nests it there.
    NameProjectIn(usize),
    /// Every project, to rename or delete one.
    Projects(ProjectVerb),
    /// Every saved query, to delete one.
    DeleteQuery,
    /// The one row that removes a connection or deletes a project, so a
    /// keystroke aimed at something else never does.
    Confirm(Target),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum K8sPicker {
    Context,
    Namespace,
    Resource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum K8sChoice {
    Context(String),
    Namespace(String),
    Resource { name: String, port: Option<u16> },
}

/// What a confirmation is about, by index into the profiles, the projects or
/// the profiles this build cannot open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Connection(usize),
    Project(usize),
    Unavailable(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProjectVerb {
    Rename,
    Delete,
}

impl Mode {
    fn scope(self) -> Option<Scope> {
        match self {
            Mode::Search(scope) => Some(scope),
            _ => None,
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Mode::Search(scope) => scope.placeholder(),
            Mode::Language => i18n::t("palette.placeholder.language"),
            Mode::Font(_) => i18n::t("palette.placeholder.font"),
            Mode::Theme(None) => i18n::t("palette.placeholder.theme"),
            Mode::Theme(Some(Appearance::Light)) => i18n::t("palette.placeholder.theme_light"),
            Mode::Theme(Some(Appearance::Dark)) => i18n::t("palette.placeholder.theme_dark"),
            Mode::ImportTheme(..) => i18n::t("palette.placeholder.import_theme"),
            Mode::NameTheme(_) => crate::i18n::t("palette.rename_the_theme"),
            Mode::LinkPalette => crate::i18n::t("palette.choose_how_to_use_the_palette"),
            Mode::Database => i18n::t("palette.placeholder.database"),
            Mode::Schema(SchemaPick::Activate) => i18n::t("palette.placeholder.schema_activate"),
            Mode::Schema(SchemaPick::Export) => i18n::t("palette.placeholder.schema_export"),
            Mode::Columns => i18n::t("palette.placeholder.columns"),
            Mode::RowLimit => i18n::t("palette.placeholder.row_limit"),
            Mode::Engine => i18n::t("palette.placeholder.engine"),
            Mode::K8s(K8sPicker::Context) => crate::i18n::t("palette.pick_a_kube_context"),
            Mode::K8s(K8sPicker::Namespace) => crate::i18n::t("palette.pick_a_namespace"),
            Mode::K8s(K8sPicker::Resource) => crate::i18n::t("palette.explore_resources_and_ports"),
            Mode::ImportProject => i18n::t("palette.placeholder.import_project"),
            Mode::References => i18n::t("palette.placeholder.references"),
            Mode::MoveToProject(_) | Mode::NestProject(_) => {
                i18n::t("palette.placeholder.move_to_project")
            }
            Mode::NameProject(None) | Mode::NameProjectIn(_) => {
                i18n::t("palette.placeholder.name_project")
            }
            Mode::NameProject(Some(_)) => i18n::t("palette.placeholder.rename_project"),
            Mode::Projects(ProjectVerb::Rename) => i18n::t("palette.placeholder.rename_a_project"),
            Mode::Projects(ProjectVerb::Delete) => i18n::t("palette.placeholder.delete_a_project"),
            Mode::DeleteQuery => i18n::t("palette.placeholder.delete_query"),
            Mode::Confirm(Target::Connection(_) | Target::Unavailable(_)) => {
                i18n::t("palette.placeholder.confirm_connection")
            }
            Mode::Confirm(Target::Project(_)) => i18n::t("palette.placeholder.confirm_project"),
        }
    }

    /// The one pill a picker shows in place of the scopes, naming its list.
    fn title(self) -> &'static str {
        match self {
            Mode::Search(scope) => scope.title(),
            Mode::Font(FontSlot::Chrome) => i18n::t("settings.font.chrome"),
            Mode::Font(FontSlot::Editor) => i18n::t("settings.font.editor"),
            Mode::Font(FontSlot::Grid) => i18n::t("settings.font.grid"),
            Mode::Theme(None) => i18n::t("settings.group.theme"),
            Mode::Theme(Some(side)) => side.theme_label(),
            Mode::Language => i18n::t("settings.group.language"),
            Mode::ImportTheme(..) => crate::i18n::t("palette.import_theme"),
            Mode::NameTheme(_) => crate::i18n::t("palette.rename_theme"),
            Mode::LinkPalette => crate::i18n::t("palette.link_palette_file"),
            Mode::Database => crate::i18n::t("palette.databases"),
            Mode::Schema(_) => crate::i18n::t("palette.schemas"),
            Mode::Columns => crate::i18n::t("palette.columns"),
            Mode::RowLimit => crate::i18n::t("settings.row.row_limit.title"),
            Mode::Engine => crate::i18n::t("palette.engines"),
            Mode::K8s(K8sPicker::Context) => crate::i18n::t("palette.kube_contexts"),
            Mode::K8s(K8sPicker::Namespace) => crate::i18n::t("palette.namespaces"),
            Mode::K8s(K8sPicker::Resource) => crate::i18n::t("palette.kubernetes_resources"),
            Mode::ImportProject => crate::i18n::t("form.project"),
            Mode::References => crate::i18n::t("palette.referenced_by"),
            Mode::DeleteQuery => crate::i18n::t("palette.delete_query"),
            Mode::MoveToProject(_) | Mode::NestProject(_) => {
                crate::i18n::t("palette.move_to_project")
            }
            Mode::NameProject(None) | Mode::NameProjectIn(_) => {
                crate::i18n::t("welcome.new_project")
            }
            Mode::NameProject(Some(_)) | Mode::Projects(ProjectVerb::Rename) => {
                crate::i18n::t("palette.rename_project")
            }
            Mode::Projects(ProjectVerb::Delete) | Mode::Confirm(Target::Project(_)) => {
                crate::i18n::t("palette.delete_project")
            }
            Mode::Confirm(Target::Connection(_) | Target::Unavailable(_)) => {
                crate::i18n::t("palette.remove_connection")
            }
        }
    }

    /// What `enter` does to the row, for the footer.
    fn verb(self) -> &'static str {
        match self {
            Mode::Search(Scope::Commands) => i18n::t("palette.verb.run"),
            Mode::Search(Scope::Connections) => i18n::t("palette.verb.switch"),
            Mode::Search(_) | Mode::Columns | Mode::References => i18n::t("palette.verb.open"),
            Mode::MoveToProject(_) | Mode::NestProject(_) => i18n::t("palette.verb.move"),
            Mode::NameProject(None) | Mode::NameProjectIn(_) => i18n::t("palette.verb.create"),
            Mode::NameProject(Some(_)) | Mode::NameTheme(_) => i18n::t("palette.verb.rename"),
            Mode::Confirm(Target::Connection(_) | Target::Unavailable(_)) => {
                i18n::t("palette.verb.remove")
            }
            Mode::Confirm(Target::Project(_)) | Mode::DeleteQuery => i18n::t("palette.verb.delete"),
            _ => i18n::t("palette.verb.select"),
        }
    }

    /// Modes that rename, move, or remove projects or connections and cannot
    /// run while an import is asking where its connections go.
    pub(crate) fn blocked_by_import(self) -> bool {
        matches!(
            self,
            Mode::NameProject(_)
                | Mode::NameProjectIn(_)
                | Mode::Projects(_)
                | Mode::MoveToProject(_)
                | Mode::NestProject(_)
                | Mode::Confirm(_)
        )
    }
}

/// What a row does when it is confirmed.
///
/// Every variant names something the workspace already does for a button or a
/// keystroke: the palette is another way to reach them, not a second
/// implementation of them.
#[derive(Clone)]
pub enum Command {
    OpenObject(ExplorerTarget),
    /// A schema's ER diagram, by name, showing the neighbourhood of `centre`
    /// where one is named. The schema is `database`'s, the connection's own
    /// where none is named.
    ShowDiagram {
        database: Option<String>,
        schema: String,
        centre: Option<String>,
    },
    OpenQuery(String),
    /// A file of the connection's Files group, by its path.
    OpenFile(std::path::PathBuf),
    /// Pick a folder and move every saved query into it.
    MoveSavedQueries,
    SetTarget(crate::db::Target),
    SetK8s(K8sChoice),
    OpenScratch,
    NewQuery,
    ServerReport {
        profile: String,
        generation: u64,
        report: crate::db::ServerReport,
    },
    RunQuery,
    /// Ask how the statement would run. Both modes are offered as their own
    /// row: which one is which is the whole decision, and a palette that made
    /// the user guess would be hiding the one that writes.
    ExplainQuery(ExplainMode),
    /// Open a dashboard on the rows in front, to lay out by hand or by script.
    NewDashboard,
    SavedDashboards,
    /// Rewrite the buffer as formatted SQL.
    FormatQuery,
    /// Flip the results pane between the rows and the plan.
    ShowPlan(bool),
    SaveQuery,
    SaveQueryAs,
    /// Put the palette back up over the saved queries, to delete one.
    PickQueryToDelete,
    /// Ask before deleting this saved query, in the dialog the sidebar's
    /// Delete raises.
    DeleteQuery(String),
    /// Narrow the palette to the History scope. The one command that keeps the
    /// palette up rather than doing something behind it.
    QueryHistory,
    /// Put a statement that has already been run back in the buffer.
    RecallStatement(SharedString),
    ShowStructure(bool),
    ToggleKeyTree(bool),
    RefreshRelation(u64),
    /// Run the relation's `COUNT(*)` under its filter: the status bar's Count.
    CountRows(u64),
    NextPage,
    PreviousPage,
    /// Put the cursor in the preview's filter, adding the bar to type into when
    /// there is none. The palette does not type the filter; it gets the user to
    /// the place they would have clicked.
    FilterRows,
    ClearFilter,
    /// Open the "Insert" form over the preview. Insertion needs no primary
    /// key, so this is offered where the grid refuses to edit.
    NewRow,
    ImportRows,
    ImportRowsFromClipboard,
    CloseObject(u64),
    CloseAllTabs,
    /// Stage a `NULL`, the empty string or `DEFAULT` on the active cell. The
    /// rows are how the gestures stop being folklore; the cell menu dispatches
    /// the same actions.
    SetNull,
    SetEmpty,
    SetDefault,
    RevertCell,
    /// Generate the one-row `DELETE` and show it for confirmation. Offered only
    /// where the grid can name the row by its primary key (spec §5).
    DeleteRow,
    ApplyEdits,
    DiscardEdits,
    NextEdit,
    PreviousEdit,
    /// Write the result in front to a file, in the format its tab has selected.
    ExportResults,
    /// Select the format the tab in front writes its result in.
    SetExportFormat(ExportFormat),
    /// Open the dialog over how every CSV and TSV file is written.
    CsvExportOptions,
    /// Write the diagram in front to a file, as its toolbar's Export menu does.
    ExportDiagram(DiagramFile),
    CopyDiagramMermaid,
    /// Stop the export of every row this connection is running.
    CancelExport,
    CopyRow,
    /// The result in front on the clipboard: in the tab's selected format, or
    /// in the one named, which is what the `copy_results` binding fixes.
    CopyResults(Option<ExportFormat>),
    SwitchProfile(usize),
    /// Narrow the palette to the Connections scope.
    SwitchConnection,
    /// Close the connection in front and go to the welcome surface.
    Disconnect,
    ShowSsmCleanup,
    /// Fold or unfold a project's connections in the Connections scope. The
    /// one row the palette stays up for, since it changes only the list.
    ToggleProject(usize),
    /// A project's sidebar: its own choice, or with `None` the global setting.
    SetProjectViewMode(usize, Option<ViewMode>),
    /// A project's listing scope: its own choice, or with `None` the global
    /// setting.
    SetProjectListing(usize, Option<ListingScope>),
    EditConnection(usize),
    DuplicateConnection(usize),
    /// Open the dialog that makes this connection visible to agents. Changes
    /// nothing itself: the dialog's own button does.
    ShowToAgents(usize),
    /// Hide this connection from agents, at once and with no dialog.
    HideFromAgents(usize),
    /// Open the socket agents reach DBDelve on, and keep access on across
    /// launches.
    TurnOnAgentAccess,
    /// The kill switch: answer every waiting call `rejected`, close every
    /// agent connection, and turn access off across launches.
    DisconnectAgents,
    /// Copy the `claude mcp add` line that registers this DBDelve with Claude
    /// Code. Runs nothing: the user pastes it.
    CopyAgentRegistration,
    /// Put the palette back up over the projects this connection can join.
    ChooseProject(usize),
    /// `None` is No project.
    MoveToProject(usize, Option<String>),
    /// Put the palette back up over the projects this one can be nested in.
    ChooseParentProject(usize),
    /// Put the palette back up over the one row that does it.
    Confirm(Target),
    RemoveConnection(usize),
    /// By index into the profiles this build cannot open.
    RemoveUnavailable(usize),
    NextProfile,
    PreviousProfile,
    NewConnection,
    /// A new connection that joins this project, or none.
    NewConnectionIn(Option<String>),
    NewProject,
    /// Put the palette back up over the projects, to rename or delete one.
    PickProject(ProjectVerb),
    /// Put the palette back up to take a project's name.
    NameProject(Option<usize>),
    /// The same for a new project nested in this one.
    NameProjectIn(usize),
    CreateProject(String),
    /// From the first name to the second.
    RenameProject(String, String),
    DeleteProject(String),
    ImportConnections(Source),
    /// A nightly's Import from DBDelve.
    ImportFromStable,
    RefreshConnection,
    Reconnect,
    /// Put the palette back up over the theme list.
    SelectTheme,
    /// For the side a light or dark theme list was opened for, if any.
    SetTheme(Option<Appearance>, Box<Theme>),
    MatchSystemColors,
    /// Put the palette back up over the display language list.
    SelectLanguage,
    SetLanguage(Language),
    /// Put the palette back up over the themes an app has, to import one.
    BrowseThemes(user::Source, Option<Appearance>),
    /// By index into [`user::Source::found`], which stands for the process.
    ImportTheme(user::Source, usize, Option<Appearance>),
    NameTheme(user::ThemeFile),
    RenameTheme(user::ThemeFile, String),
    LinkPalette,
    AddTheme(user::Add),
    OpenThemesFolder,
    RemoveTheme(user::ThemeFile),
    /// Fetch the server's databases and put the palette back up over them.
    SelectDatabase,
    /// Open the filter picker over the front connection's databases.
    FilterDatabases,
    /// Open the filter picker over the tables of the schema the front
    /// connection is in.
    FilterTables,
    SetDatabase(String),
    /// Put the palette back up over the catalog's schemas.
    SelectSchema,
    SetSchema(String),
    /// Put the palette back up over the catalog's schemas, to export one.
    PickSchemaToExport,
    DatabaseTool(crate::workspace::DatabaseTool),
    /// The schema, and the database the list was of where the connections
    /// tree names one, so a switch that landed meanwhile is refused.
    ExportSchema(Option<String>, String),
    /// Put the palette back up over the font list for this slot.
    PickFont(FontSlot),
    SetFont(FontSlot, String),
    ToggleSidebar,
    ToggleAgentPanel,
    FocusSidebar,
    CollapseAllSchemas,
    ExpandAllSchemas,
    ToggleResultsFocus,
    ToggleResults,
    ToggleSplit,
    SplitRight,
    SplitLeft,
    SplitUp,
    SplitDown,
    FocusPane(crate::tab_drag::Side),
    HidePane,
    ToggleRowPanel,
    ToggleRowEdit,
    /// Show the result in front as the view the row names, even if a chord
    /// flipped it while the palette was up.
    ShowResults(ResultView),
    ResetEditorZoom,
    OpenSettings,
    /// Pick data files to open in DuckDB.
    OpenDataFiles,
    /// Pick SQL files to open in new query tabs on the connection in front.
    OpenSqlFiles,
    /// Put the palette up over the columns of the grid in front.
    GoToColumn,
    /// Scroll the grid in front to this column, by index into its columns.
    RevealColumn(usize),
    /// Stop what the tab in front is running, or counting.
    CancelQuery,
    CycleMode,
    SetMode(sql::Mode),
    ResetConfirmations,
    OpenLogsFolder,
    CopyDiagnostics,
    CheckForUpdates,
    About,
    /// The cell menu's column verbs, on the active cell's column.
    HideColumn,
    TogglePinColumn,
    ShowAllColumns,
    /// A click on the active cell's header.
    SortActiveColumn,
    /// The status bar's Client (`true`) or Server.
    SetViewSorting(bool),
    /// The status bar's Classic, Draft or Row, on the table in front.
    SetEditMode(crate::session::EditMode),
    /// The explorer menu's Copy DDL, for the relation in front.
    CopyDdl,
    /// The explorer menu's other copies: put this on the clipboard, and
    /// nothing else.
    CopyText(String),
    /// What the sidebar's menu offers on the node the row was built for: one
    /// of [`crate::sidebar::node_actions`], acting on that node and not on
    /// whatever is selected when it is confirmed.
    NodeAction(SelectedNode, NodeAction),
    /// What the connections tree's menu offers on several selected rows, one
    /// of [`crate::sidebar::selection_actions`], acting on the rows selected
    /// when it is confirmed.
    SelectionAction(SelectionAction),
    CopyRows(FixedCopy),
    FollowForeignKey,
    PreviewForeignKey,
    /// Add a filter bar and put the cursor in it.
    AddFilter,
    ToggleNextJoin,
    /// Put the palette back up over the relations that reference the key in
    /// the active cell, once they have been asked whether they hold a row.
    ShowReferences,
    /// By index into the `referenced_by` of the key it was listed for.
    OpenReference(Box<ReferenceSource>, usize),
    /// `None` is No project.
    SetImportProject(Option<String>),
    /// Put the palette back up over the row limits.
    PickRowLimit,
    SetRowLimit(Option<usize>),
    /// Put up the row limit's own field, as the menu's Custom… does.
    CustomRowLimit,
    MoveTabLeft,
    MoveTabRight,
    NextResult,
    PreviousResult,
    ToggleMessages,
    CopyPlan,
    ShowStructureSection(Section),
    /// Open the release page, as the update pill's link does.
    DownloadUpdate(String),
    /// Update and restart, as the update pill's dropdown does.
    InstallUpdate,
    /// Relaunch into an install another DBDelve has already updated, as the
    /// pill's Restart DBDelve does.
    RestartIntoUpdate(std::path::PathBuf),
}

pub(crate) struct Item {
    /// What the matcher scores, and what the row reads as. One string for both,
    /// so nothing can be found by text that is not on screen.
    pub(crate) label: SharedString,
    /// What else the matcher scores, each on its own, for a row also found by
    /// what is drawn beside it: a connection by its host, which its detail
    /// shows. Built once per open.
    also: Vec<String>,
    /// Muted and monospaced, after the label and any agent marker: where a
    /// connection points. The first part of the row to give way when it runs out.
    detail: Option<SharedString>,
    /// Muted, at the far end: what kind of object this is, or which row is the
    /// one in force.
    hint: SharedString,
    /// Selection is independent of the display hint, which can also be user data.
    selected: bool,
    /// The chord the action holds, drawn as a keycap per key.
    keys: Option<String>,
    icon: &'static str,
    tint: Option<ConnectionColor>,
    /// The profile, by index, whose state the row draws as the dot the status
    /// bar draws for it. Read as the row is drawn, so a connection that comes
    /// up while the palette is open says so.
    status: Option<usize>,
    /// A statement, drawn in the editor's face.
    mono: bool,
    /// A label drawn muted: a connection this build cannot open.
    muted: bool,
    /// A connection an agent may reach, marked after its name.
    agent_visible: bool,
    scope: Scope,
    /// Listed under All as well as in its own scope.
    in_all: bool,
    /// The header the row sits under.
    group: Group,
    /// How far in the Connections tree draws it: a project by how many it is
    /// nested in, what it holds one further.
    depth: usize,
    /// What History filters and sorts a row by.
    ran: Ran,
    /// Stable `(is_routine, schema, name)` identity for catalog objects, so
    /// colliding qualified labels (e.g. `a` + `b.c` vs `a.b` + `c`) stay distinct
    /// across catalog reloads without relying on catalog indices.
    object_identity: Option<(bool, String, String)>,
    command: Command,
}

/// How a run ended, for History's filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Succeeded,
    Failed,
    Cancelled,
}

/// What History knows of a row's last run. All `None` for a statement from
/// before runs were timed, and for one whose answer never came back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ran {
    outcome: Option<Outcome>,
    ms: Option<u64>,
    rows: Option<u64>,
}

impl Ran {
    fn of(entry: &HistoryEntry) -> Self {
        let outcome = if entry.error.is_some() {
            Some(Outcome::Failed)
        } else if entry.cancelled {
            Some(Outcome::Cancelled)
        } else {
            entry.ms.map(|_| Outcome::Succeeded)
        };
        Self {
            outcome,
            ms: entry.ms,
            rows: entry.rows,
        }
    }
}

/// Which runs History lists. A cancelled run is neither a success nor a
/// failure, so only All lists it, and so a run that never answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryStatus {
    #[default]
    All,
    Succeeded,
    Failed,
}

impl HistoryStatus {
    const ALL: [HistoryStatus; 3] = [
        HistoryStatus::All,
        HistoryStatus::Succeeded,
        HistoryStatus::Failed,
    ];

    fn title(self) -> &'static str {
        match self {
            HistoryStatus::All => crate::i18n::t("palette.scope.all"),
            HistoryStatus::Succeeded => crate::i18n::t("palette.succeeded"),
            HistoryStatus::Failed => crate::i18n::t("palette.failed"),
        }
    }

    fn admits(self, outcome: Option<Outcome>) -> bool {
        match self {
            HistoryStatus::All => true,
            HistoryStatus::Succeeded => outcome == Some(Outcome::Succeeded),
            HistoryStatus::Failed => outcome == Some(Outcome::Failed),
        }
    }
}

/// The order History lists its rows in. Newest is the order the list is
/// already in, by match while something is typed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryOrder {
    #[default]
    Newest,
    Slowest,
    MostRows,
}

impl HistoryOrder {
    const ALL: [HistoryOrder; 3] = [
        HistoryOrder::Newest,
        HistoryOrder::Slowest,
        HistoryOrder::MostRows,
    ];

    fn title(self) -> &'static str {
        match self {
            HistoryOrder::Newest => crate::i18n::t("palette.newest"),
            HistoryOrder::Slowest => crate::i18n::t("palette.slowest"),
            HistoryOrder::MostRows => crate::i18n::t("palette.most_rows"),
        }
    }

    fn key(self, ran: Ran) -> Option<u64> {
        match self {
            HistoryOrder::Newest => None,
            HistoryOrder::Slowest => ran.ms,
            HistoryOrder::MostRows => ran.rows,
        }
    }
}

/// The step after `current` in `all`, wrapping, for a chord that cycles.
fn next_of<T: Copy + PartialEq>(all: &[T], current: T) -> T {
    let at = all.iter().position(|each| *each == current).unwrap_or(0);
    all[(at + 1) % all.len()]
}

/// History's filter and order, as the palette holds them while it is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryView {
    pub status: HistoryStatus,
    pub order: HistoryOrder,
}

/// Which group a row is in. Told apart by what the group is, never by what its
/// header reads, so a project called "Manage" is not the Manage group.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Group {
    /// The list's one group, which needs no header of its own -- until another
    /// group stands beside it, when it is headed by its scope.
    Bare,
    /// A header the palette names itself.
    Named(&'static str),
    /// A project, by its index, under its name.
    Project(usize, SharedString),
}

impl Item {
    fn new(label: impl Into<SharedString>, icon: &'static str, command: Command) -> Self {
        Self {
            label: label.into(),
            also: Vec::new(),
            detail: None,
            hint: SharedString::default(),
            selected: false,
            keys: None,
            icon,
            tint: None,
            status: None,
            mono: false,
            muted: false,
            agent_visible: false,
            scope: Scope::Commands,
            in_all: true,
            group: Group::Bare,
            depth: 0,
            ran: Ran::default(),
            object_identity: None,
            command,
        }
    }

    fn object_identity(mut self, routine: bool, schema: &str, name: &str) -> Self {
        self.object_identity = Some((routine, schema.to_string(), name.to_string()));
        self
    }

    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn current(self, selected: bool) -> Self {
        let item = self.selected(selected);
        if selected {
            item.hint(i18n::t("palette.language.current"))
        } else {
            item
        }
    }

    fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = hint.into();
        self
    }

    fn keys(mut self, keys: Option<String>) -> Self {
        self.keys = keys;
        self
    }

    fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn tint(mut self, tint: Option<ConnectionColor>) -> Self {
        self.tint = tint;
        self
    }

    fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    fn muted(mut self) -> Self {
        self.muted = true;
        self
    }

    fn depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    /// Whether a project's row is among the `collapsed`, which are by whole
    /// name: what it is labelled can be another project's label too.
    fn is_folded(&self, collapsed: &HashSet<String>) -> bool {
        matches!(&self.group, Group::Project(_, name) if collapsed.contains(name.as_str()))
    }

    fn scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    fn group(mut self, group: Group) -> Self {
        self.group = group;
        self
    }

    fn also(mut self, also: Vec<String>) -> Self {
        self.also = also;
        self
    }

    fn status(mut self, profile: usize) -> Self {
        self.status = Some(profile);
        self
    }

    fn agent_visible(self, visible: bool) -> Self {
        Self {
            agent_visible: visible,
            ..self
        }
    }

    fn beyond_all(mut self) -> Self {
        self.in_all = false;
        self
    }

    fn ran(mut self, ran: Ran) -> Self {
        self.ran = ran;
        self
    }
}

/// One line of the list: a group's header, or a row by its index into the
/// palette's items.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Header(SharedString),
    Item(usize),
}

/// The list's rows, and the one to select as it opens.
struct Arranged {
    rows: Vec<Row>,
    lead: Option<usize>,
}

/// The rows to draw for `query` over `items`, in order.
///
/// Rows are ranked by the matcher, then gathered under their groups, and the
/// groups are ordered by their best row: the first row is always the best
/// match, and a group's rows stay together beneath it. Under All a group is a
/// scope, cut to its best few. With nothing typed, the rows confirmed most
/// recently lead under Recent, and are not repeated further down -- except
/// where the list is already in an order of its own: History is newest first,
/// and Connections is a tree of projects ([`tree`]).
///
/// A row is scored on its label and on each of its other texts apart, the
/// best of them counting, so a match never runs from one into the next.
///
/// History alone keeps to `history`'s filter, and its order other than Newest
/// puts the rows that match in that order, those without the measure last
/// and in the order they would otherwise have had.
fn arrange(
    items: &[Item],
    scope: Option<Scope>,
    query: &Query,
    fuzzy: &mut Fuzzy,
    recents: &[(Scope, String)],
    collapsed: &HashSet<String>,
    history: HistoryView,
) -> Arranged {
    if scope == Some(Scope::Connections) {
        return tree(items, query, fuzzy, collapsed);
    }
    let mut ranked = fuzzy.rank(
        query,
        items.iter().enumerate().filter(|(_, item)| match scope {
            None | Some(Scope::All) => item.in_all,
            Some(Scope::History) => {
                item.scope == Scope::History && history.status.admits(item.ran.outcome)
            }
            Some(scope) => item.scope == scope,
        }),
        |(_, item)| &item.label,
        |(_, item)| &item.also,
    );
    if scope == Some(Scope::History) && history.order != HistoryOrder::Newest {
        ranked.sort_by_key(|((_, item), _)| match history.order.key(item.ran) {
            Some(key) => (false, std::cmp::Reverse(key)),
            None => (true, std::cmp::Reverse(0)),
        });
    }

    let recent: Vec<usize> = if query.is_empty()
        && matches!(scope, Some(Scope::All | Scope::Commands | Scope::Objects))
    {
        recents
            .iter()
            .filter_map(|(scope, label)| {
                ranked
                    .iter()
                    .map(|((index, _), _)| *index)
                    .find(|&index| items[index].scope == *scope && items[index].label == *label)
            })
            .take(RECENT_ROWS)
            .collect()
    } else {
        Vec::new()
    };

    let mut groups: Vec<(Group, Vec<usize>)> = Vec::new();
    if !recent.is_empty() {
        groups.push((Group::Named(RECENT_GROUP), recent.clone()));
    }
    for ((index, item), _) in ranked {
        if recent.contains(&index) {
            continue;
        }
        let group = match scope {
            Some(Scope::All) => Group::Named(item.scope.title()),
            _ => item.group.clone(),
        };
        match groups.iter_mut().find(|(key, _)| *key == group) {
            Some((_, members)) => members.push(index),
            None => groups.push((group, vec![index])),
        }
    }

    // Rows with no header under another group's would read as that group's.
    let alone = groups.len() == 1;
    let mut rows = Vec::new();
    for (group, mut members) in groups {
        if scope == Some(Scope::All) {
            members.truncate(ALL_SCOPE_GROUP_ROWS);
        }
        let header = match group {
            Group::Bare if alone => None,
            Group::Bare => scope.map(|scope| scope.title().into()),
            Group::Named(name) => Some(group_title(name).into()),
            Group::Project(_, name) => Some(name),
        };
        rows.extend(header.map(Row::Header));
        rows.extend(members.into_iter().map(Row::Item));
    }
    let lead = first_item(&rows);
    Arranged { rows, lead }
}

/// Where a row of the Connections scope stands in its tree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Branch {
    /// Disconnect, above the tree whatever is typed.
    Front,
    /// A connection in no project.
    Loose,
    /// A project's own row, or a row beneath it.
    Project,
    Manage,
}

fn branch(item: &Item) -> Branch {
    if matches!(item.command, Command::Disconnect) {
        return Branch::Front;
    }
    match item.group {
        Group::Project(..) => Branch::Project,
        Group::Named(MANAGE) => Branch::Manage,
        _ => Branch::Loose,
    }
}

/// The Connections scope as a tree: the connections in no project, then each
/// project's own row with its connections beneath it, then the ways to add
/// one or a project, which stay at the bottom whatever is typed.
///
/// A project nested in another is drawn beneath it, after its connections.
///
/// With nothing typed, a folded project shows its row alone. With something
/// typed nothing is folded, so a match is never hidden: a connection that
/// matches comes with the row of every project it is in above it, and a
/// project that matches with everything it holds. The project holding the
/// best match comes first, and the loose connections go above the projects or
/// below them by the same rule. The best match is where the list opens, which
/// is not its first row when a project's row stands above it as context.
fn tree(items: &[Item], query: &Query, fuzzy: &mut Fuzzy, collapsed: &HashSet<String>) -> Arranged {
    let ranked: Vec<usize> = fuzzy
        .rank(
            query,
            items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.scope == Scope::Connections),
            |(_, item)| &item.label,
            |(_, item)| &item.also,
        )
        .into_iter()
        .map(|((index, _), _)| index)
        .collect();
    let mut rank: Vec<Option<usize>> = vec![None; items.len()];
    for (at, &index) in ranked.iter().enumerate() {
        rank[index] = Some(at);
    }
    let searching = !query.is_empty();
    let in_branch = |wanted: Branch| -> Vec<usize> {
        ranked
            .iter()
            .copied()
            .filter(|&index| branch(&items[index]) == wanted)
            .collect()
    };
    let front = in_branch(Branch::Front);
    let loose = in_branch(Branch::Loose);
    let manage = in_branch(Branch::Manage);

    // Each project no other holds, as its row and the rows beneath it, with
    // the rank of the best of them.
    let mut projects: Vec<(usize, Vec<usize>)> = Vec::new();
    for (head, item) in items.iter().enumerate() {
        if item.depth > 0 || !matches!(item.command, Command::ToggleProject(_)) {
            continue;
        }
        if searching {
            projects.extend(matched_project(items, head, &rank, false));
        } else {
            projects.push((head, open_project(items, head, collapsed)));
        }
    }
    projects.sort_by_key(|(best, _)| *best);

    let loose_header = loose.first().and_then(|&index| match items[index].group {
        Group::Named(name) => Some(SharedString::from(group_title(name))),
        _ if !projects.is_empty() || !manage.is_empty() => Some(Scope::Connections.title().into()),
        _ => None,
    });
    let loose_rows = loose_header
        .map(Row::Header)
        .into_iter()
        .chain(loose.iter().map(|&index| Row::Item(index)));
    let project_rows = (!projects.is_empty())
        .then(|| Row::Header(group_title(PROJECTS).into()))
        .into_iter()
        .chain(
            projects
                .iter()
                .flat_map(|(_, rows)| rows.iter().map(|&index| Row::Item(index))),
        );
    let loose_first = match (loose.first(), projects.first()) {
        (Some(&index), Some((best, _))) => !searching || rank[index] < Some(*best),
        _ => true,
    };
    let mut rows: Vec<Row> = front.iter().map(|&index| Row::Item(index)).collect();
    if loose_first {
        rows.extend(loose_rows.chain(project_rows));
    } else {
        rows.extend(project_rows.chain(loose_rows));
    }
    if !manage.is_empty() {
        rows.push(Row::Header(group_title(MANAGE).into()));
        rows.extend(manage.into_iter().map(Row::Item));
    }
    // Never on Disconnect while anything else is listed: its label holds the
    // name of the connection in front, so typing that name could open on it,
    // and an `enter` would close the connection instead of keeping it.
    let best = ranked
        .iter()
        .find(|&&index| branch(&items[index]) != Branch::Front)
        .or(ranked.first());
    let lead = match best {
        Some(&best) if searching => rows.iter().position(|row| *row == Row::Item(best)),
        _ => rows
            .iter()
            .position(|row| matches!(row, Row::Item(index) if !front.contains(index)))
            .or_else(|| first_item(&rows)),
    };
    Arranged { rows, lead }
}

/// The rows a project's row at `head` has directly beneath it: its connections
/// and the projects nested in it. They follow it in `items`, further in than
/// it is, up to the next row that is not.
fn held_by(items: &[Item], head: usize) -> impl Iterator<Item = usize> {
    let depth = items[head].depth;
    (head + 1..items.len())
        .take_while(move |&index| items[index].depth > depth)
        .filter(move |&index| items[index].depth == depth + 1)
}

/// A project's row and what is beneath it with nothing typed: none of it where
/// the project is folded.
fn open_project(items: &[Item], head: usize, collapsed: &HashSet<String>) -> Vec<usize> {
    let mut rows = vec![head];
    if items[head].is_folded(collapsed) {
        return rows;
    }
    for index in held_by(items, head) {
        match items[index].command {
            Command::ToggleProject(_) => rows.extend(open_project(items, index, collapsed)),
            _ => rows.push(index),
        }
    }
    rows
}

/// A project's row and what is kept beneath it with something typed, with the
/// rank of the best match among them, or `None` where nothing matches. `whole`
/// is that a project it is nested in matched, which brings everything.
fn matched_project(
    items: &[Item],
    head: usize,
    rank: &[Option<usize>],
    whole: bool,
) -> Option<(usize, Vec<usize>)> {
    let whole = whole || rank[head].is_some();
    // Each connection as itself, and each nested project as its own rows.
    let mut held: Vec<(usize, Vec<usize>)> = held_by(items, head)
        .filter_map(|index| match items[index].command {
            Command::ToggleProject(_) => matched_project(items, index, rank, whole),
            _ if whole => Some((rank[index].unwrap_or(usize::MAX), vec![index])),
            _ => rank[index].map(|at| (at, vec![index])),
        })
        .collect();
    let best = held
        .iter()
        .map(|(best, _)| *best)
        .chain(rank[head])
        .min()
        .or(whole.then_some(usize::MAX))?;
    if !whole {
        // Connections stay above the projects beside them, as when nothing is
        // typed: below one, a row reads as something that project holds.
        held.sort_by_key(|(best, rows)| {
            let project = matches!(items[rows[0]].command, Command::ToggleProject(_));
            (project, *best)
        });
    }
    let rows = std::iter::once(head)
        .chain(held.into_iter().flat_map(|(_, rows)| rows))
        .collect();
    Some((best, rows))
}

/// The row `delta` rows on from `from`, skipping headers and wrapping: a list
/// this short is faster to reach the end of from the top than by holding a key.
fn step(rows: &[Row], from: Option<usize>, delta: isize) -> Option<usize> {
    // The keyboard usually needs only the next row, even in a catalog
    // with thousands of objects. Walk over headers, wrapping at either end.
    let from = from.filter(|&at| matches!(rows.get(at), Some(Row::Item(_))));
    if delta == 0 && from.is_some() {
        return from;
    }
    let pivot = from.map_or(0, |at| at + usize::from(delta > 0));
    let order = (pivot..rows.len())
        .chain(0..pivot)
        .filter(|&at| matches!(rows[at], Row::Item(_)));
    let skip = from.map_or(0, |_| delta.unsigned_abs() - 1);
    if delta < 0 {
        order.rev().cycle().nth(skip)
    } else {
        order.cycle().nth(skip)
    }
}

fn first_item(rows: &[Row]) -> Option<usize> {
    rows.iter().position(|row| matches!(row, Row::Item(_)))
}

/// Where the selection starts: on the list's lead, except over the one row
/// that removes something, which opens with nothing selected so that an
/// `enter` held down, or pressed once too often, to get there does not also
/// confirm it. `down` or a click selects it.
fn opening_selection(mode: Mode, lead: Option<usize>) -> Option<usize> {
    match mode {
        Mode::Confirm(_) => None,
        _ => lead,
    }
}

/// Whether a confirmed row leads the next palette under Recent. Never one
/// that removes or deletes, which would sit selected there an `enter` or two
/// from doing it again, nor Disconnect, which rolls back an open transaction.
/// Nor a connection: Recent lists one only under All and only from the
/// project in front, so most would push out rows it does show.
pub fn remembered(scope: Scope, command: &Command) -> bool {
    scope != Scope::Connections
        && !matches!(
            command,
            Command::Confirm(_)
                | Command::Disconnect
                | Command::PickProject(ProjectVerb::Delete)
                | Command::PickQueryToDelete
                | Command::DeleteQuery(_)
                | Command::RemoveConnection(_)
                | Command::RemoveUnavailable(_)
                | Command::DeleteProject(_)
                // A trust change is never one `enter` from a list the user
                // did not open for it.
                | Command::ShowToAgents(_)
                | Command::HideFromAgents(_)
                | Command::TurnOnAgentAccess
                | Command::DisconnectAgents
        )
}

/// Whether a row is left out while an import asks which project its
/// connections join: every connection's row, and whatever names, moves or
/// removes a project or a connection, which would change the answer under it
/// or take away the project it names.
pub fn waits_for_import(scope: Scope, command: &Command) -> bool {
    scope == Scope::Connections
        || matches!(
            command,
            Command::SwitchConnection
                | Command::SetProjectViewMode(..)
                | Command::SetProjectListing(..)
                | Command::ChooseProject(_)
                | Command::MoveToProject(..)
                | Command::ChooseParentProject(_)
                | Command::Confirm(_)
                | Command::RemoveConnection(_)
                | Command::RemoveUnavailable(_)
                | Command::NewConnectionIn(_)
                | Command::NewProject
                | Command::PickProject(_)
                | Command::NameProject(_)
                | Command::NameProjectIn(_)
                | Command::CreateProject(_)
                | Command::RenameProject(..)
                | Command::DeleteProject(_)
        )
}

/// What `left` or `right` does in the search field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arrow {
    /// Moves the caret, or collapses the selection, as it would in any field.
    Caret,
    /// Steps to the neighbouring scope, as `shift-tab` or `tab` would.
    Scope,
}

/// Only a bare caret at the edge the key points past switches scope, so
/// editing what is typed never jumps the list: an empty field is at both.
fn arrow(selection: Range<usize>, len: usize, delta: isize) -> Arrow {
    let edge = if delta < 0 { 0 } else { len };
    if selection.is_empty() && selection.start == edge {
        Arrow::Scope
    } else {
        Arrow::Caret
    }
}

/// What a stroke that opens the palette in some mode does to the one up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stroke {
    Close,
    /// Narrow to that scope, keeping what was typed.
    Rescope(Scope),
    /// Put up that list in its place.
    Replace,
}

/// The stroke the palette opened with closes it even after `tab` has moved
/// it on, as does the one for the scope it shows; the other search stroke
/// moves it to that stroke's scope, so the two are one keystroke apart.
fn stroke(opened: Mode, showing: Mode, mode: Mode) -> Stroke {
    match (showing, mode) {
        _ if mode == opened || mode == showing => Stroke::Close,
        (Mode::Search(_), Mode::Search(scope)) => Stroke::Rescope(scope),
        _ => Stroke::Replace,
    }
}

pub enum PaletteEvent {
    /// A row was confirmed. The label goes with it so the workspace can lead
    /// the next palette with it under Recent.
    Confirm {
        command: Command,
        scope: Scope,
        label: String,
    },
    /// A row's secondary action was asked for. Not a confirmation, so it
    /// leads nothing under Recent.
    Act {
        command: Command,
        scope: Scope,
    },
    Back,
    Dismiss,
}

/// Renaming must allow the current name through the duplicate check.
struct Naming {
    renaming: Option<String>,
    taken: Vec<String>,
    /// Why what is typed cannot be the name, drawn where the row would be.
    refusal: Option<String>,
}

struct RowLabel {
    text: SharedString,
    ranges: Vec<Range<usize>>,
}

const HISTORY_CAP: usize = 32;

#[derive(PartialEq)]
enum SelectionKey {
    Profile(usize),
    Project(usize),
    Unavailable(usize),
    File(std::path::PathBuf),
    Object {
        routine: bool,
        schema: String,
        name: String,
    },
    Action(Scope, std::mem::Discriminant<Command>),
}

impl Item {
    fn selection_key(&self) -> SelectionKey {
        if let Some((routine, schema, name)) = &self.object_identity {
            return SelectionKey::Object {
                routine: *routine,
                schema: schema.clone(),
                name: name.clone(),
            };
        }
        match &self.command {
            Command::SwitchProfile(index) => SelectionKey::Profile(*index),
            Command::ToggleProject(index) => SelectionKey::Project(*index),
            Command::Confirm(Target::Unavailable(at)) => SelectionKey::Unavailable(*at),
            Command::OpenFile(path) => SelectionKey::File(path.clone()),
            _ => SelectionKey::Action(self.scope, std::mem::discriminant(&self.command)),
        }
    }
}

struct PaletteOrigin {
    active: Option<usize>,
    profiles: Vec<String>,
    projects: Vec<String>,
    unavailable: Vec<String>,
}

struct ScopeVisit {
    scope: Scope,
    text: SharedString,
    selected: Option<(SelectionKey, SharedString)>,
}

pub struct Palette {
    pub(crate) parent: Option<Entity<Palette>>,
    visits: Vec<ScopeVisit>,
    mode: Mode,
    items: Vec<Item>,
    rows: Vec<Row>,
    /// Each row's height, for the virtual list, rebuilt with `rows`.
    sizes: Rc<Vec<gpui::Size<Pixels>>>,
    /// Into `rows`, never a header.
    selected: Option<usize>,
    query: Query,
    fuzzy: Fuzzy,
    /// Only the visible rows, keyed by position until the next rebuild.
    labels: HashMap<usize, Rc<RowLabel>>,
    recents: Vec<(Scope, String)>,
    /// The projects the Connections scope shows folded, by name, as the
    /// workspace keeps them.
    collapsed: HashSet<String>,
    /// The chords drawn in the footer and the field, read from the keymap so a
    /// rebind shows up here too: previous row, next row, scope left, scope
    /// right, close, row actions, History's filter, History's order.
    hint_chords: [Option<String>; 8],
    /// History's filter and order. Not kept past the palette: a filter left
    /// on from last time would hide runs from someone who forgot setting it.
    history: HistoryView,
    naming: Option<Naming>,
    pub(crate) rename_file: Option<user::ThemeFile>,
    row_menu: Option<(usize, Entity<PopupMenu>, Subscription)>,
    /// The mode the palette opened in, for [`stroke`].
    opened: Mode,
    /// Where each connection row reads its state from as it is drawn.
    workspace: WeakEntity<Workspace>,
    // Every mode can be retained as a parent while a child picker is open, and
    // index-addressed modes go stale if the active profile, profile list,
    // project list, or unavailable list changes underneath them.
    origin: PaletteOrigin,
    /// Whether the catalog was still on its way the last time it was read, so
    /// an empty Objects scope can say it is coming rather than that there is
    /// nothing.
    catalog_loading: bool,
    k8s_status: Option<(String, String)>,
    /// Whether an import was asking where its connections go as the palette
    /// opened, which leaves the Connections scope empty.
    import_pending: bool,
    input: Entity<InputState>,
    scroll: VirtualListScrollHandle,
    /// The theme in force when a theme list opened, for a filter that
    /// matches nothing, or a row that is not a theme, to fall back to.
    unpreviewed: Option<Theme>,
    system_colors_preview: Theme,
    /// Opacity per theme as of opening, so a previewed theme paints at its own.
    theme_opacity: HashMap<String, f32>,
    fallback_opacity: f32,
    _input_events: Subscription,
    _driver_changes: Option<Subscription>,
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Focusable for Palette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        // Workspace restores the modal's focus on every render. While its
        // menu is open, arrows and Escape belong to the menu.
        match &self.row_menu {
            Some((_, menu, _)) => menu.focus_handle(cx),
            None => self.input.focus_handle(cx),
        }
    }
}

impl Palette {
    pub fn new(
        mode: Mode,
        workspace: &Workspace,
        handle: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut items = match (mode, workspace.profile()) {
            (Mode::Theme(side), _) => theme_items(
                side,
                picked_theme(workspace, side, cx),
                workspace.matches_system_colors(),
            ),
            (Mode::Language, _) => language_items(workspace.settings.language),
            (Mode::ImportTheme(source, side), _) => import_items(source, side),
            (Mode::NameTheme(_), _) => Vec::new(),
            (Mode::LinkPalette, _) => vec![
                Item::new(
                    crate::i18n::t("palette.full_palette"),
                    icon::THEME,
                    Command::AddTheme(user::Add::Full),
                )
                .hint(crate::i18n::t("palette.use_the_palette_colours")),
                Item::new(
                    crate::i18n::t("palette.glass_accent"),
                    icon::THEME,
                    Command::AddTheme(user::Add::Glass),
                )
                .hint(crate::i18n::t("palette.keep_glass_surfaces")),
            ],
            (Mode::MoveToProject(index), _) => workspace
                .profiles
                .get(index)
                .map(|profile| move_items(index, &profile.id, &workspace.projects))
                .unwrap_or_default(),
            (Mode::NestProject(at), _) => nest_items(at, &workspace.projects),
            (Mode::Projects(verb), _) => project_items(verb, &workspace.projects),
            (Mode::DeleteQuery, Some(profile)) => delete_query_items(profile),
            (Mode::Confirm(target), _) => confirm_items(workspace, target),
            (Mode::NameProject(_) | Mode::NameProjectIn(_), _) => Vec::new(),
            (Mode::Search(_), Some(profile)) => search_items(workspace, profile, cx),
            (Mode::Font(slot), _) => font_items(slot, cx),
            (Mode::Database, Some(profile)) => database_items(profile),
            (Mode::Schema(pick), Some(profile)) => schema_items(profile, pick),
            (Mode::Columns, Some(profile)) => column_items(profile, cx),
            (Mode::RowLimit, Some(profile)) => row_limit_items(&profile.session),
            (Mode::Search(_), None) => welcome_items(workspace),
            (Mode::Engine, _) => engine_items(workspace),
            (Mode::K8s(picker), _) => k8s_items(picker, workspace, cx),
            (Mode::ImportProject, _) => import_project_items(workspace),
            (Mode::References, _) => reference_items(workspace),
            (_, None) => Vec::new(),
        };
        let import_pending = workspace.pending_import.is_some();
        if import_pending {
            items.retain(|item| !waits_for_import(item.scope, &item.command));
        }
        let naming = match mode {
            Mode::NameTheme(name) => Some(Naming {
                renaming: Some(name.to_string()),
                taken: Theme::all()
                    .into_iter()
                    .map(|t| t.name.to_string())
                    .collect(),
                refusal: None,
            }),
            Mode::NameProject(_) | Mode::NameProjectIn(_) => Some(Naming {
                renaming: match mode {
                    Mode::NameProject(Some(at)) => workspace.projects.get(at),
                    _ => None,
                }
                .map(|project| project.name.clone()),
                taken: workspace
                    .projects
                    .iter()
                    .map(|project| project.name.clone())
                    .collect(),
                refusal: None,
            }),
            _ => None,
        };
        let prefill = match mode {
            Mode::NameProjectIn(at) => workspace
                .projects
                .get(at)
                .map(|project| format!("{}/", project.name)),
            _ => naming.as_ref().and_then(|naming| naming.renaming.clone()),
        }
        .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(mode.placeholder());
            input.set_value(prefill, window, cx);
            input
        });
        let input_events = cx.subscribe_in(&input, window, Self::on_input_event);
        // Driver progress and completion change the trailing action only.
        // Keep the current filter, selection and scroll position intact.
        let driver_changes = (mode == Mode::Engine)
            .then(|| handle.upgrade())
            .flatten()
            .map(|workspace| cx.observe(&workspace, |_, _, cx| cx.notify()));
        let mut palette = Self {
            parent: None,
            visits: Vec::new(),
            mode,
            items,
            rows: Vec::new(),
            sizes: Rc::default(),
            selected: None,
            query: Query::new(""),
            fuzzy: Fuzzy::new(),
            labels: HashMap::new(),
            recents: workspace.palette_recents.clone(),
            collapsed: workspace.collapsed_projects.clone(),
            hint_chords: [
                "palette_previous",
                "palette_next",
                "palette_scope_left",
                "palette_scope_right",
                "show_editor",
                "palette_row_actions",
                "palette_history_filter",
                "palette_history_sort",
            ]
            .map(|id| chord_for(id, &workspace.settings.custom_keybindings)),
            history: HistoryView::default(),
            naming,
            rename_file: None,
            row_menu: None,
            opened: mode,
            workspace: handle,
            origin: PaletteOrigin {
                active: workspace.active,
                profiles: workspace.profiles.iter().map(|p| p.id.clone()).collect(),
                projects: workspace.projects.iter().map(|p| p.name.clone()).collect(),
                unavailable: workspace.unavailable.iter().map(|p| p.id.clone()).collect(),
            },
            catalog_loading: workspace
                .profile()
                .is_some_and(|profile| matches!(profile.catalog, CatalogState::Loading)),
            k8s_status: k8s_status_for(mode, workspace, cx),
            import_pending,
            input,
            scroll: VirtualListScrollHandle::new(),
            unpreviewed: matches!(mode, Mode::Theme(_) | Mode::ImportTheme(..)).then(|| *theme(cx)),
            system_colors_preview: workspace.system_colors_preview(*theme(cx)),
            theme_opacity: workspace.settings.theme_opacity.clone(),
            fallback_opacity: workspace.settings.opacity,
            _input_events: input_events,
            _driver_changes: driver_changes,
        };
        let typed = palette.input.read(cx).value();
        palette.name_row(&typed);
        palette.rearrange();
        palette.preview(window, cx);
        palette
    }

    /// The name field's one row for what is typed, or why there is none.
    fn name_row(&mut self, typed: &str) {
        if let Some(naming) = &mut self.naming {
            let (items, refusal) = match self.mode {
                Mode::NameTheme(_) => match &self.rename_file {
                    Some(file) => theme_name_items(file, typed.trim(), naming),
                    None => (Vec::new(), None),
                },
                _ => naming_items(typed, naming),
            };
            self.items = items;
            naming.refusal = refusal;
        }
    }

    pub(crate) fn can_resume(&self, workspace: &Workspace) -> bool {
        if workspace.pending_import.is_some() && self.mode.blocked_by_import() {
            return false;
        }
        self.origin.active == workspace.active
            && self
                .origin
                .profiles
                .iter()
                .eq(workspace.profiles.iter().map(|p| &p.id))
            && self
                .origin
                .projects
                .iter()
                .eq(workspace.projects.iter().map(|p| &p.name))
            && self
                .origin
                .unavailable
                .iter()
                .eq(workspace.unavailable.iter().map(|p| &p.id))
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn stroke(&self, mode: Mode) -> Stroke {
        stroke(self.opened, self.mode, mode)
    }

    /// Narrow to another scope, keeping what has been typed.
    pub fn set_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        let Mode::Search(current) = self.mode else {
            return;
        };
        if current == scope {
            return;
        }
        self.remember_scope(current, cx);
        self.show_scope(scope, window, cx);
    }

    fn remember_scope(&mut self, current: Scope, cx: &App) {
        // Holding an arrow at the edge of the field repeats scope changes.
        if self.visits.len() == HISTORY_CAP {
            self.visits.remove(0);
        }
        self.visits.push(ScopeVisit {
            scope: current,
            text: self.input.read(cx).value(),
            selected: self.selection_key(),
        });
    }

    pub(crate) fn opened_from(&mut self, parent: Entity<Palette>, cx: &mut Context<Self>) {
        // Commands like Query History open another search. Keep its history
        // and original opening mode without retaining a second copy of every
        // catalog and query row.
        if let (Mode::Search(_), Mode::Search(scope)) = (self.mode, parent.read(cx).mode) {
            let (opened, visits, history) = parent.update(cx, |previous, cx| {
                previous.remember_scope(scope, cx);
                (
                    previous.opened,
                    std::mem::take(&mut previous.visits),
                    previous.history,
                )
            });
            self.opened = opened;
            self.visits = visits;
            // The new search already built its rows with the default filter and sort.
            if history != self.history {
                self.set_history(history, cx);
            }
        } else {
            self.parent = Some(parent);
        }
    }

    fn show_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = Mode::Search(scope);
        self.input.update(cx, |input, cx| {
            input.set_placeholder(scope.placeholder(), window, cx)
        });
        self.rearrange();
        cx.notify();
    }

    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(visit) = self.visits.pop() {
            if self.input.read(cx).value() != visit.text {
                // set_value suppresses the Change event that normally rebuilds the query.
                self.query = Query::new(&visit.text);
                self.input
                    .update(cx, |input, cx| input.set_value(visit.text, window, cx));
            }
            self.show_scope(visit.scope, window, cx);
            self.restore_selection(visit.selected);
        } else if self.parent.is_some() {
            cx.emit(PaletteEvent::Back);
        }
    }

    pub fn k8s_changed(&mut self, workspace: &Workspace, cx: &mut Context<Self>) {
        let Mode::K8s(picker) = self.mode else {
            return;
        };
        let selected = self.selected.and_then(|row| match self.rows.get(row) {
            Some(&Row::Item(index)) => Some(self.items[index].label.clone()),
            _ => None,
        });
        self.items = k8s_items(picker, workspace, cx);
        self.k8s_status = k8s_status_for(self.mode, workspace, cx);
        self.rearrange();
        let index = match selected {
            Some(label) => {
                self.selected = None;
                self.items.iter().position(|item| item.label == label)
            }
            None => configured_k8s_item(workspace, picker, &self.items, cx),
        };
        if let Some(index) = index
            && let Some(row) = self.rows.iter().position(|row| *row == Row::Item(index))
        {
            self.selected = Some(row);
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    /// Put the selection on an item, by its index in the order it was built.
    pub fn select_item(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter().position(|row| *row == Row::Item(index)) {
            self.select(Some(row), true, window, cx);
        }
    }

    fn rearrange(&mut self) {
        let lead = self.rebuild();
        self.selected = opening_selection(self.mode, lead);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    /// The rows for what is typed, leaving the selection and the scroll to
    /// the caller. Returns the row the list would open on.
    fn rebuild(&mut self) -> Option<usize> {
        self.row_menu = None;
        // The name field is not a filter: what is typed is the name.
        let Arranged { rows, lead } = if self.naming.is_some() {
            let rows: Vec<Row> = (0..self.items.len()).map(Row::Item).collect();
            let lead = first_item(&rows);
            Arranged { rows, lead }
        } else {
            arrange(
                &self.items,
                self.mode.scope(),
                &self.query,
                &mut self.fuzzy,
                &self.recents,
                &self.collapsed,
                self.history,
            )
        };
        self.rows = rows;
        let header = px(layout::chrome(layout::PALETTE_HEADER_HEIGHT));
        let row = px(layout::chrome(layout::PALETTE_ROW_HEIGHT));
        self.sizes = Rc::new(
            self.rows
                .iter()
                .map(|line| match line {
                    Row::Header(_) => size(px(0.), header),
                    Row::Item(_) => size(px(0.), row),
                })
                .collect(),
        );
        self.labels.clear();
        lead
    }

    /// The projects folded away as the workspace now has them. The row
    /// selected stays selected and in view: it is the project's own row,
    /// which never folds away.
    pub fn set_collapsed(&mut self, collapsed: HashSet<String>, cx: &mut Context<Self>) {
        let selected = self.selected_item();
        self.collapsed = collapsed;
        let lead = self.rebuild();
        self.selected = selected
            .and_then(|index| self.rows.iter().position(|row| *row == Row::Item(index)))
            .or(lead);
        if let Some(row) = self.selected {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn selected_item(&self) -> Option<usize> {
        match self.rows.get(self.selected?) {
            Some(&Row::Item(index)) => Some(index),
            _ => None,
        }
    }

    /// The catalog's objects as they stand now, for a palette opened before
    /// they arrived. The row selected stays selected.
    pub fn catalog_changed(&mut self, profile: &Profile, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Search(_)) {
            return;
        }
        let selected = self.selection_key();
        self.items.retain(|item| item.scope != Scope::Objects);
        // Where `search_items` puts them: after the queries.
        let at = self
            .items
            .iter()
            .take_while(|item| item.scope == Scope::Queries)
            .count();
        self.items.splice(at..at, object_items(profile));
        self.catalog_loading = matches!(profile.catalog, CatalogState::Loading);
        self.rearrange();
        self.restore_selection(selected);
        cx.notify();
    }

    fn selection_key(&self) -> Option<(SelectionKey, SharedString)> {
        let item = &self.items[self.selected_item()?];
        Some((item.selection_key(), item.label.clone()))
    }

    fn restore_selection(&mut self, selected: Option<(SelectionKey, SharedString)>) {
        if let Some((key, label)) = selected
            && let Some(row) = self.rows.iter().position(|row| {
                matches!(row, Row::Item(index)
                    if self.items[*index].selection_key() == key && self.items[*index].label == label)
            })
        {
            self.selected = Some(row);
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    fn on_input_event(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let text = self.input.read(cx).value();
                self.query = Query::new(&text);
                self.name_row(&text);
                self.rearrange();
                self.preview(window, cx);
                cx.notify();
            }
            InputEvent::PressEnter { .. } => self.confirm(self.selected, cx),
            _ => {}
        }
    }

    fn select(
        &mut self,
        row: Option<usize>,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let upwards = matches!((self.selected, row), (Some(from), Some(to)) if to < from);
        self.selected = row;
        if let Some(row) = row.filter(|_| reveal) {
            // Going up, the first row of a group brings its header into view
            // with it. Going down, the row is what has to show: `Nearest` lines
            // the target up with the bottom edge, and a header there would
            // leave the row it heads just below it.
            let target = match row.checked_sub(1).map(|above| &self.rows[above]) {
                Some(Row::Header(_)) if upwards => row - 1,
                _ => row,
            };
            self.scroll.scroll_to_item(target, ScrollStrategy::Nearest);
        }
        self.preview(window, cx);
        cx.notify();
    }

    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let row = step(&self.rows, self.selected, delta);
        self.select(row, true, window, cx);
    }

    #[cfg(test)]
    pub fn labels(&self) -> Vec<&str> {
        self.items.iter().map(|item| item.label.as_str()).collect()
    }

    #[cfg(test)]
    pub fn selected_row(&self) -> Option<usize> {
        self.selected
    }

    #[cfg(test)]
    pub fn matched_labels(&self) -> Vec<&str> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                Row::Item(index) => Some(self.items[*index].label.as_str()),
                Row::Header(_) => None,
            })
            .collect()
    }

    /// Each row's label with the detail drawn beside it.
    #[cfg(test)]
    pub fn labels_with_details(&self) -> Vec<(&str, Option<&str>)> {
        self.items
            .iter()
            .map(|item| (item.label.as_str(), item.detail.as_deref()))
            .collect()
    }

    /// Each row's label with the hint drawn at its end, empty where it has none.
    #[cfg(test)]
    pub fn labels_with_hints(&self) -> Vec<(&str, &str)> {
        self.items
            .iter()
            .map(|item| (item.label.as_str(), item.hint.as_ref()))
            .collect()
    }

    #[cfg(test)]
    pub fn history(&self) -> HistoryView {
        self.history
    }

    fn set_history(&mut self, history: HistoryView, cx: &mut Context<Self>) {
        self.history = history;
        self.rearrange();
        cx.notify();
    }

    /// The chords that cycle History's filter and order mean nothing in
    /// another scope, so there they are handed on to the field.
    fn cycle_history(&mut self, step: fn(HistoryView) -> HistoryView, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Search(Scope::History) => self.set_history(step(self.history), cx),
            _ => cx.propagate(),
        }
    }

    fn cycle_scope(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Mode::Search(scope) = self.mode {
            self.set_scope(scope.step(delta), window, cx);
        }
    }

    /// `left` and `right` switch scope from the edge of the field and are the
    /// caret's keys everywhere else. Handing a keystroke on is what lets the
    /// field's own binding for it, the next in line, take it.
    fn arrow(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let at = arrow(input.selected_range(), input.value().len(), delta);
        match (self.mode, at) {
            (Mode::Search(_), Arrow::Scope) => self.cycle_scope(delta, window, cx),
            _ => cx.propagate(),
        }
    }

    fn confirm(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        let Some(&Row::Item(index)) = row.and_then(|row| self.rows.get(row)) else {
            return;
        };
        let item = &self.items[index];
        cx.emit(PaletteEvent::Confirm {
            command: item.command.clone(),
            scope: item.scope,
            label: item.label.to_string(),
        });
    }

    /// Over the one row that removes something, a click on it unselected only
    /// selects it, for the reason it opens unselected: the click that opened
    /// the list lands where its row is, and a second one would confirm it.
    fn click(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Confirm(_)) && self.selected != Some(at) {
            self.select(Some(at), false, window, cx);
        } else {
            self.confirm(Some(at), cx);
        }
    }

    fn action_at(&self, row: usize) -> Option<&Item> {
        let &Row::Item(index) = self.rows.get(row)? else {
            return None;
        };
        let item = &self.items[index];
        match &item.command {
            Command::SetTheme(_, theme) if user::is_imported(theme.name) => Some(item),
            Command::SwitchProfile(_) | Command::ToggleProject(_)
                if matches!(self.mode, Mode::Search(_)) =>
            {
                Some(item)
            }
            _ => None,
        }
    }

    fn act_on(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.action_at(row) else {
            return;
        };
        let scope = item.scope;
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let items = match &item.command {
            Command::SetTheme(_, theme) => theme_action_items(theme.name),
            Command::SwitchProfile(index) => connection_action_items(workspace.read(cx), *index),
            Command::ToggleProject(at) => {
                project_action_items(*at, &workspace.read(cx).projects, Group::Bare)
            }
            _ => return,
        };
        if items.is_empty() {
            return;
        }
        let focus = self.input.focus_handle(cx);
        let palette = cx.weak_entity();
        let menu = PopupMenu::build(window, cx, |menu, window, cx| {
            action_menu(
                menu.action_context(focus),
                items,
                window,
                cx,
                move |command, _, cx| {
                    _ = palette.update(cx, |_, cx| cx.emit(PaletteEvent::Act { command, scope }));
                },
            )
        });
        let dismissed = cx.subscribe(&menu, |this, _, _: &gpui::DismissEvent, cx| {
            this.row_menu = None;
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.row_menu = Some((row, menu, dismissed));
        cx.notify();
    }

    fn act(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected.filter(|&row| self.action_at(row).is_some()) {
            Some(row) => self.act_on(row, window, cx),
            None => self.confirm(self.selected, cx),
        }
    }

    /// Refresh the themes the picker previews and restores after live changes.
    pub fn set_theme_previews(
        &mut self,
        theme: Theme,
        system_colors: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unpreviewed.is_some() {
            self.unpreviewed = Some(theme);
            self.system_colors_preview = system_colors;
            self.preview(window, cx);
        }
    }

    /// The live preview. Nothing here is saved, and nothing here undoes it:
    /// `Workspace::end_theme_preview` does that on the way out.
    fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(unpreviewed) = self.unpreviewed else {
            return;
        };
        let command = match self.selected.and_then(|row| self.rows.get(row)) {
            Some(&Row::Item(index)) => Some(&self.items[index].command),
            _ => None,
        };
        let previewed = match command {
            Some(Command::SetTheme(side, candidate)) => Some(user::current(**candidate))
                .filter(|candidate| on_side(*side, candidate))
                .or(Some(unpreviewed)),
            Some(Command::ImportTheme(source, index, _)) => source.theme(*index),
            Some(Command::MatchSystemColors) => Some(self.system_colors_preview),
            _ => Some(unpreviewed),
        };
        if let Some(previewed) = previewed {
            let opacity = opacity_for(&self.theme_opacity, self.fallback_opacity, &previewed);
            install_theme(previewed.with_opacity(opacity), window, cx);
            cx.refresh_windows();
        }
    }

    fn row_label(&mut self, at: usize, index: usize) -> Rc<RowLabel> {
        self.labels
            .entry(at)
            .or_insert_with(|| {
                let item = &self.items[index];
                // A naming row echoes the input, so every letter would light up.
                let ranges = if self.naming.is_some() {
                    Vec::new()
                } else {
                    self.fuzzy.highlights(&self.query, &item.label)
                };
                Rc::new(if item.scope == Scope::History {
                    history_excerpt(&item.label, ranges)
                } else {
                    RowLabel {
                        text: item.label.clone(),
                        ranges,
                    }
                })
            })
            .clone()
    }

    fn render_row(&mut self, at: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = popup_theme(cx);
        let index = match &self.rows[at] {
            Row::Header(name) => {
                return div()
                    .h(px(layout::chrome(layout::PALETTE_HEADER_HEIGHT)))
                    .px(px(layout::SPACE_LG))
                    .pb(px(layout::SPACE_XS))
                    .flex()
                    .items_end()
                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_muted)
                    .child(name.clone())
                    .into_any_element();
            }
            &Row::Item(index) => index,
        };
        let label = self.row_label(at, index);
        let selected = self.selected == Some(at);
        let acts = self.action_at(at).is_some();
        let menu = self
            .row_menu
            .as_ref()
            .filter(|(row, ..)| *row == at)
            .map(|(_, menu, _)| menu.clone());
        let item = &self.items[index];
        let tree = self.mode == Mode::Search(Scope::Connections);
        // Only drawn in the Connections scope: under All the same rows are a
        // flat list of the project in front.
        let folded = match item.command {
            Command::ToggleProject(_) if tree => Some(item.is_folded(&self.collapsed)),
            _ => None,
        };
        let depth = if tree { item.depth } else { 0 };
        let status = item.status.and_then(|profile| {
            let workspace = self.workspace.upgrade()?;
            let state = &workspace.read(cx).profiles.get(profile)?.state;
            Some(status_dot(t, state))
        });
        let install = match item.command {
            Command::SetTarget(target) => self.workspace.upgrade().and_then(|workspace| {
                let button = workspace.read(cx).picker_driver_button(target, t)?;
                Some(
                    button.on_click(cx.listener(move |palette, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        palette.input.focus_handle(cx).focus(window, cx);
                        _ = palette.workspace.update(cx, |workspace, cx| {
                            workspace.install_from_picker(target, cx);
                        });
                    })),
                )
            }),
            _ => None,
        };
        let mono = fonts(cx).family(FontSlot::Editor).clone();
        let row_height = layout::chrome(layout::PALETTE_ROW_HEIGHT);
        let tile = layout::chrome(layout::PALETTE_TILE_SIZE);
        let bar = layout::chrome(layout::PALETTE_ACCENT_BAR_HEIGHT);
        // What a project holds starts where its name does, and the guide runs
        // down from the middle of its tile: one for each project a row is in.
        let indent = tile + layout::SPACE_MD;
        let guide = 2. * layout::SPACE_SM + tile / 2.;

        div()
            .id(("palette-row", at))
            .group(ROW_GROUP)
            .relative()
            .h(px(row_height))
            .px(px(layout::SPACE_SM))
            .pl(px(layout::SPACE_SM + depth as f32 * indent))
            .children((0..depth).map(|level| {
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(guide + level as f32 * indent))
                    .border_l_1()
                    .border_color(t.border)
            }))
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_MD))
                    .px(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_PANEL))
                    .when(selected, |row| {
                        row.bg(t.element_active).child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px((row_height - bar) / 2.))
                                .w(px(layout::PALETTE_ACCENT_BAR_WIDTH))
                                .h(px(bar))
                                .rounded_full()
                                .bg(t.accent),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .size(px(tile))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(layout::RADIUS_CONTROL))
                            .border_1()
                            .border_color(t.border)
                            .bg(t.element_hover)
                            .child(match item.ran.outcome {
                                Some(outcome) => {
                                    let (path, ink) = match outcome {
                                        Outcome::Succeeded => (icon::CHECK, t.success),
                                        Outcome::Failed => (icon::INFO, t.danger),
                                        Outcome::Cancelled => (icon::CLOSE, t.text_muted),
                                    };
                                    icon(path)
                                        .size(px(layout::chrome(layout::ICON_SIZE)))
                                        .text_color(ink)
                                        .into_any_element()
                                }
                                None => row_icon_tinted(
                                    t,
                                    item.icon,
                                    item.tint.or_else(|| kind_color(item.icon)),
                                )
                                .into_any_element(),
                            }),
                    )
                    .children(status)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(layout::SPACE_SM))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            // The name keeps its width and the detail gives
                            // way first: a long host otherwise squeezes the
                            // name to nothing, and the name is what tells two
                            // connections on similar hosts apart. The detail
                            // takes only the room left over, so the name gives
                            // way only to keep the agent marker in view.
                            .debug_selector(move || format!("palette-row-text-{at}"))
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_color(if item.muted { t.text_muted } else { t.text })
                                    .when(folded.is_some(), |label| {
                                        label.font_weight(FontWeight::MEDIUM)
                                    })
                                    .when(item.mono, |label| label.font_family(mono.clone()))
                                    .debug_selector(|| format!("palette-label-{}", label.text))
                                    .child(highlighted(label.text.clone(), &label.ranges, t)),
                            )
                            // Muted and still, like the hint: it says what is
                            // true, it does not ask for attention.
                            .children(item.agent_visible.then(|| {
                                div()
                                    .flex_shrink_0()
                                    .debug_selector(move || format!("palette-row-marker-{at}"))
                                    .child(row_icon(t, icon::AGENT_VISIBLE))
                            }))
                            // An endpoint can be a file path longer than the row, and
                            // the name and the marker are what the row is for, so the
                            // endpoint gives way first.
                            .children(item.detail.clone().map(|detail| {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .font_family(mono.clone())
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .text_color(t.text_faint)
                                    .debug_selector(move || format!("palette-row-detail-{at}"))
                                    .child(detail)
                            })),
                    )
                    .when(!item.hint.is_empty(), |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                .text_color(match item.ran.outcome {
                                    Some(Outcome::Failed) => t.danger,
                                    _ => t.text_faint,
                                })
                                .child(item.hint.clone()),
                        )
                    })
                    .children(install)
                    .children(item.keys.as_deref().map(|chord| keycaps(chord, t)))
                    .children(folded.map(|folded| {
                        icon(if folded {
                            icon::CHEVRON_RIGHT
                        } else {
                            icon::CHEVRON_DOWN
                        })
                        .flex_shrink_0()
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.text_muted)
                    }))
                    .when(acts, |row| {
                        row.child(
                            div()
                                .debug_selector(|| format!("palette-actions-{}", item.label))
                                .flex_shrink_0()
                                .relative()
                                .when(!selected && menu.is_none(), |more| {
                                    more.opacity(0.)
                                        .group_hover(ROW_GROUP, |style| style.opacity(1.))
                                })
                                .child(
                                    icon_button(
                                        ("palette-row-actions", at),
                                        icon::MORE,
                                        Tone::Quiet,
                                        Control::Inline,
                                        t,
                                    )
                                    .tooltip(crate::i18n::t("palette.actions"))
                                    .on_click(cx.listener(
                                        move |palette, _: &ClickEvent, window, cx| {
                                            cx.stop_propagation();
                                            palette.act_on(at, window, cx);
                                        },
                                    )),
                                )
                                .children(menu.map(|menu| {
                                    div()
                                        .absolute()
                                        .left_full()
                                        .top_0()
                                        .ml(px(layout::SPACE_XS))
                                        .child(
                                            gpui::deferred(
                                                gpui::anchored().child(
                                                    div()
                                                        .occlude()
                                                        .debug_selector(|| {
                                                            "palette-row-menu".into()
                                                        })
                                                        .child(menu),
                                                ),
                                            )
                                            .with_priority(gpui_base::POPUP_PRIORITY),
                                        )
                                })),
                        )
                    }),
            )
            .on_mouse_move(cx.listener(move |palette, _, window, cx| {
                // Hover moves the selection only when the pointer does, so a
                // list scrolling under a resting pointer keeps the keyboard's.
                // Never over a theme list, where selecting repaints the window
                // and a pointer crossing it would flash every theme it passed,
                // nor over the row that removes something, which a click only
                // selects while it is not selected.
                if palette.selected != Some(at)
                    && palette.row_menu.is_none()
                    && palette.unpreviewed.is_none()
                    && !matches!(palette.mode, Mode::Confirm(_))
                {
                    palette.select(Some(at), false, window, cx);
                }
            }))
            .when(acts, |row| {
                row.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |palette, _, window, cx| {
                        cx.stop_propagation();
                        palette.act_on(at, window, cx);
                    }),
                )
            })
            .on_click(cx.listener(move |palette, _, window, cx| palette.click(at, window, cx)))
            .into_any_element()
    }

    fn render_scopes(&self, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let pills: Vec<AnyElement> = match self.mode {
            Mode::Search(current) => Scope::ALL
                .into_iter()
                .enumerate()
                .map(|(index, scope)| {
                    scope_pill(("palette-scope", index), scope.title(), scope == current, t)
                        .on_click(cx.listener(move |palette, _, window, cx| {
                            palette.set_scope(scope, window, cx);
                        }))
                        .into_any_element()
                })
                .collect(),
            mode => vec![scope_pill("palette-list", mode.title(), true, t).into_any_element()],
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .px(px(layout::SPACE_MD))
            .py(px(layout::SPACE_SM))
            .border_b_1()
            .border_color(t.border)
            .children(pills)
    }

    /// History's filter and order, as pills under the scopes: the same control
    /// as a scope, since each is one choice of a few made at a glance.
    fn render_history_bar(&self, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |text: &'static str| {
            div()
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .text_color(t.text_muted)
                .mr(px(layout::SPACE_XS))
                .child(text)
        };
        let statuses = HistoryStatus::ALL
            .into_iter()
            .enumerate()
            .map(|(index, status)| {
                scope_pill(
                    ("palette-history-status", index),
                    status.title(),
                    status == self.history.status,
                    t,
                )
                .on_click(cx.listener(move |palette, _, _, cx| {
                    palette.set_history(
                        HistoryView {
                            status,
                            ..palette.history
                        },
                        cx,
                    );
                }))
            });
        let orders = HistoryOrder::ALL
            .into_iter()
            .enumerate()
            .map(|(index, order)| {
                scope_pill(
                    ("palette-history-order", index),
                    order.title(),
                    order == self.history.order,
                    t,
                )
                .on_click(cx.listener(move |palette, _, _, cx| {
                    palette.set_history(
                        HistoryView {
                            order,
                            ..palette.history
                        },
                        cx,
                    );
                }))
            });
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(layout::SPACE_XS))
            .px(px(layout::SPACE_MD))
            .py(px(layout::SPACE_SM))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .child(label(crate::i18n::t("palette.status")))
                    .children(statuses),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .child(label(crate::i18n::t("palette.sort")))
                    .children(orders),
            )
    }

    fn render_empty(&self, t: Theme) -> impl IntoElement {
        let (title, line) = match self.mode {
            Mode::NameProject(_) | Mode::NameProjectIn(_) | Mode::NameTheme(_) => {
                match self.naming.as_ref().and_then(|n| n.refusal.clone()) {
                    Some(refusal) => (
                        crate::i18n::t("palette.pick_another_name").to_string(),
                        refusal,
                    ),
                    None => (
                        if matches!(self.mode, Mode::NameTheme(_)) {
                            crate::i18n::t("palette.name_the_theme")
                        } else {
                            crate::i18n::t("palette.name_the_project")
                        }
                        .to_string(),
                        crate::i18n::t("palette.type_its_name_then_press_enter").to_string(),
                    ),
                }
            }
            Mode::ImportTheme(source, side) if self.items.is_empty() => (
                crate::i18n::t("palette.no_themes_found").to_string(),
                match side {
                    Some(side) => crate::i18n::tf(
                        "palette.has_no_themes_on_this_machine",
                        &[
                            ("source_name", &(source.name())),
                            ("side_name", &(side.name())),
                        ],
                    ),
                    None => crate::i18n::tf(
                        "palette.has_no_themes_on_this_machine_2",
                        &[("source_name", &(source.name()))],
                    ),
                },
            ),
            Mode::K8s(_) if self.items.is_empty() => self.k8s_status.clone().unwrap_or_else(|| {
                (
                    crate::i18n::t("palette.no_results").to_string(),
                    crate::i18n::t("palette.type_a_value_in_the_form_directly").to_string(),
                )
            }),
            Mode::Search(Scope::Objects) if self.catalog_loading => (
                crate::i18n::t("palette.loading_database_objects").to_string(),
                crate::i18n::t("palette.they_are_listed_here_as_soon_as").to_string(),
            ),
            Mode::Search(Scope::History) if self.history.status != HistoryStatus::All => (
                crate::i18n::t("palette.no_matching_runs").to_string(),
                crate::i18n::t("palette.choose_all_to_search_across_statuses").to_string(),
            ),
            Mode::Search(Scope::History) if self.query.is_empty() => (
                crate::i18n::t("palette.no_query_history_available").to_string(),
                crate::i18n::t("palette.history_lists_statements_run_on_the_current").to_string(),
            ),
            Mode::Search(Scope::Connections) if self.import_pending => (
                crate::i18n::t("palette.connections_are_on_hold").to_string(),
                crate::i18n::t("palette.choose_where_the_imported_connections_go_first")
                    .to_string(),
            ),
            // `cmd+p` opens on Objects, which is empty on a connection that
            // has none.
            Mode::Search(scope) if self.query.is_empty() && scope != Scope::All => (
                crate::i18n::tf(
                    "palette.no_here",
                    &[("scope_title_to_lowercase", &(scope.title().to_lowercase()))],
                ),
                crate::i18n::t("palette.press_tab_to_search_another_scope").to_string(),
            ),
            Mode::Search(Scope::All) => (
                crate::i18n::t("palette.no_results").to_string(),
                crate::i18n::t("palette.try_another_word_or_fewer_letters_of").to_string(),
            ),
            Mode::Search(_) => (
                crate::i18n::t("palette.no_results").to_string(),
                crate::i18n::t("palette.try_another_word_or_press_tab_to").to_string(),
            ),
            _ => (
                crate::i18n::t("palette.no_results").to_string(),
                crate::i18n::t("palette.try_another_word_or_fewer_letters_of").to_string(),
            ),
        };
        div()
            .py(px(layout::SPACE_LG * 2.))
            .px(px(layout::SPACE_LG))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(div().text_color(t.text).child(title))
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(line),
            )
    }

    /// What `enter` does to the row selected, for the footer.
    fn verb(&self) -> &'static str {
        row_verb(
            self.mode,
            self.selected_item().map(|index| &self.items[index]),
            &self.collapsed,
        )
    }

    fn render_footer(&self, t: Theme) -> impl IntoElement {
        let [
            previous,
            next,
            left,
            right,
            close,
            actions,
            history_filter,
            history_sort,
        ] = self.hint_chords.each_ref().map(Option::as_deref);
        let in_history = self.mode == Mode::Search(Scope::History);
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(layout::SPACE_LG))
            .px(px(layout::SPACE_LG))
            .py(px(layout::SPACE_SM))
            .border_t_1()
            .border_color(t.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_LG))
                    .when(!self.rows.is_empty(), |hints| {
                        hints.child(footer_hint(
                            &[previous, next],
                            crate::i18n::t("palette.navigate"),
                            t,
                        ))
                    })
                    .when(self.selected.is_some(), |hints| {
                        hints.child(footer_hint(&[Some("enter")], self.verb(), t))
                    })
                    .when(
                        self.selected.and_then(|row| self.action_at(row)).is_some(),
                        |hints| {
                            hints.child(footer_hint(
                                &[actions],
                                crate::i18n::t("palette.actions"),
                                t,
                            ))
                        },
                    )
                    .when(matches!(self.mode, Mode::Search(_)), |hints| {
                        hints.child(footer_hint(
                            &[left, right],
                            crate::i18n::t("palette.scope"),
                            t,
                        ))
                    })
                    .when(in_history, |hints| {
                        hints
                            .child(footer_hint(
                                &[history_filter],
                                crate::i18n::t("palette.status"),
                                t,
                            ))
                            .child(footer_hint(
                                &[history_sort],
                                crate::i18n::t("palette.sort"),
                                t,
                            ))
                    }),
            )
            .child(footer_hint(
                &[close],
                if self.parent.is_some() {
                    crate::i18n::t("palette.back")
                } else {
                    crate::i18n::t("palette.close")
                },
                t,
            ))
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = popup_theme(cx);
        let window_radii = gpui_component::window_corner_radii(window);
        let viewport = window.viewport_size();
        let top = layout::TITLEBAR_HEIGHT * 2.;
        let width = layout::PALETTE_WIDTH
            .min(viewport.width.as_f32() - 2. * layout::SPACE_LG)
            .max(0.);
        let in_history = self.mode == Mode::Search(Scope::History);
        let history_bar = match in_history {
            true => layout::chrome(layout::CONTROL_HEIGHT_COMPACT) + 2. * layout::SPACE_SM,
            false => 0.,
        };
        let list_height = (viewport.height.as_f32()
            - top
            - layout::chrome(layout::PALETTE_CHROME_HEIGHT)
            - history_bar)
            .clamp(layout::PALETTE_MIN_HEIGHT, layout::PALETTE_MAX_HEIGHT);

        let trailing = if self.naming.is_none() && !self.query.is_empty() {
            let clear = icon_button(
                "palette-clear",
                icon::CLOSE,
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .accessibility_label(crate::i18n::t("palette.clear_search"))
            .tab_stop(false)
            .tooltip(crate::i18n::t("palette.clear_search"))
            .on_click(cx.listener(|palette, _: &ClickEvent, window, cx| {
                palette.input.update(cx, |input, cx| {
                    input.clean(window, cx);
                    input.focus(window, cx);
                });
            }));
            Some(div().debug_selector(|| "palette-clear".into()).child(clear))
        } else {
            self.hint_chords[4]
                .as_deref()
                .map(|chord| keycaps(chord, t))
        };

        let list = if self.rows.is_empty() {
            self.render_empty(t).into_any_element()
        } else {
            div()
                .relative()
                .flex()
                .flex_col()
                .max_h(px(list_height))
                .py(px(layout::SPACE_XS))
                .overflow_hidden()
                .child(
                    v_virtual_list(
                        cx.entity(),
                        "palette-rows",
                        self.sizes.clone(),
                        |palette, range, _, cx| {
                            // GPUI first requests 0..1 to measure the list. Only the
                            // viewport pass can unmount the menu without a DismissEvent.
                            if range != (0..1) {
                                palette.labels.retain(|row, _| range.contains(row));
                                if palette
                                    .row_menu
                                    .as_ref()
                                    .is_some_and(|(row, _, _)| !range.contains(row))
                                {
                                    palette.row_menu = None;
                                    cx.notify();
                                }
                            }
                            range
                                .map(|at| palette.render_row(at, cx))
                                .collect::<Vec<_>>()
                        },
                    )
                    .with_sizing_behavior(ListSizingBehavior::Infer)
                    .track_scroll(&self.scroll),
                )
                .into_any_element()
        };

        div()
            .id("palette-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(t.scrim())
            .rounded_tl(window_radii.top_left)
            .rounded_tr(window_radii.top_right)
            .rounded_bl(window_radii.bottom_left)
            .rounded_br(window_radii.bottom_right)
            .backdrop_blur(px(layout::SCRIM_BLUR))
            .flex()
            .justify_center()
            // Cross-axis stretch is the flex default, and it would take the
            // card's own height with it, down to the bottom of the window.
            .items_start()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Dismiss)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Dismiss)),
            )
            .child(
                div()
                    .id("palette")
                    // Load-bearing: the arrow keys and `tab` are bound against
                    // `Palette > Input`, the only predicate deep enough to win
                    // them back from the search field.
                    .key_context("Palette")
                    .occlude()
                    // Below the titlebar rather than centred vertically: the eye
                    // is already at the top of the window, and the list grows
                    // downwards from a fixed line.
                    .mt(px(top))
                    .w(px(width))
                    .flex()
                    .flex_col()
                    .text_size(px(layout::chrome(layout::TEXT_MD)))
                    .text_color(t.text)
                    .border_1()
                    .border_color(t.border_strong)
                    .rounded(px(layout::RADIUS_CARD))
                    .map(|card| raised_card(card, t))
                    .overflow_hidden()
                    .on_action(cx.listener(|palette, _: &PaletteNext, window, cx| {
                        palette.move_selection(1, window, cx)
                    }))
                    .on_action(cx.listener(|palette, _: &PalettePrevious, window, cx| {
                        palette.move_selection(-1, window, cx)
                    }))
                    .on_action(cx.listener(|palette, _: &PaletteNextScope, window, cx| {
                        palette.cycle_scope(1, window, cx)
                    }))
                    .on_action(
                        cx.listener(|palette, _: &PalettePreviousScope, window, cx| {
                            palette.cycle_scope(-1, window, cx)
                        }),
                    )
                    .on_action(cx.listener(|palette, _: &PaletteScopeLeft, window, cx| {
                        palette.arrow(-1, window, cx)
                    }))
                    .on_action(cx.listener(|palette, _: &PaletteScopeRight, window, cx| {
                        palette.arrow(1, window, cx)
                    }))
                    .on_action(cx.listener(|palette, _: &PaletteRowActions, window, cx| {
                        palette.act(window, cx)
                    }))
                    .on_action(cx.listener(|palette, _: &PaletteHistoryFilter, _, cx| {
                        palette.cycle_history(
                            |view| HistoryView {
                                status: next_of(&HistoryStatus::ALL, view.status),
                                ..view
                            },
                            cx,
                        )
                    }))
                    .on_action(cx.listener(|palette, _: &PaletteHistorySort, _, cx| {
                        palette.cycle_history(
                            |view| HistoryView {
                                order: next_of(&HistoryOrder::ALL, view.order),
                                ..view
                            },
                            cx,
                        )
                    }))
                    .child(
                        search_field(
                            if self.parent.is_some() || !self.visits.is_empty() {
                                icon_button(
                                    "palette-back",
                                    icon::CHEVRON_LEFT,
                                    Tone::Quiet,
                                    Control::Compact,
                                    t,
                                )
                                .debug_selector(|| "palette-back".into())
                                .accessibility_label(crate::i18n::t("palette.back"))
                                .tooltip(crate::i18n::t("palette.back"))
                                .on_click(
                                    cx.listener(|palette, _, window, cx| palette.back(window, cx)),
                                )
                                .into_any_element()
                            } else {
                                icon(icon::SEARCH)
                                    .size(px(layout::chrome(layout::ICON_SIZE)))
                                    .text_color(t.text_muted)
                                    .into_any_element()
                            },
                            &self.input,
                            t,
                        )
                        .children(trailing),
                    )
                    .child(self.render_scopes(t, cx))
                    .when(in_history, |card| {
                        card.child(self.render_history_bar(t, cx))
                    })
                    .child(list)
                    .child(self.render_footer(t)),
            )
    }
}

/// A scope, as a pill: the one in force tinted with the accent, the rest plain.
fn scope_pill(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    selected: bool,
    t: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(layout::chrome(layout::CONTROL_HEIGHT_COMPACT)))
        .px(px(layout::SPACE_MD))
        .rounded_full()
        .border_1()
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .whitespace_nowrap()
        .map(|pill| {
            if selected {
                pill.bg(t.accent.alpha(layout::ACCENT_WASH))
                    .border_color(t.accent.alpha(layout::ACCENT_EDGE))
                    .text_color(t.accent)
                    .font_weight(FontWeight::MEDIUM)
            } else {
                pill.border_color(gpui::transparent_black())
                    .text_color(t.text_muted)
                    .cursor_pointer()
                    .hover(|style| style.bg(t.element_hover))
            }
        })
        .child(label)
}

fn footer_hint(chords: &[Option<&str>], label: &'static str, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .text_size(px(layout::chrome(layout::TEXT_XS)))
        .text_color(t.text_muted)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(layout::KEYCAP_GAP))
                .children(
                    chords
                        .iter()
                        .flatten()
                        .flat_map(|chord| keycap_parts(chord))
                        .map(|key| key_chip(key, t)),
                ),
        )
        .child(label)
}

/// Everything the search palette reaches, in the order All lists its groups
/// with nothing typed: what somebody wrote first, then the database's own
/// objects, then the verbs, the other connections and the history.
fn search_items(workspace: &Workspace, profile: &Profile, cx: &App) -> Vec<Item> {
    let mut items = query_items(profile);
    items.extend(object_items(profile));
    items.extend(command_items(workspace, profile, cx));
    items.extend(connection_items(workspace));
    // Recalling a statement writes it into a buffer, which the import dialog
    // covers, for the reason `beside_import` keeps the commands it does.
    if profile.session.import_rows.is_none() {
        items.extend(history_items(profile));
    }
    items
}

/// The scratch buffer, every file the sidebar's Files group lists, and every
/// saved query.
fn query_items(profile: &Profile) -> Vec<Item> {
    let saved = saved_query_icon(profile.config.engine().syntax());
    let scratch = Item::new(
        crate::i18n::t("palette.scratch_query"),
        icon::SCRATCH_QUERY,
        Command::OpenScratch,
    )
    .hint(crate::i18n::t("palette.scratch"))
    .scope(Scope::Queries);
    let listed = profile.listed_files();
    let labels = crate::explorer::file_labels(&listed);
    let files = listed.into_iter().zip(labels).map(|(path, label)| {
        let detail = path.display().to_string();
        Item::new(label, saved, Command::OpenFile(path))
            .detail(detail)
            .hint(crate::i18n::t("palette.file"))
            .scope(Scope::Queries)
    });
    std::iter::once(scratch)
        .chain(files)
        .chain(profile.session.saved_queries.iter().map(|name| {
            Item::new(
                crate::explorer::query_file_name(name),
                saved,
                Command::OpenQuery(name.clone()),
            )
            .hint(crate::i18n::t("palette.query"))
            .scope(Scope::Queries)
        }))
        .collect()
}

/// Every saved query, open or not, each raising the delete dialog.
fn delete_query_items(profile: &Profile) -> Vec<Item> {
    let saved = saved_query_icon(profile.config.engine().syntax());
    profile
        .session
        .saved_queries
        .iter()
        .map(|name| {
            Item::new(
                crate::explorer::query_file_name(name),
                saved,
                Command::DeleteQuery(name.clone()),
            )
            .hint(match profile.session.tab_holding(name) {
                Some(_) => crate::i18n::t("status.tx_open"),
                None => "query",
            })
        })
        .collect()
}

/// Every relation and routine in the catalog, schema by schema.
fn object_items(profile: &Profile) -> Vec<Item> {
    let CatalogState::Loaded(catalog, _) = &profile.catalog else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for (schema_index, schema) in catalog.by_name() {
        items.extend(
            schema
                .relations
                .iter()
                .enumerate()
                .map(|(relation_index, relation)| {
                    let kind = ObjectKind::Relation(relation.kind);
                    // Qualified, so a name that appears in three schemas is three
                    // rows that can be told apart, and "pub acc" reaches one of them.
                    Item::new(
                        format!("{}.{}", schema.name, relation.name),
                        object_icon(kind),
                        Command::OpenObject(ExplorerTarget::Relation {
                            schema_index,
                            relation_index,
                        }),
                    )
                    .object_identity(false, &schema.name, &relation.name)
                    .hint(kind_label(kind))
                    .scope(Scope::Objects)
                }),
        );
        items.extend(
            schema
                .routines
                .iter()
                .enumerate()
                .map(|(routine_index, routine)| {
                    let kind = ObjectKind::Routine(routine.kind);
                    let name = routine_name(routine);
                    Item::new(
                        format!("{}.{}", schema.name, name),
                        object_icon(kind),
                        Command::OpenObject(ExplorerTarget::Routine {
                            schema_index,
                            routine_index,
                        }),
                    )
                    .object_identity(true, &schema.name, &name)
                    .hint(kind_label(kind))
                    .scope(Scope::Objects)
                }),
        );
    }
    items
}

/// What `enter` does to `item`, for the footer.
fn row_verb(mode: Mode, item: Option<&Item>, collapsed: &HashSet<String>) -> &'static str {
    match item {
        Some(item) if matches!(item.command, Command::ToggleProject(_)) => {
            if item.is_folded(collapsed) {
                crate::i18n::t("palette.expand")
            } else {
                crate::i18n::t("palette.collapse")
            }
        }
        Some(item) if matches!(item.command, Command::Confirm(Target::Unavailable(_))) => {
            crate::i18n::t("palette.verb.remove")
        }
        Some(item) if matches!(item.command, Command::Disconnect) => {
            crate::i18n::t("menu.disconnect")
        }
        Some(item) if matches!(item.command, Command::RecallStatement(_)) => {
            crate::i18n::t("palette.append")
        }
        _ => mode.verb(),
    }
}

/// The palette a mode opens with no connection in front: the theme lists, the
/// engine list and the font lists, as on the welcome surface, the connection
/// form and the settings panel, and the welcome surface's own verbs. With
/// `profiles` to pick from, the Connections scope too, where any other search
/// lands, and the lists its rows put up; while there are only connections
/// this build cannot open, every search lands there, and the one row that
/// removes one opens.
pub fn without_a_connection(mode: Mode, profiles: bool, unavailable: bool) -> Option<Mode> {
    match mode {
        Mode::Theme(_)
        | Mode::Language
        | Mode::ImportTheme(..)
        | Mode::Engine
        | Mode::NameTheme(_)
        | Mode::LinkPalette
        | Mode::K8s(_)
        | Mode::Font(_)
        | Mode::ImportProject => Some(mode),
        Mode::Search(Scope::Commands | Scope::All | Scope::Connections) if profiles => Some(mode),
        Mode::Search(_) if profiles || unavailable => Some(Mode::Search(Scope::Connections)),
        Mode::Search(Scope::Commands | Scope::All) => Some(mode),
        Mode::MoveToProject(_)
        | Mode::NestProject(_)
        | Mode::Projects(_)
        | Mode::NameProject(_)
        | Mode::NameProjectIn(_)
        | Mode::Confirm(_)
            if profiles =>
        {
            Some(mode)
        }
        Mode::Confirm(Target::Unavailable(_)) if unavailable => Some(mode),
        _ => None,
    }
}

fn group_title(name: &'static str) -> &'static str {
    match name {
        RECENT_GROUP => crate::i18n::t("palette.group.recent_group"),
        NO_PROJECT => crate::i18n::t("palette.group.no_project"),
        TOP_LEVEL => crate::i18n::t("palette.group.top_level"),
        PROJECTS => crate::i18n::t("palette.group.projects"),
        MANAGE => crate::i18n::t("palette.group.manage"),
        QUERY => crate::i18n::t("palette.group.query"),
        ROWS => crate::i18n::t("palette.group.rows"),
        CELL => crate::i18n::t("palette.group.cell"),
        EDITS => crate::i18n::t("palette.group.edits"),
        RESULTS => crate::i18n::t("palette.group.results"),
        TAB => crate::i18n::t("palette.group.tab"),
        SIDEBAR => crate::i18n::t("palette.group.sidebar"),
        CONNECTION => crate::i18n::t("palette.group.connection"),
        AGENTS => crate::i18n::t("palette.group.agents"),
        PROJECT => crate::i18n::t("palette.group.project"),
        APPEARANCE => crate::i18n::t("palette.group.appearance"),
        WINDOW => crate::i18n::t("palette.group.window"),
        HELP => crate::i18n::t("palette.group.help"),
        "Server Reports" => crate::i18n::t("palette.group.reports"),
        other => other,
    }
}

const NO_PROJECT: &str = "No project";
const TOP_LEVEL: &str = "Top level";
const PROJECTS: &str = "Projects";
const MANAGE: &str = "Manage";

/// A connection as the Connections scope lists it, read off its profile so
/// the listing can be worked out without a workspace.
struct Listed<'a> {
    id: &'a str,
    name: &'a str,
    /// Never a SQLite path, which under a home directory holds the name of
    /// every folder on the way and would match nearly anything.
    host: String,
    endpoint: String,
    logo: &'static str,
    color: Option<ConnectionColor>,
    /// Whether an agent may reach it. Never true for one this build cannot open.
    agent_visible: bool,
    /// A connection this build cannot open, by index into
    /// `Workspace::unavailable`, and why.
    unavailable: Option<(usize, String)>,
}

/// Every connection, by project, then the ways to add one or a project.
fn connection_items(workspace: &Workspace) -> Vec<Item> {
    let listed: Vec<Listed> = workspace
        .profiles
        .iter()
        .map(|profile| Listed {
            id: &profile.id,
            name: &profile.name,
            host: match &profile.config {
                ConnectionConfig::Snowflake(snowflake) => snowflake.host(),
                ConnectionConfig::Databricks(config) => config.host.clone(),
                config => config
                    .server()
                    .map(|server| server.host.clone())
                    .unwrap_or_default(),
            },
            endpoint: profile.config.listed_endpoint(),
            logo: profile.config.target().logo(),
            color: profile.color,
            agent_visible: profile.agent_visible,
            unavailable: None,
        })
        .chain(
            workspace
                .unavailable
                .iter()
                .enumerate()
                .map(|(at, gone)| Listed {
                    id: &gone.id,
                    name: &gone.name,
                    host: String::new(),
                    endpoint: String::new(),
                    logo: icon::DATABASE,
                    color: None,
                    agent_visible: false,
                    unavailable: Some((
                        at,
                        crate::workspace::unavailable_reason(gone, &workspace.plugins),
                    )),
                }),
        )
        .collect();
    let overrides = &workspace.settings.custom_keybindings;
    let front = workspace.profile().map(|profile| profile.name.as_str());
    let mut items: Vec<Item> = disconnect_row(front).into_iter().collect();
    items.extend(listed_connections(
        &listed,
        &workspace.projects,
        workspace.active,
    ));
    items.push(
        Item::new(
            crate::i18n::t("palette.crumb.new_connection"),
            icon::PLUS,
            Command::NewConnection,
        )
        .keys(chord_for("new_connection", overrides))
        .scope(Scope::Connections)
        .group(Group::Named(MANAGE))
        .beyond_all(),
    );
    items.push(
        Item::new(
            crate::i18n::t("palette.new_project"),
            icon::ADD_TO_PROJECT,
            Command::NewProject,
        )
        .keys(chord_for("new_project", overrides))
        .scope(Scope::Connections)
        .group(Group::Named(MANAGE))
        .beyond_all(),
    );
    items
}

/// The Connections scope's way out of the connection in front, named for it.
fn disconnect_row(front: Option<&str>) -> Option<Item> {
    let name = front?;
    Some(
        Item::new(
            crate::i18n::tf("palette.disconnect_from", &[("name", &name)]),
            icon::DISCONNECT,
            Command::Disconnect,
        )
        .scope(Scope::Connections)
        .beyond_all(),
    )
}

/// The connections by project: No project first, then each project in its
/// order, its own row ahead of its members in the order the profiles are
/// kept, which [`tree`] draws beneath it, and those ahead of the projects
/// nested in it, which are next in that order. A project's count is of every
/// connection in it, however deep. An empty project keeps its place
/// with a row that adds a connection to it. Under All only the other
/// connections in the project in front are listed, which is all the palette
/// ever offered there.
fn listed_connections(
    connections: &[Listed],
    projects: &[StoredProject],
    active: Option<usize>,
) -> Vec<Item> {
    let project_of: Vec<Option<usize>> = connections
        .iter()
        .map(|connection| {
            projects.iter().position(|project| {
                project
                    .connections
                    .iter()
                    .any(|member| member == connection.id)
            })
        })
        .collect();
    let current = active.and_then(|active| project_of.get(active).copied().flatten());
    let mut items = Vec::new();
    for group in std::iter::once(None).chain((0..projects.len()).map(Some)) {
        let header = match group {
            Some(at) => Group::Project(at, projects[at].name.clone().into()),
            None if projects.is_empty() => Group::Bare,
            None => Group::Named(NO_PROJECT),
        };
        // Found by the names above it too, which only its place in the tree
        // says: two clients can each hold a Dev.
        let depth = group.map_or(0, |at| depth_of(&projects[at].name, projects));
        let holds = |other: usize| {
            group.is_some_and(|at| {
                other == at || project_within(&projects[other].name, &projects[at].name)
            })
        };
        if let Some(at) = group {
            let held = project_of.iter().flatten().filter(|of| holds(**of)).count();
            let name = &projects[at].name;
            items.push(
                Item::new(
                    project_short_name(name, projects).to_string(),
                    icon::PROJECT,
                    Command::ToggleProject(at),
                )
                .also(if depth > 0 {
                    vec![name.clone()]
                } else {
                    Vec::new()
                })
                .hint(connection_count(held))
                .scope(Scope::Connections)
                .group(header.clone())
                .depth(depth)
                .beyond_all(),
            );
        }
        let beneath = if group.is_some() { depth + 1 } else { 0 };
        let before = items.len();
        for (index, connection) in connections.iter().enumerate() {
            if project_of[index] != group {
                continue;
            }
            if let Some((at, reason)) = &connection.unavailable {
                items.push(
                    Item::new(
                        connection.name,
                        connection.logo,
                        Command::Confirm(Target::Unavailable(*at)),
                    )
                    .hint(reason.clone())
                    .muted()
                    .scope(Scope::Connections)
                    .group(header.clone())
                    .depth(beneath)
                    .beyond_all(),
                );
                continue;
            }
            let item = Item::new(
                connection.name,
                connection.logo,
                Command::SwitchProfile(index),
            )
            .detail(connection.endpoint.clone())
            .tint(connection.color)
            .agent_visible(connection.agent_visible)
            .status(index)
            .current(Some(index) == active)
            .also(vec![connection.host.clone()])
            .scope(Scope::Connections)
            .group(header.clone())
            .depth(beneath);
            items.push(if Some(index) == active || group != current {
                item.beyond_all()
            } else {
                item
            });
        }
        if let Some(at) = group
            && items.len() == before
            && !(0..projects.len()).any(|other| other != at && holds(other))
        {
            let name = &projects[at].name;
            items.push(
                Item::new(
                    crate::i18n::tf("palette.new_connection_in", &[("name", &name)]),
                    icon::PLUS,
                    Command::NewConnectionIn(Some(name.clone())),
                )
                .scope(Scope::Connections)
                .group(header)
                .depth(beneath)
                .beyond_all(),
            );
        }
    }
    items
}

fn action_menu(
    mut menu: PopupMenu,
    items: Vec<Item>,
    window: &Window,
    cx: &App,
    run: impl Fn(Command, &mut Window, &mut App) + Clone + 'static,
) -> PopupMenu {
    let t = popup_theme(cx);
    // PopupMenu reserves a scrollbar even when every item fits.
    let limit = (window.viewport_size().height * 0.5).min(px(450.));
    menu = menu
        .scrollable(px(layout::CONTROL_HEIGHT * items.len() as f32) > limit)
        // On the left, a row's icon is drawn in place of its check.
        .check_side(Side::Right);
    let mut group = None;
    for item in items {
        if group
            .as_ref()
            .is_some_and(|previous| previous != &item.group)
        {
            menu = menu.separator();
        }
        group = Some(item.group);
        let run = run.clone();
        let command = item.command;
        let glyph = icon(item.icon).when(item.icon == icon::DELETE, |i| i.text_color(t.danger));
        menu = menu.item(
            PopupMenuItem::new(item.label)
                .icon(glyph)
                .checked(item.selected)
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    run(command.clone(), window, cx);
                }),
        );
    }
    menu
}

/// Everything that can be done to one connection, then to the project it is
/// in.
fn connection_action_items(workspace: &Workspace, index: usize) -> Vec<Item> {
    let Some(profile) = workspace.profiles.get(index) else {
        return Vec::new();
    };
    let name = &profile.name;
    let project = workspace
        .projects
        .iter()
        .position(|project| project.connections.contains(&profile.id));
    let row = |label: String, icon: &'static str, command: Command, group: &'static str| {
        Item::new(label, icon, command).group(Group::Named(group))
    };
    let mut items = Vec::new();
    if Some(index) != workspace.active {
        items.push(
            row(
                crate::i18n::tf("palette.switch_to", &[("name", &name)]),
                profile.config.target().logo(),
                Command::SwitchProfile(index),
                CONNECTION,
            )
            .tint(profile.color),
        );
    }
    items.push(row(
        crate::i18n::tf("palette.edit", &[("name", &name)]),
        icon::RENAME,
        Command::EditConnection(index),
        CONNECTION,
    ));
    items.push(row(
        crate::i18n::tf("palette.duplicate", &[("name", &name)]),
        icon::COPY,
        Command::DuplicateConnection(index),
        CONNECTION,
    ));
    items.push(if profile.agent_visible {
        row(
            crate::i18n::tf("palette.hide_from_agents", &[("name", &name)]),
            icon::AGENT_VISIBLE,
            Command::HideFromAgents(index),
            CONNECTION,
        )
    } else {
        row(
            crate::i18n::tf("palette.make_visible_to_agents", &[("name", &name)]),
            icon::AGENT_VISIBLE,
            Command::ShowToAgents(index),
            CONNECTION,
        )
    });
    if !workspace.projects.is_empty() {
        items.push(row(
            crate::i18n::tf("palette.move_to_a_project", &[("name", &name)]),
            icon::ADD_TO_PROJECT,
            Command::ChooseProject(index),
            CONNECTION,
        ));
    }
    if let Some(at) = project {
        items.push(row(
            crate::i18n::tf(
                "palette.remove_from",
                &[
                    ("name", &name),
                    ("workspace_projects_at_name", &(workspace.projects[at].name)),
                ],
            ),
            icon::LEAVE_PROJECT,
            Command::MoveToProject(index, None),
            CONNECTION,
        ));
    }
    items.push(row(
        crate::i18n::tf("palette.remove", &[("name", &name)]),
        icon::DELETE,
        Command::Confirm(Target::Connection(index)),
        CONNECTION,
    ));
    if let Some(at) = project {
        items.extend(project_action_items(
            at,
            &workspace.projects,
            Group::Named(PROJECT),
        ));
    }
    items
}

/// Everything that can be done to one project.
fn project_action_items(at: usize, projects: &[StoredProject], group: Group) -> Vec<Item> {
    let Some(project) = projects.get(at) else {
        return Vec::new();
    };
    let name = project.name.as_str();
    let view = ViewMode::parse(project.view_mode.as_deref());
    let scope = ListingScope::parse(project.listing_scope.as_deref());
    [
        Item::new(
            crate::i18n::tf("palette.new_connection_in", &[("name", &name)]),
            icon::PLUS,
            Command::NewConnectionIn(Some(name.to_string())),
        ),
        Item::new(
            crate::i18n::tf("palette.new_project_in", &[("name", &name)]),
            icon::ADD_TO_PROJECT,
            Command::NameProjectIn(at),
        ),
        Item::new(
            crate::i18n::tf("palette.move_to_a_project", &[("name", &name)]),
            icon::PROJECT,
            Command::ChooseParentProject(at),
        ),
        Item::new(
            crate::i18n::tf("palette.rename", &[("name", &name)]),
            icon::RENAME,
            Command::NameProject(Some(at)),
        ),
        Item::new(
            crate::i18n::tf("palette.delete", &[("name", &name)]),
            icon::DELETE,
            Command::Confirm(Target::Project(at)),
        ),
        Item::new(
            crate::i18n::tf("palette.sidebar_in_follow_the_setting", &[("name", &name)]),
            icon::SIDEBAR,
            Command::SetProjectViewMode(at, None),
        )
        .current(view.is_none()),
        Item::new(
            crate::i18n::tf(
                "palette.sidebar_in_the_connection_in_front",
                &[("name", &name)],
            ),
            icon::SIDEBAR,
            Command::SetProjectViewMode(at, Some(ViewMode::Simple)),
        )
        .current(view == Some(ViewMode::Simple)),
        Item::new(
            crate::i18n::tf("palette.sidebar_in_every_connection", &[("name", &name)]),
            icon::SIDEBAR,
            Command::SetProjectViewMode(at, Some(ViewMode::Complex)),
        )
        .current(view == Some(ViewMode::Complex)),
        Item::new(
            crate::i18n::tf(
                "palette.connections_in_follow_the_setting",
                &[("name", &name)],
            ),
            icon::SIDEBAR,
            Command::SetProjectListing(at, None),
        )
        .current(scope.is_none()),
        Item::new(
            crate::i18n::tf(
                "palette.connections_in_only_this_project",
                &[("name", &name)],
            ),
            icon::SIDEBAR,
            Command::SetProjectListing(at, Some(ListingScope::Current)),
        )
        .current(scope == Some(ListingScope::Current)),
        Item::new(
            crate::i18n::tf("palette.connections_in_every_project", &[("name", &name)]),
            icon::SIDEBAR,
            Command::SetProjectListing(at, Some(ListingScope::All)),
        )
        .current(scope == Some(ListingScope::All)),
    ]
    .into_iter()
    // With no other project there is nowhere to move it.
    .filter(|item| projects.len() > 1 || !matches!(item.command, Command::ChooseParentProject(_)))
    .map(|item| item.group(group.clone()))
    .collect()
}

/// No project, then every project, the one the connection is in marked the
/// way the theme list marks its theme.
fn move_items(index: usize, id: &str, projects: &[StoredProject]) -> Vec<Item> {
    let current = projects
        .iter()
        .position(|project| project.connections.iter().any(|member| member == id));
    std::iter::once(
        Item::new(
            group_title(NO_PROJECT),
            icon::LEAVE_PROJECT,
            Command::MoveToProject(index, None),
        )
        .current(current.is_none()),
    )
    .chain(projects.iter().enumerate().map(|(at, project)| {
        Item::new(
            project.name.clone(),
            icon::PROJECT,
            Command::MoveToProject(index, Some(project.name.clone())),
        )
        .current(current == Some(at))
    }))
    .collect()
}

/// The top level, then every project the one at `at` can be nested in: not
/// itself, nor one nested in it. Nesting is part of the name, so each row is
/// the rename that puts it there.
fn nest_items(at: usize, projects: &[StoredProject]) -> Vec<Item> {
    let Some(name) = projects.get(at).map(|project| project.name.as_str()) else {
        return Vec::new();
    };
    let own = project_short_name(name, projects);
    let current = parent_of(name, projects);
    let row = |label: &str, icon, above: Option<&str>, here: bool| {
        Item::new(
            label.to_string(),
            icon,
            Command::RenameProject(name.to_string(), project_placed(own, above, projects)),
        )
        .current(here)
    };
    std::iter::once(row(
        group_title(TOP_LEVEL),
        icon::LEAVE_PROJECT,
        None,
        current.is_none(),
    ))
    .chain(
        projects
            .iter()
            .enumerate()
            .filter(|(other, project)| *other != at && !project_within(&project.name, name))
            .map(|(other, project)| {
                row(
                    &project.name,
                    icon::PROJECT,
                    Some(&project.name),
                    current == Some(other),
                )
            }),
    )
    .collect()
}

/// Where [`nest_items`] lists the project's own place, for the palette to open
/// on.
pub(crate) fn current_parent_row(at: usize, projects: &[StoredProject]) -> Option<usize> {
    nest_items(at, projects)
        .iter()
        .position(|item| item.selected)
}

/// Where an import's connections can go, as its dialog's list offers them.
fn import_project_items(workspace: &Workspace) -> Vec<Item> {
    let picked = workspace
        .pending_import
        .as_ref()
        .map(|pending| pending.project.clone());
    workspace
        .import_destinations()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .map(|project| {
            let selected = picked.as_ref() == Some(&project);
            let (label, icon) = match &project {
                None => (group_title(NO_PROJECT).to_string(), icon::LEAVE_PROJECT),
                Some(name) if workspace.import_makes(&project) => (
                    crate::i18n::tf("palette.new_project_2", &[("name", &name)]),
                    icon::PLUS,
                ),
                Some(name) => (name.clone(), icon::PROJECT),
            };
            Item::new(label, icon, Command::SetImportProject(project)).current(selected)
        })
        .collect()
}

/// Where [`import_project_items`] lists the project picked so far, for the
/// palette to open on.
pub(crate) fn picked_import_row(workspace: &Workspace) -> Option<usize> {
    import_project_items(workspace)
        .iter()
        .position(|item| item.selected)
}

/// The relations the last reference check found rows in. One whose check
/// failed is listed too, saying so, as the arrow's list shows it; opening it
/// runs the same filtered read.
fn reference_items(workspace: &Workspace) -> Vec<Item> {
    let Some(popup) = workspace.reference_popup.as_ref() else {
        return Vec::new();
    };
    let source = Box::new(popup.source.clone());
    popup
        .choices
        .iter()
        .flatten()
        .map(|(index, label, answer)| {
            let command = Command::OpenReference(source.clone(), *index);
            let item = Item::new(label.to_string(), icon::TABLE, command);
            match answer {
                Ok(()) => item,
                Err(message) => item
                    .hint(crate::i18n::tf(
                        "palette.could_not_check",
                        &[("message", &message)],
                    ))
                    .muted(),
            }
        })
        .collect()
}

/// Where [`move_items`] lists the connection's own project, for the palette
/// to open on.
pub(crate) fn current_project_row(
    index: usize,
    id: &str,
    projects: &[StoredProject],
) -> Option<usize> {
    move_items(index, id, projects)
        .iter()
        .position(|item| item.selected)
}

/// Every project, with how many connections it holds.
fn project_items(verb: ProjectVerb, projects: &[StoredProject]) -> Vec<Item> {
    projects
        .iter()
        .enumerate()
        .map(|(at, project)| {
            let command = match verb {
                ProjectVerb::Rename => Command::NameProject(Some(at)),
                ProjectVerb::Delete => Command::Confirm(Target::Project(at)),
            };
            Item::new(project.name.clone(), icon::PROJECT, command)
                .hint(connection_count(project.connections.len()))
        })
        .collect()
}

pub(crate) fn connection_count(count: usize) -> String {
    match count {
        0 => crate::i18n::t("palette.empty").to_string(),
        1 => crate::i18n::t("palette.1_connection").to_string(),
        count => crate::i18n::tf("palette.connections", &[("count", &count)]),
    }
}

/// The one row that does it, saying what goes with it and what stays.
fn confirm_items(workspace: &Workspace, target: Target) -> Vec<Item> {
    let (label, command, hint) = match target {
        Target::Connection(index) => {
            let Some(profile) = workspace.profiles.get(index) else {
                return Vec::new();
            };
            (
                crate::i18n::tf("palette.remove_2", &[("profile_name", &profile.name)]),
                Command::RemoveConnection(index),
                crate::i18n::t("palette.also_deletes_saved_queries_and_dashboard_snapshots"),
            )
        }
        Target::Project(at) => {
            let Some(project) = workspace.projects.get(at) else {
                return Vec::new();
            };
            (
                crate::i18n::tf("palette.delete_2", &[("project_name", &project.name)]),
                Command::DeleteProject(project.name.clone()),
                crate::i18n::t("palette.its_connections_are_kept"),
            )
        }
        Target::Unavailable(at) => {
            let Some(gone) = workspace.unavailable.get(at) else {
                return Vec::new();
            };
            (
                crate::i18n::tf("palette.remove_3", &[("gone_name", &gone.name)]),
                Command::RemoveUnavailable(at),
                crate::i18n::t("palette.also_deletes_saved_queries_and_dashboard_snapshots"),
            )
        }
    };
    vec![
        Item::new(label, icon::DELETE, command)
            .hint(hint)
            .tint(Some(ConnectionColor::Red)),
    ]
}

/// The one row that names the project what is typed, or why there is none:
/// nothing typed yet, a name another project has, or on a rename the name it
/// has now, which would rename it to itself.
fn naming_items(typed: &str, naming: &Naming) -> (Vec<Item>, Option<String>) {
    let name = typed.trim();
    // As the field opens for a nested project, with its own name still to type.
    if name.is_empty() || name.ends_with('/') {
        return (Vec::new(), None);
    }
    if let Some(refusal) = crate::workspace::project_name_refusal(
        name,
        naming.renaming.as_deref(),
        naming.taken.iter().map(String::as_str),
    ) {
        return (Vec::new(), Some(refusal));
    }
    if naming.renaming.as_deref() == Some(name) {
        return (
            Vec::new(),
            Some(crate::i18n::tf(
                "palette.type_a_new_name_for",
                &[("name", &name)],
            )),
        );
    }
    let item = match &naming.renaming {
        Some(old) => Item::new(
            crate::i18n::tf("palette.rename_to", &[("old", &old), ("name", &name)]),
            icon::RENAME,
            Command::RenameProject(old.clone(), name.to_string()),
        ),
        None => Item::new(
            crate::i18n::tf("palette.create_project", &[("name", &name)]),
            icon::ADD_TO_PROJECT,
            Command::CreateProject(name.to_string()),
        ),
    };
    (vec![item], None)
}

/// The columns of the grid in front, in their order, with their types.
fn column_items(profile: &Profile, cx: &App) -> Vec<Item> {
    let Some(results) = profile.session.active_results() else {
        return Vec::new();
    };
    let grid = results.read(cx).delegate();
    grid.columns()
        .iter()
        .enumerate()
        .map(|(index, column)| {
            Item::new(
                column.name.clone(),
                icon::STRUCTURE,
                Command::RevealColumn(index),
            )
            .hint(grid.type_label(index).unwrap_or_default().to_string())
        })
        .collect()
}

/// A pasted statement can be thousands of lines. Bound the text sent to
/// the shaper and let a late match show through even when every statement
/// starts with the same SELECT. Recall still carries the original statement.
fn history_excerpt(sql: &str, mut ranges: Vec<Range<usize>>) -> RowLabel {
    // Leave room for the time and outcome. A longer excerpt lets the
    // layout do the final ellipsis even at the smallest font size.
    const LEAD: usize = 24;
    const CONTEXT: usize = 10;
    const EXCERPT: usize = 120;
    let anchor = ranges.last().map_or(0, |range| range.start);
    let before = sql[..anchor].grapheme_indices(true);
    let start = if before.clone().nth(LEAD).is_some() {
        before.rev().nth(CONTEXT - 1).map_or(0, |(at, _)| at)
    } else {
        0
    };
    let end = sql[start..]
        .grapheme_indices(true)
        .nth(EXCERPT)
        .map_or(sql.len(), |(at, _)| start + at);
    let prefix = if start == 0 { "" } else { "…" };
    let suffix = if end == sql.len() { "" } else { "…" };
    ranges.retain_mut(|range| {
        if range.start >= end || range.end <= start {
            return false;
        }
        *range = range.start.max(start) - start + prefix.len()
            ..range.end.min(end) - start + prefix.len();
        true
    });
    RowLabel {
        text: format!("{prefix}{}{suffix}", &sql[start..end]).into(),
        ranges,
    }
}

/// Every statement this profile has run, newest first, each with when it last
/// ran and how that went.
fn history_items(profile: &Profile) -> impl Iterator<Item = Item> + '_ {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    profile
        .session
        .history
        .iter()
        .map(move |entry| history_item(entry, now))
}

fn history_item(entry: &HistoryEntry, now: u64) -> Item {
    Item::new(
        history_label(&entry.sql),
        icon::HISTORY,
        Command::RecallStatement(entry.sql.clone()),
    )
    .mono()
    .scope(Scope::History)
    .hint(history_hint(entry, now))
    .ran(Ran::of(entry))
}

/// Keep `one_line`'s search text without allocating a word list and a
/// second statement for rows already separated by single spaces.
fn history_label(sql: &SharedString) -> SharedString {
    let mut space = true;
    for ch in sql.chars() {
        if ch.is_whitespace() && (ch != ' ' || space) {
            return one_line(sql).into();
        }
        space = ch == ' ';
    }
    if space {
        sql.trim_end().into()
    } else {
        sql.clone()
    }
}

/// A run, at a glance: when, what it came to, and how long it took. Empty for
/// a statement from before runs were timed, which has none of the three.
fn history_hint(entry: &HistoryEntry, now: u64) -> String {
    let outcome = if entry.error.is_some() {
        Some(crate::i18n::t("status.tx_failed").to_string())
    } else if entry.cancelled {
        Some(crate::i18n::t("palette.cancelled").to_string())
    } else if let Some(rows) = entry.rows {
        Some(match rows {
            1 => crate::i18n::t("palette.1_row").to_string(),
            rows => crate::i18n::tf(
                "palette.rows",
                &[("group_thousands_rows", &(group_thousands(rows)))],
            ),
        })
    } else {
        entry.affected.map(|affected| {
            crate::i18n::tf(
                "palette.affected",
                &[("group_thousands_affected", &(group_thousands(affected)))],
            )
        })
    };
    let capped = (entry.capped && entry.error.is_none())
        .then(|| crate::i18n::t("palette.capped").to_string());
    [
        entry.at.map(|at| ago(at, now)),
        outcome,
        capped,
        entry.ms.map(took),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// How long before `now` a run started, coarser the further back it was.
///
/// ponytail: past a week it is the date in UTC, since `time` is built here
/// without the local offset; a run near midnight can read a day off. Enable
/// `local-offset` (or ask the platform) if that is ever noticed.
fn ago(at: u64, now: u64) -> String {
    const MINUTE: u64 = 60_000;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let since = now.saturating_sub(at);
    match since {
        _ if since < MINUTE => crate::i18n::t("palette.just_now").to_string(),
        _ if since < HOUR => {
            crate::i18n::tf("palette.m_ago", &[("since_minute", &(since / MINUTE))])
        }
        _ if since < DAY => crate::i18n::tf("palette.h_ago", &[("since_hour", &(since / HOUR))]),
        _ if since < 2 * DAY => crate::i18n::t("palette.yesterday").to_string(),
        _ if since < 7 * DAY => crate::i18n::tf("palette.d_ago", &[("since_day", &(since / DAY))]),
        _ => {
            let date = |ms: u64| {
                time::OffsetDateTime::from_unix_timestamp((ms / 1_000) as i64)
                    .map(|moment| moment.date())
                    .ok()
            };
            match (date(at), date(now)) {
                (Some(then), Some(today)) => {
                    let month = &then.month().to_string()[..3];
                    match then.year() == today.year() {
                        true => format!("{month} {}", then.day()),
                        false => format!("{month} {}, {}", then.day(), then.year()),
                    }
                }
                _ => format!("{}d ago", since / DAY),
            }
        }
    }
}

/// A run's duration in the unit it is read in: milliseconds for the quick
/// ones, seconds to one place, then minutes.
fn took(ms: u64) -> String {
    match ms {
        _ if ms < 1_000 => format!("{ms} ms"),
        _ if ms < 60_000 => format!("{:.1} s", ms as f64 / 1_000.),
        _ if ms < 3_600_000 => format!("{}m {}s", ms / 60_000, ms % 60_000 / 1_000),
        _ => format!("{}h {}m", ms / 3_600_000, ms % 3_600_000 / 60_000),
    }
}

/// Every family the text system can resolve, for one slot.
///
/// The leading-dot names are dropped: those are the platform's own internal
/// faces and gpui's aliases, and a row nobody should pick is a row to read
/// past. Sorted, because the unfiltered list is the list in the order it was
/// built and an install has hundreds of families in it.
///
/// ponytail: every row is drawn in the chrome face, and nothing here knows
/// which families are monospaced -- so a face is picked by name, and the grid
/// slot will take a proportional one. Render each label in its own family and
/// filter the grid's list by advance width if picking blind starts to cost.
fn font_items(slot: FontSlot, cx: &App) -> Vec<Item> {
    font_items_from(
        slot,
        fonts(cx).family(slot),
        cx.text_system().all_font_names(),
    )
}

/// The default first, by name, so getting back to it does not mean
/// remembering which of the hundreds of families it was.
fn font_items_from(slot: FontSlot, current: &str, mut names: Vec<String>) -> Vec<Item> {
    let default = Fonts::default().family(slot).to_string();
    names.sort();
    names.dedup();
    let families = names
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .map(|name| {
            let selected = name == current;
            Item::new(name.clone(), icon::FONT, Command::SetFont(slot, name)).current(selected)
        });
    std::iter::once(Item::new(
        crate::i18n::tf("palette.default", &[("default", &default)]),
        icon::RESET,
        Command::SetFont(slot, default),
    ))
    .chain(families)
    .collect()
}

/// The theme a theme list marks as picked, and opens on: the one on screen,
/// or the one worn on the side the list picks for, which may be the side the
/// system is not on.
pub(crate) fn picked_theme<'a>(
    workspace: &'a Workspace,
    side: Option<Appearance>,
    cx: &App,
) -> &'a str {
    match side {
        Some(side) => workspace.settings.theme_for(side),
        None => theme(cx).name,
    }
}

fn on_side(side: Option<Appearance>, candidate: &Theme) -> bool {
    side.is_none_or(|side| candidate.appearance == side)
}

pub(crate) fn listed_themes(side: Option<Appearance>) -> impl Iterator<Item = Theme> {
    Theme::all()
        .into_iter()
        .filter(move |candidate| on_side(side, candidate))
}

/// Every theme [`listed_themes`] lists, the one picked marked the way the
/// font list marks its family. The ways to import one follow under their own
/// header, so the list opens on a theme and reads as themes first.
fn theme_items(side: Option<Appearance>, picked: &str, system_colors: bool) -> Vec<Item> {
    let automatic = Item::new(
        crate::i18n::t("palette.match_system_colors"),
        icon::THEME,
        Command::MatchSystemColors,
    )
    .hint(crate::i18n::t("palette.use_the_desktop_accent"))
    .current(system_colors)
    .group(Group::Named(crate::i18n::t("palette.themes")));
    let files = user::files();
    let themes = listed_themes(side).map(|candidate| {
        let current = !system_colors && candidate.name == picked;
        let file = files
            .iter()
            .find(|file| file.name == candidate.name && user::is_imported(candidate.name));
        let hint = match (file.map(user::ThemeFile::linked), current) {
            (Some(true), true) => crate::i18n::t("palette.linked_current"),
            (Some(true), false) => crate::i18n::t("palette.linked"),
            (Some(false), true) => crate::i18n::t("palette.local_current"),
            (Some(false), false) => crate::i18n::t("connection_form.local"),
            (None, true) => crate::i18n::t("palette.language.current"),
            (None, false) => "",
        };
        Item::new(
            candidate.name,
            icon::THEME,
            Command::SetTheme(side, Box::new(candidate)),
        )
        .hint(hint)
        .selected(current)
        .group(Group::Named(crate::i18n::t("palette.themes")))
    });
    let imports = user::Source::ALL.into_iter().map(|source| {
        Item::new(
            crate::i18n::tf("palette.import_from", &[("source_name", &(source.name()))]),
            icon::PLUS,
            Command::BrowseThemes(source, side),
        )
        .group(Group::Named(crate::i18n::t("settings.button.import")))
    });
    let actions = [
        Item::new(
            crate::i18n::t("palette.import_theme_file"),
            icon::PLUS,
            Command::AddTheme(user::Add::Import),
        )
        .hint(crate::i18n::t("palette.copy_json_or_toml")),
        Item::new(
            crate::i18n::t("palette.link_palette_file_2"),
            icon::LINK,
            Command::LinkPalette,
        )
        .hint(crate::i18n::t("palette.follow_a_toml_file")),
        Item::new(
            crate::i18n::t("palette.open_themes_folder"),
            icon::FOLDER,
            Command::OpenThemesFolder,
        ),
    ];
    std::iter::once(automatic)
        .chain(themes)
        .chain(imports)
        .chain(
            actions
                .into_iter()
                .map(|item| item.group(Group::Named(crate::i18n::t("settings.button.import")))),
        )
        .collect()
}

fn theme_action_items(name: &'static str) -> Vec<Item> {
    let Some(file) = user::files().into_iter().find(|file| file.name == name) else {
        return vec![Item::new(
            crate::i18n::t("palette.open_themes_folder"),
            icon::FOLDER,
            Command::OpenThemesFolder,
        )];
    };
    let mut items = Vec::new();
    if file.can_rename() {
        items.push(Item::new(
            crate::i18n::t("palette.rename_2"),
            icon::RENAME,
            Command::NameTheme(file.clone()),
        ));
    }
    let (label, icon) = if file.linked() {
        (crate::i18n::t("palette.unlink"), icon::LINK)
    } else {
        (crate::i18n::t("palette.remove_4"), icon::DELETE)
    };
    items.push(Item::new(label, icon, Command::RemoveTheme(file)).tint(Some(ConnectionColor::Red)));
    items
}

fn theme_name_items(
    file: &user::ThemeFile,
    name: &str,
    naming: &Naming,
) -> (Vec<Item>, Option<String>) {
    if name.is_empty() {
        return (Vec::new(), None);
    }
    if let Err(reason) = file.validate_name(name) {
        return (Vec::new(), Some(reason));
    }
    let old = file.name;
    if name == old {
        return (
            Vec::new(),
            Some(crate::i18n::tf(
                "palette.type_a_new_name_for_2",
                &[("old", &old)],
            )),
        );
    }
    if naming
        .taken
        .iter()
        .any(|taken| taken != old && taken.eq_ignore_ascii_case(name))
    {
        return (
            Vec::new(),
            Some(crate::i18n::tf(
                "palette.a_theme_named_already_exists",
                &[("name", &name)],
            )),
        );
    }
    (
        vec![Item::new(
            crate::i18n::tf("palette.rename_to", &[("old", &old), ("name", &name)]),
            icon::RENAME,
            Command::RenameTheme(file.clone(), name.to_string()),
        )],
        None,
    )
}

fn language_items(current: Language) -> Vec<Item> {
    Language::ALL
        .into_iter()
        .map(|language| {
            let hint = if language == current {
                i18n::t("palette.language.current")
            } else {
                language.hint()
            };
            Item::new(
                language.label(),
                icon::SETTINGS,
                Command::SetLanguage(language),
            )
            .hint(hint)
            .selected(language == current)
            .group(Group::Named(i18n::t("settings.group.language")))
        })
        .collect()
}

pub(crate) fn listed_imports(
    source: user::Source,
    side: Option<Appearance>,
) -> impl Iterator<Item = (usize, &'static Theme)> {
    source
        .found()
        .iter()
        .enumerate()
        .filter(move |(_, candidate)| on_side(side, candidate))
}

/// Every theme one app has, without the app's name every one of them is
/// prefixed with, since the list is that app's alone. One already imported is
/// marked, since importing it again only writes the same file over itself.
fn import_items(source: user::Source, side: Option<Appearance>) -> Vec<Item> {
    listed_imports(source, side)
        .map(|(index, candidate)| {
            let label = candidate
                .name
                .split_once(": ")
                .map_or(candidate.name, |(_, name)| name);
            let hint = if user::is_imported(candidate.name) {
                crate::i18n::t("palette.imported")
            } else {
                ""
            };
            Item::new(
                label,
                icon::THEME,
                Command::ImportTheme(source, index, side),
            )
            .hint(hint)
        })
        .collect()
}

mod crumb;
pub(crate) use crumb::{Crumb, CrumbPicker};

/// The server's databases in the order it listed them, its own after the
/// user's, the one this connection is in marked the way the theme list marks
/// its theme.
fn database_items(profile: &Profile) -> Vec<Item> {
    let databases = &profile.databases;
    let engine = profile.config.engine();
    databases
        .names
        .iter()
        .map(|name| {
            let hint = if engine.is_system_database(name) {
                crate::i18n::t("palette.system")
            } else {
                ""
            };
            Item::new(
                name.clone(),
                icon::DATABASE,
                Command::SetDatabase(name.clone()),
            )
            .hint(hint)
            .current(databases.current.as_ref() == Some(name))
        })
        .collect()
}

/// Every engine, then every plugin, the one the connection form is set to
/// marked as current: a plugin's tile whatever dialect the form picked under it.
fn engine_items(workspace: &Workspace) -> Vec<Item> {
    let current = workspace.form.as_ref().map(|form| form.target());
    crate::db::Target::tiles(&workspace.plugins)
        .map(|target| {
            let picked = current.is_some_and(|current| target.is_tile_of(current));
            Item::new(target.label(), target.logo(), Command::SetTarget(target)).current(picked)
        })
        .collect()
}

/// Where [`engine_items`] lists the form's current engine, for the palette to
/// open on.
pub(crate) fn active_engine_row(workspace: &Workspace) -> Option<usize> {
    let current = workspace.form.as_ref()?.target();
    crate::db::Target::tiles(&workspace.plugins).position(|target| target.is_tile_of(current))
}

fn k8s_empty_status<T>(
    state: Option<&crate::connection_form::K8sDiscovery<T>>,
    loading: (String, String),
    fail_title: String,
    empty: (String, String),
    is_empty: impl FnOnce(&T) -> bool,
) -> Option<(String, String)> {
    use crate::connection_form::K8sDiscovery;
    match state {
        None | Some(K8sDiscovery::Loading) => Some(loading),
        Some(K8sDiscovery::Failed(error)) => Some((fail_title, error.clone())),
        Some(K8sDiscovery::Loaded(value)) if is_empty(value) => Some(empty),
        Some(K8sDiscovery::Loaded(_)) => None,
    }
}

fn k8s_status_for(mode: Mode, workspace: &Workspace, cx: &App) -> Option<(String, String)> {
    let Mode::K8s(picker) = mode else {
        return None;
    };
    let form = workspace.form.as_ref()?;
    if picker != K8sPicker::Context && form.k8s_namespace_key(cx).is_none() {
        return Some((
            crate::i18n::t("palette.cluster_required").into(),
            crate::i18n::t("palette.select_or_type_a_kube_context_in").into(),
        ));
    }
    match picker {
        K8sPicker::Context => k8s_empty_status(
            form.k8s_contexts_state(cx),
            (
                crate::i18n::t("palette.loading_kube_contexts").into(),
                crate::i18n::t("palette.reading_your_kubeconfig").into(),
            ),
            crate::i18n::t("palette.could_not_load_kube_contexts").into(),
            (
                crate::i18n::t("palette.no_kube_contexts_found").into(),
                crate::i18n::t("palette.check_your_kubeconfig_or_type_a_context").into(),
            ),
            |summary| summary.contexts.is_empty(),
        ),
        K8sPicker::Namespace => k8s_empty_status(
            form.k8s_namespaces_state(cx),
            (
                crate::i18n::t("palette.loading_namespaces").into(),
                crate::i18n::t("palette.asking_the_cluster_for_namespaces").into(),
            ),
            crate::i18n::t("palette.could_not_list_namespaces").into(),
            (
                crate::i18n::t("palette.no_namespaces_found").into(),
                crate::i18n::t("palette.type_a_namespace_in_the_form_directly").into(),
            ),
            Vec::is_empty,
        ),
        K8sPicker::Resource => {
            let noun = format!("{}s", form.k8s_resource_kind.prefix());
            k8s_empty_status(
                form.k8s_resources_state(cx),
                (
                    crate::i18n::tf("palette.loading", &[("noun", &noun)]),
                    crate::i18n::t("palette.fetching_resources_and_exposed_ports").into(),
                ),
                crate::i18n::tf("palette.could_not_list", &[("noun", &noun)]),
                (
                    crate::i18n::tf("palette.no_found", &[("noun", &noun)]),
                    crate::i18n::t("palette.type_a_resource_name_in_the_form").into(),
                ),
                Vec::is_empty,
            )
        }
    }
}

fn k8s_items(picker: K8sPicker, workspace: &Workspace, cx: &App) -> Vec<Item> {
    use crate::connection_form::K8sDiscovery;
    let Some(form) = workspace.form.as_ref() else {
        return Vec::new();
    };
    match picker {
        K8sPicker::Context => {
            let Some(K8sDiscovery::Loaded(summary)) = form.k8s_contexts_state(cx) else {
                return Vec::new();
            };
            summary
                .contexts
                .iter()
                .map(|ctx| {
                    let current = summary.current_context.as_deref() == Some(ctx.name.as_str());
                    let mut hint_parts = Vec::new();
                    if current {
                        hint_parts.push(i18n::t("palette.language.current"));
                    }
                    if let Some(ns) = &ctx.namespace {
                        hint_parts.push(ns.as_str());
                    }
                    if !ctx.cluster.is_empty() && ctx.cluster != ctx.name {
                        hint_parts.push(ctx.cluster.as_str());
                    }
                    let also = (!ctx.cluster.is_empty())
                        .then(|| ctx.cluster.clone())
                        .into_iter()
                        .collect();
                    Item::new(
                        ctx.name.clone(),
                        icon::PARTITIONED_TABLE,
                        Command::SetK8s(K8sChoice::Context(ctx.name.clone())),
                    )
                    .hint(hint_parts.join(" · "))
                    .also(also)
                })
                .collect()
        }
        K8sPicker::Namespace => {
            let Some(K8sDiscovery::Loaded(namespaces)) = form.k8s_namespaces_state(cx) else {
                return Vec::new();
            };
            let context_ns = form.k8s_default_namespace(cx);
            namespaces
                .iter()
                .map(|ns| {
                    let hint = if context_ns == Some(ns.as_str()) {
                        crate::i18n::t("palette.context_default")
                    } else {
                        ""
                    };
                    Item::new(
                        ns.clone(),
                        icon::SCHEMA,
                        Command::SetK8s(K8sChoice::Namespace(ns.clone())),
                    )
                    .hint(hint)
                })
                .collect()
        }
        K8sPicker::Resource => {
            let Some(K8sDiscovery::Loaded(resources)) = form.k8s_resources_state(cx) else {
                return Vec::new();
            };
            let mut items = Vec::new();
            for resource in resources {
                if resource.ports.is_empty() {
                    items.push(
                        Item::new(
                            resource.name.clone(),
                            icon::DIAGRAM,
                            Command::SetK8s(K8sChoice::Resource {
                                name: resource.name.clone(),
                                port: None,
                            }),
                        )
                        .hint(crate::i18n::t("palette.no_declared_ports")),
                    );
                    continue;
                }
                for port in &resource.ports {
                    let mut also = vec![port.port.to_string()];
                    if let Some(name) = &port.name {
                        also.push(name.clone());
                    }
                    items.push(
                        Item::new(
                            format!("{} : {}", resource.name, port.port),
                            icon::DIAGRAM,
                            Command::SetK8s(K8sChoice::Resource {
                                name: resource.name.clone(),
                                port: Some(port.port),
                            }),
                        )
                        .hint(port.name.as_deref().unwrap_or(""))
                        .also(also),
                    );
                }
            }
            items
        }
    }
}

pub(crate) fn active_k8s_row(workspace: &Workspace, picker: K8sPicker, cx: &App) -> Option<usize> {
    configured_k8s_item(workspace, picker, &k8s_items(picker, workspace, cx), cx)
}

fn configured_k8s_item(
    workspace: &Workspace,
    picker: K8sPicker,
    items: &[Item],
    cx: &App,
) -> Option<usize> {
    let form = workspace.form.as_ref()?;
    match picker {
        K8sPicker::Context => {
            let current = form.k8s_context.read(cx).value();
            items.iter().position(|item| item.label == current.trim())
        }
        K8sPicker::Namespace => {
            let current = form.effective_k8s_namespace(cx)?;
            items.iter().position(|item| item.label == current)
        }
        K8sPicker::Resource => {
            let resource = form.k8s_resource.read(cx).value();
            let resource = resource.trim();
            let port = form.k8s_port.read(cx).value().trim().parse::<u16>().ok();
            let mut first = None;
            for (index, item) in items.iter().enumerate() {
                if let Command::SetK8s(K8sChoice::Resource {
                    name,
                    port: exposed,
                }) = &item.command
                    && name == resource
                {
                    if *exposed == port {
                        return Some(index);
                    }
                    first.get_or_insert(index);
                }
            }
            first
        }
    }
}

/// Where [`schema_items`] lists the active schema, for the palette to open on.
pub(crate) fn active_schema_row(profile: &Profile, pick: SchemaPick) -> Option<usize> {
    schema_items(profile, pick)
        .iter()
        .position(|item| item.selected)
}

/// The catalog's schemas by name, the active one marked as the current
/// database is.
fn schema_items(profile: &Profile, pick: SchemaPick) -> Vec<Item> {
    let CatalogState::Loaded(catalog, _) = &profile.catalog else {
        return Vec::new();
    };
    let names = catalog
        .by_name()
        .into_iter()
        .map(|(_, schema)| &schema.name);
    let database = profile.listed_database();
    schema_items_from(
        names,
        profile.schema_in().as_deref(),
        database.as_deref(),
        pick,
    )
}

fn schema_items_from<'a>(
    names: impl Iterator<Item = &'a String>,
    active: Option<&str>,
    database: Option<&str>,
    pick: SchemaPick,
) -> Vec<Item> {
    names
        .map(|name| {
            let selected = active == Some(name.as_str());
            let hint = if selected {
                i18n::t("palette.active")
            } else {
                ""
            };
            let command = match pick {
                SchemaPick::Activate => Command::SetSchema(name.clone()),
                SchemaPick::Export => {
                    Command::ExportSchema(database.map(str::to_string), name.clone())
                }
            };
            Item::new(name.clone(), icon::SCHEMA, command)
                .hint(hint)
                .selected(selected)
        })
        .collect()
}

/// The row limit in force on the tab in front, and whose it is, where the
/// tab draws a menu for one: a query tab's toolbar, or a preview's status
/// bar while its rows are not loading.
pub(crate) fn row_limit_target(session: &Session) -> Option<(LimitTarget, Option<usize>)> {
    if let Some(tab) = session.active_query_tab() {
        return Some((LimitTarget::Query(tab.editor.entity_id()), tab.row_limit));
    }
    let tab = session.active_object()?;
    match &tab.body {
        ObjectBody::Board(studio) => studio.row_limit_target(),
        ObjectBody::Relation { limit, .. } if !session.running(session.active) => {
            Some((LimitTarget::Relation(tab.id), *limit))
        }
        _ => None,
    }
}

/// What the row limit menu offers, the limit in force marked current.
fn row_limit_items(session: &Session) -> Vec<Item> {
    let Some((_, limit)) = row_limit_target(session) else {
        return Vec::new();
    };
    let custom = limit.filter(|rows| !ROW_LIMITS.contains(rows));
    let custom_label = match custom {
        Some(rows) => crate::i18n::tf(
            "palette.custom",
            &[("value1", &(group_thousands(rows as u64)))],
        ),
        None => crate::i18n::t("row_limit.custom").to_string(),
    };
    std::iter::once(
        Item::new(
            crate::i18n::t("row_limit.no_limit"),
            icon::TABLE,
            Command::SetRowLimit(None),
        )
        .current(limit.is_none()),
    )
    .chain(ROW_LIMITS.into_iter().map(|rows| {
        Item::new(
            rows_label(rows),
            icon::TABLE,
            Command::SetRowLimit(Some(rows)),
        )
        .current(limit == Some(rows))
    }))
    .chain(std::iter::once(
        Item::new(custom_label, icon::RENAME, Command::CustomRowLimit).current(custom.is_some()),
    ))
    .collect()
}

/// Where [`row_limit_items`] lists the limit in force, for the palette to
/// open on.
pub(crate) fn active_row_limit_row(profile: &Profile) -> Option<usize> {
    row_limit_items(&profile.session)
        .iter()
        .position(|item| item.selected)
}

fn mode_icon(mode: sql::Mode) -> &'static str {
    match mode {
        sql::Mode::ReadOnly => icon::READ_ONLY,
        sql::Mode::ReadWrite => icon::READ_WRITE,
        sql::Mode::Full => icon::FULL_ACCESS,
    }
}

/// The welcome surface's verbs, and the connections when there are any:
/// what a palette can reach with no connection in front.
fn welcome_items(workspace: &Workspace) -> Vec<Item> {
    let overrides = &workspace.settings.custom_keybindings;
    let mut items = starting_items(workspace);
    items.extend(appearance_items(overrides));
    items.extend(agent_items(workspace));
    items.extend(workspace.update.iter().flat_map(update_items));
    items.extend(move_queries_item(workspace));
    if !workspace.profiles.is_empty() || !workspace.unavailable.is_empty() {
        items.extend(connection_items(workspace));
    }
    items
}

/// Every connection's, since the move takes them all, so it needs none in
/// front.
fn move_queries_item(workspace: &Workspace) -> Option<Item> {
    workspace.has_saved_queries().then(|| {
        command(
            crate::i18n::t("palette.move_saved_queries_to_a_folder"),
            icon::FOLDER,
            Command::MoveSavedQueries,
            QUERY,
        )
    })
}

/// The agent rows: the one that governs access, turning it on while this window
/// is not listening and the kill switch while it is, and the one that copies the
/// line registering DBDelve with Claude Code.
pub(crate) fn agent_items(workspace: &Workspace) -> Vec<Item> {
    let overrides = &workspace.settings.custom_keybindings;
    let access = if workspace.agent.bridge.is_none() {
        command(
            crate::i18n::t("palette.turn_agent_access_on"),
            icon::AGENT_VISIBLE,
            Command::TurnOnAgentAccess,
            AGENTS,
        )
    } else {
        with_chord(
            command(
                crate::i18n::t("palette.disconnect_agents_and_turn_access_off"),
                icon::AGENT_VISIBLE,
                Command::DisconnectAgents,
                AGENTS,
            ),
            "disconnect_agents",
            overrides,
        )
    };
    vec![
        access,
        command(
            crate::i18n::t("palette.copy_claude_code_registration"),
            icon::COPY,
            Command::CopyAgentRegistration,
            AGENTS,
        ),
    ]
}

/// The update's rows, as its pill offers them.
fn update_items(update: &update::Update) -> Vec<Item> {
    let version = &update.release.version;
    let channel = Channel::current();
    let name = channel.display_name();
    // As the titlebar's pill says it on a nightly, whose version is mostly a
    // date stamp.
    let release = match channel {
        Channel::Stable => format!("{name} {version}"),
        Channel::Nightly => crate::i18n::t("palette.the_new_nightly").to_string(),
    };
    let download = || {
        command(
            &crate::i18n::tf("palette.download", &[("release", &release)]),
            icon::LINK,
            Command::DownloadUpdate(update.release.url.clone()),
            WINDOW,
        )
    };
    match &update.state {
        update::State::Ready(_) => vec![command(
            &crate::i18n::tf("palette.update_to_and_restart", &[("release", &release)]),
            icon::REFRESH,
            Command::InstallUpdate,
            WINDOW,
        )],
        update::State::Failed(..) => vec![
            command(
                &crate::i18n::tf("palette.try_updating_to_again", &[("release", &release)]),
                icon::REFRESH,
                Command::InstallUpdate,
                WINDOW,
            ),
            download(),
        ],
        update::State::Superseded(installed) => vec![command(
            &crate::i18n::tf(
                "palette.restart_to_finish_updating_to",
                &[("name", &name), ("version", &version)],
            ),
            icon::REFRESH,
            Command::RestartIntoUpdate(installed.clone()),
            WINDOW,
        )],
        update::State::Link | update::State::Running(_) => vec![download()],
    }
}

fn command(label: &str, icon: &'static str, command: Command, group: &'static str) -> Item {
    Item::new(label, icon, command).group(Group::Named(group))
}

fn with_chord(item: Item, id: &str, overrides: &HashMap<String, String>) -> Item {
    item.keys(chord_for(id, overrides))
}

/// New connection, a data file opened in DuckDB, New project, and the
/// imports this machine has something to import from.
fn starting_items(workspace: &Workspace) -> Vec<Item> {
    let overrides = &workspace.settings.custom_keybindings;
    let mut items = vec![
        with_chord(
            command(
                crate::i18n::t("palette.crumb.new_connection"),
                icon::PLUS,
                Command::NewConnection,
                CONNECTION,
            ),
            "new_connection",
            overrides,
        ),
        command(
            crate::i18n::t("palette.open_data_file_csv_excel_parquet_json"),
            icon::TABLE,
            Command::OpenDataFiles,
            CONNECTION,
        ),
        with_chord(
            command(
                crate::i18n::t("palette.new_project"),
                icon::ADD_TO_PROJECT,
                Command::NewProject,
                CONNECTION,
            ),
            "new_project",
            overrides,
        ),
    ];
    if workspace.stable_connections > 0 {
        items.push(command(
            crate::i18n::t("palette.import_from_dbdelve"),
            icon::PLUS,
            Command::ImportFromStable,
            CONNECTION,
        ));
    }
    if workspace.pending_cleanup_count() > 0 {
        items.push(command(
            crate::i18n::t("palette.show_pending_aws_session_cleanup"),
            icon::REFRESH,
            Command::ShowSsmCleanup,
            CONNECTION,
        ));
    }
    items.extend(import_connection_items(overrides));
    items
}

fn import_connection_items(overrides: &HashMap<String, String>) -> Vec<Item> {
    [
        (
            Source::DBeaver,
            crate::i18n::t("palette.import_connections_from_dbeaver"),
            "import_dbeaver",
        ),
        (
            Source::TablePlus,
            crate::i18n::t("palette.import_connections_from_tableplus"),
            "import_tableplus",
        ),
    ]
    .into_iter()
    .filter(|(source, ..)| source.found())
    .map(|(source, label, id)| {
        with_chord(
            command(
                label,
                icon::PLUS,
                Command::ImportConnections(source),
                CONNECTION,
            ),
            id,
            overrides,
        )
    })
    .collect()
}

/// The theme and font lists, Settings, the CSV options and the Help menu's
/// commands: the app-wide rows, listed with a connection in front or none.
fn appearance_items(overrides: &HashMap<String, String>) -> Vec<Item> {
    let mut items = vec![
        with_chord(
            command(
                i18n::t("palette.command.select_theme"),
                icon::THEME,
                Command::SelectTheme,
                APPEARANCE,
            ),
            "cycle_theme",
            overrides,
        ),
        command(
            i18n::t("palette.command.select_language"),
            icon::SETTINGS,
            Command::SelectLanguage,
            APPEARANCE,
        ),
    ];
    for (label, slot) in [
        (i18n::t("palette.command.chrome_font"), FontSlot::Chrome),
        (i18n::t("palette.command.editor_font"), FontSlot::Editor),
        (i18n::t("palette.command.grid_font"), FontSlot::Grid),
    ] {
        items.push(command(
            label,
            icon::FONT,
            Command::PickFont(slot),
            APPEARANCE,
        ));
    }
    items.push(with_chord(
        command(
            i18n::t("settings.title"),
            icon::SETTINGS,
            Command::OpenSettings,
            WINDOW,
        ),
        "open_settings",
        overrides,
    ));
    // Set before there is anything to export, so never only over a result.
    items.push(command(
        crate::i18n::t("palette.export_csv_options"),
        icon::SAVE,
        Command::CsvExportOptions,
        RESULTS,
    ));
    items.extend(help_items(overrides));
    items
}

const QUERY: &str = "Query";
const ROWS: &str = "Rows";
const CELL: &str = "Cell";
const EDITS: &str = "Edits";
const RESULTS: &str = "Results";
const TAB: &str = "Tab";
const SIDEBAR: &str = "Sidebar";
const CONNECTION: &str = "Connection";
const AGENTS: &str = "Agents";
const PROJECT: &str = "Project";
const APPEARANCE: &str = "Appearance";
const WINDOW: &str = "Window";
const HELP: &str = "Help";

/// The verbs, filtered to the ones that mean something from where the user is
/// standing. A palette that lists what it cannot do is a palette to read past.
/// Found by the group's name too, which no row is otherwise matched on.
fn help_items(overrides: &HashMap<String, String>) -> Vec<Item> {
    let words = || {
        ["help", "log", "logs", "bug", "report", "diagnostics"]
            .map(String::from)
            .to_vec()
    };
    vec![
        with_chord(
            command(
                crate::i18n::t("palette.copy_diagnostics"),
                icon::COPY,
                Command::CopyDiagnostics,
                HELP,
            )
            .also(words()),
            "copy_diagnostics",
            overrides,
        ),
        with_chord(
            command(
                crate::i18n::t("palette.open_logs_folder"),
                icon::FOLDER,
                Command::OpenLogsFolder,
                HELP,
            )
            .also(words()),
            "open_logs_folder",
            overrides,
        ),
        with_chord(
            command(
                crate::i18n::t("settings.row.check_for_updates.title"),
                icon::REFRESH,
                Command::CheckForUpdates,
                HELP,
            )
            .also(
                ["help", "update", "upgrade", "release", "version"]
                    .map(String::from)
                    .to_vec(),
            ),
            "check_for_updates",
            overrides,
        ),
        with_chord(
            command(
                &crate::i18n::tf("menu.about", &[("app", &Channel::current().display_name())]),
                icon::INFO,
                Command::About,
                HELP,
            )
            .also(["help", "version", "info"].map(String::from).to_vec()),
            "about",
            overrides,
        ),
    ]
}

fn command_items(workspace: &Workspace, profile: &Profile, cx: &App) -> Vec<Item> {
    let session = &profile.session;
    // Every cap here is the chord the action actually holds, so a rebind shows
    // up in the palette rather than only in settings.
    let overrides = &workspace.settings.custom_keybindings;
    let bound = |item: Item, id: &str| with_chord(item, id, overrides);
    let runnable = session.editor(session.active).is_some();
    let mut items = vec![bound(
        command(
            crate::i18n::t("toolbar.new_query"),
            icon::SCRATCH_QUERY,
            Command::NewQuery,
            QUERY,
        ),
        "new_query",
    )];
    if profile.config.engine().syntax() == Syntax::Sql {
        items.push(bound(
            command(
                crate::i18n::t("palette.open_sql_file"),
                icon::SCRATCH_QUERY,
                Command::OpenSqlFiles,
                QUERY,
            ),
            "open_sql_files",
        ));
    }

    if runnable {
        items.push(bound(
            command(
                crate::i18n::t("palette.run_query"),
                icon::RUN,
                Command::RunQuery,
                QUERY,
            ),
            "run_query",
        ));
        // Offered only in the modes this engine has: SQLite cannot report what
        // a run actually cost, and a row that can only produce an error is a
        // row to read past.
        let engine = profile.config.engine();
        items.extend(
            ExplainMode::ALL
                .into_iter()
                .filter(|mode| engine.explain_prefix(*mode).is_some())
                .map(|mode| {
                    let item =
                        command(mode.label(), icon::PLAN, Command::ExplainQuery(mode), QUERY);
                    match mode {
                        ExplainMode::Plan => bound(item, "explain_query"),
                        ExplainMode::Analyze => item,
                    }
                }),
        );
        items.push(bound(
            command(
                crate::i18n::t("palette.format_query"),
                icon::STRUCTURE,
                Command::FormatQuery,
                QUERY,
            ),
            "format_query",
        ));
        if let Some(tab) = session.active_query_tab()
            && tab.flips_to_plan()
        {
            items.push(match tab.plan_shown().is_some() {
                true => command(
                    crate::i18n::t("palette.show_data"),
                    icon::TABLE,
                    Command::ShowPlan(false),
                    QUERY,
                ),
                false => command(
                    crate::i18n::t("palette.show_plan"),
                    icon::PLAN,
                    Command::ShowPlan(true),
                    QUERY,
                ),
            });
        }
        if session
            .active_query_tab()
            .is_some_and(|tab| tab.plan_shown().is_some())
        {
            items.push(bound(
                command(
                    crate::i18n::t("palette.copy_plan"),
                    icon::COPY,
                    Command::CopyPlan,
                    QUERY,
                ),
                "copy_plan",
            ));
        }
        items.push(bound(
            command(
                crate::i18n::t("toolbar.save"),
                icon::SAVE,
                Command::SaveQuery,
                QUERY,
            ),
            "save_query",
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.save_as"),
                icon::SAVE,
                Command::SaveQueryAs,
                QUERY,
            ),
            "save_query_as",
        ));
    }

    if session
        .active_results()
        .is_some_and(|results| !results.read(cx).delegate().columns().is_empty())
    {
        items.push(command(
            crate::i18n::t("palette.new_dashboard_from_these_rows"),
            icon::CHART,
            Command::NewDashboard,
            RESULTS,
        ));
    }
    items.push(command(
        crate::i18n::t("palette.saved_dashboards"),
        icon::CHART,
        Command::SavedDashboards,
        CONNECTION,
    ));

    // Where the status bar offers its Cancel: a run in flight, or a count.
    let counting = session.active_object().is_some_and(|tab| {
        matches!(
            tab.body,
            ObjectBody::Relation {
                count: RowCount::Counting { .. },
                ..
            }
        )
    });
    if session.running(session.active) || counting {
        items.push(bound(
            command(
                crate::i18n::t("palette.cancel_query"),
                icon::CLOSE,
                Command::CancelQuery,
                QUERY,
            ),
            "cancel_query",
        ));
    }

    items.extend(move_queries_item(workspace));

    // Not gated on a query tab: a saved query need not be open to be deleted.
    if !session.saved_queries.is_empty() {
        items.push(command(
            crate::i18n::t("palette.delete_saved_query"),
            icon::DELETE,
            Command::PickQueryToDelete,
            QUERY,
        ));
    }

    // Not gated on the query tab being in front: recalling a statement brings
    // it forward, which is where the statement is going anyway.
    if !session.history.is_empty() {
        items.push(command(
            crate::i18n::t("palette.query_history"),
            icon::HISTORY,
            Command::QueryHistory,
            QUERY,
        ));
    }

    // A query's rows that are written back to, which take a new row on every
    // engine that takes inserts, and a deleted one where the engine deletes
    // them there as well as on a relation's.
    if session.active_query_tab().is_some() {
        if let Some((_, table, _)) = session.query_insert_target(profile.config.target(), cx) {
            items.push(command(
                &crate::i18n::tf("palette.insert_in", &[("table", &table)]),
                icon::PLUS,
                Command::NewRow,
                ROWS,
            ));
        }
        if profile.config.target().edits_query_rows() && workspace.nameable_rows(cx) == 1 {
            items.push(command(
                crate::i18n::t("palette.delete_row"),
                icon::DELETE,
                Command::DeleteRow,
                ROWS,
            ));
        }
    }

    if let Some(tab) = session.active_object() {
        // Once read: before that there is nothing drawn to write out.
        if let ObjectBody::Diagram { view, .. } = &tab.body
            && view.read(cx).keys_only().is_some()
        {
            items.push(command(
                crate::i18n::t("palette.copy_diagram_as_mermaid"),
                icon::COPY,
                Command::CopyDiagramMermaid,
                TAB,
            ));
            items.extend(DiagramFile::ALL.into_iter().map(|file| {
                command(
                    &crate::i18n::tf(
                        "palette.export_diagram_as",
                        &[("file_label", &(file.label()))],
                    ),
                    icon::EXPORT,
                    Command::ExportDiagram(file),
                    TAB,
                )
            }));
        }
        if let ObjectBody::Structure {
            structure, grid, ..
        } = &tab.body
        {
            items.push(bound(
                command(
                    crate::i18n::t("palette.show_data"),
                    icon::TABLE,
                    Command::ShowStructure(false),
                    TAB,
                ),
                "toggle_structure",
            ));
            // The chips above the structure, less the one already showing.
            if let StructureState::Loaded(structure) = structure {
                let shown = grid.read(cx).delegate().section();
                items.extend(
                    Section::ALL
                        .into_iter()
                        .filter(|section| *section != shown && section.offered(structure))
                        .map(|section| {
                            command(
                                &crate::i18n::tf(
                                    "palette.structure",
                                    &[("section_label", &(section.label()))],
                                ),
                                icon::STRUCTURE,
                                Command::ShowStructureSection(section),
                                TAB,
                            )
                        }),
                );
            }
            items.push(bound(
                command(
                    crate::i18n::t("palette.refresh_structure"),
                    icon::RUN,
                    Command::RefreshRelation(tab.id),
                    TAB,
                ),
                "refresh_relation",
            ));
        }
        if let ObjectBody::Relation {
            query,
            filter,
            filters,
            next_join,
            limit,
            offset,
            count,
            ..
        } = &tab.body
        {
            items.push(bound(
                command(
                    crate::i18n::t("palette.show_structure"),
                    icon::STRUCTURE,
                    Command::ShowStructure(true),
                    TAB,
                ),
                "toggle_structure",
            ));
            items.push(bound(
                command(
                    crate::i18n::t("palette.refresh_rows"),
                    icon::RUN,
                    Command::RefreshRelation(tab.id),
                    ROWS,
                ),
                "refresh_relation",
            ));
            // The same gates the pager buttons stand behind: forward only off
            // a full page, backwards only off a page that is not the first.
            if matches!(
                query,
                QueryState::Complete { rows, .. } if limit.is_some_and(|limit| *rows >= limit)
            ) {
                items.push(command(
                    crate::i18n::t("palette.next_page"),
                    icon::CHEVRON_RIGHT,
                    Command::NextPage,
                    ROWS,
                ));
            }
            if *offset > 0 {
                items.push(command(
                    crate::i18n::t("palette.previous_page"),
                    icon::CHEVRON_LEFT,
                    Command::PreviousPage,
                    ROWS,
                ));
            }
            if !count.answers(filter) {
                items.push(command(
                    crate::i18n::t("palette.count_rows"),
                    icon::TABLE,
                    Command::CountRows(tab.id),
                    ROWS,
                ));
            }
            items.push(command(
                crate::i18n::t("palette.filter_rows"),
                icon::SEARCH,
                Command::FilterRows,
                ROWS,
            ));
            // With no bar yet, Filter rows… adds the first.
            if !filters.is_empty() {
                items.push(bound(
                    command(
                        crate::i18n::t("palette.add_filter"),
                        icon::PLUS,
                        Command::AddFilter,
                        ROWS,
                    ),
                    "add_filter",
                ));
                items.push(bound(
                    command(
                        &crate::i18n::tf(
                            "palette.join_the_next_filter_with",
                            &[("next_join_toggled", &(next_join.toggled().as_str()))],
                        ),
                        icon::CHOOSE,
                        Command::ToggleNextJoin,
                        ROWS,
                    ),
                    "toggle_next_join",
                ));
            }
            // A row that would do nothing is worse than no row at all.
            if !filter.is_empty() {
                items.push(command(
                    crate::i18n::t("palette.clear_filter"),
                    icon::CLOSE,
                    Command::ClearFilter,
                    ROWS,
                ));
            }
            if tab.takes_inserts(profile.config.target()) && session.shows_table(cx) {
                items.push(command(
                    crate::i18n::t("palette.insert"),
                    icon::PLUS,
                    Command::NewRow,
                    ROWS,
                ));
            }
            if workspace.importable_object(cx).is_some() {
                items.push(command(
                    &crate::i18n::tf("palette.import_rows_into", &[("tab_name", &tab.name)]),
                    icon::PLUS,
                    Command::ImportRows,
                    ROWS,
                ));
                items.push(bound(
                    command(
                        &crate::i18n::tf(
                            "palette.import_rows_into_from_clipboard",
                            &[("tab_name", &tab.name)],
                        ),
                        icon::PLUS,
                        Command::ImportRowsFromClipboard,
                        ROWS,
                    ),
                    "import_rows_from_clipboard",
                ));
            }
            // Only on a row dbdelve can name by its primary key -- the same
            // condition that makes a cell of it editable.
            // In a Draft view the gesture marks the row, or removes an added
            // one; it deletes nothing until the draft is applied.
            if workspace.has_markable_row(cx) {
                items.push(command(
                    crate::i18n::t("palette.mark_row_for_deletion"),
                    icon::DELETE,
                    Command::DeleteRow,
                    ROWS,
                ));
            } else {
                let label = match workspace.nameable_rows(cx) {
                    0 => None,
                    1 => Some(crate::i18n::t("palette.delete_row").to_string()),
                    n => Some(crate::i18n::tf("palette.delete_rows", &[("n", &n)])),
                };
                if let Some(label) = label {
                    items.push(command(&label, icon::DELETE, Command::DeleteRow, ROWS));
                }
            }
        }
        if let Some(ObjectKind::Relation(kind)) = tab.kind
            && matches!(
                tab.body,
                ObjectBody::Relation { .. } | ObjectBody::Structure { .. }
            )
            && crate::workspace::drawn_in_diagrams(kind)
            && profile.draws_diagrams()
            && tab.database.is_none()
            && profile.connection().is_some()
        {
            items.push(command(
                &crate::i18n::tf("palette.show_in_diagram", &[("tab_name", &tab.name)]),
                icon::DIAGRAM,
                Command::ShowDiagram {
                    database: tab.database.clone(),
                    schema: tab.schema.clone(),
                    centre: Some(tab.name.clone()),
                },
                TAB,
            ));
        }
        // The explorer's menu for this relation, clipboard and all.
        if let Some(ObjectKind::Relation(kind)) = tab.kind {
            items.extend(
                crate::explorer::relation_copies(
                    profile.config.target(),
                    &tab.schema,
                    &tab.name,
                    kind,
                )
                .into_iter()
                .flatten()
                .map(|(label, text)| {
                    let copies = match text {
                        Some(text) => Command::CopyText(text),
                        None => Command::CopyDdl,
                    };
                    command(label, icon::COPY, copies, TAB).detail(tab.name.clone())
                }),
            );
        }
        items.push(bound(
            command(
                crate::i18n::t("palette.close_tab"),
                icon::CLOSE,
                Command::CloseObject(tab.id),
                TAB,
            ),
            "close_tab",
        ));
    }

    // What the sidebar's menu offers on the node selected there, from the
    // same list; each row carries the node it was built for.
    let selection = match workspace.view_mode() {
        ViewMode::Complex => workspace.selected_nodes(cx),
        ViewMode::Simple => Vec::new(),
    };
    if selection.len() > 1 {
        let header = selection_header(&selection.iter().map(|node| node.kind).collect::<Vec<_>>());
        items.extend(
            workspace
                .selection_offers(&selection)
                .into_iter()
                .map(|action| {
                    let icon = match action {
                        SelectionAction::OpenAll => icon::BROWSE,
                        SelectionAction::CopyNames | SelectionAction::CopyDdl => icon::COPY,
                        SelectionAction::ShowDdl => icon::STRUCTURE,
                        SelectionAction::Pin => icon::PIN,
                        SelectionAction::Refresh => icon::REFRESH,
                    };
                    command(
                        action.label(),
                        icon,
                        Command::SelectionAction(action),
                        SIDEBAR,
                    )
                    .detail(header.clone())
                }),
        );
    } else if let Some(node) = workspace.selected_node(cx)
        && let Some((target, filterable, connected)) = workspace
            .profiles
            .iter()
            .find(|found| found.id == node.profile)
            .map(|found| {
                (
                    found.config.target(),
                    found.offers_filter(),
                    found.connection().is_some(),
                )
            })
    {
        items.extend(
            node_actions(node.kind, &node.name, target)
                .into_iter()
                .chain(workspace.table_maintenance(&node))
                // The profile's own `Filter databases…` runs the same
                // command where the node is the profile in front: listed
                // once, as that one, which carries the count.
                .filter(|action| match action {
                    NodeAction::FilterDatabases => filterable && node.profile != profile.id,
                    NodeAction::ServerReport(_) => connected && node.profile != profile.id,
                    NodeAction::FilterTables => workspace.table_scope_of(&node).is_some(),
                    _ => true,
                })
                .map(|action| {
                    let icon = match action {
                        NodeAction::Maintenance { .. } => icon::SETTINGS,
                        NodeAction::NewQueryHere => icon::PLUS,
                        NodeAction::CopyName(_) | NodeAction::CopyDdl => icon::COPY,
                        NodeAction::DuplicateTable | NodeAction::CopyTableTo => icon::COPY,
                        NodeAction::ShowDdl => icon::STRUCTURE,
                        NodeAction::ShowGrants => icon::SHIELD,
                        NodeAction::Refresh => icon::REFRESH,
                        NodeAction::FilterDatabases => icon::DATABASE,
                        NodeAction::FilterTables => icon::TABLE,
                        NodeAction::ServerReport(_) => icon::SCRATCH_QUERY,
                    };
                    let detail = if matches!(action, NodeAction::Maintenance { .. }) {
                        crate::i18n::tf("palette.table_maintenance", &[("node_name", &node.name)])
                    } else {
                        node.name.clone()
                    };
                    command(
                        action.label(),
                        icon,
                        Command::NodeAction(node.clone(), action),
                        SIDEBAR,
                    )
                    .detail(detail)
                }),
        );
    }

    if let Some((_, limit)) = row_limit_target(session) {
        items.push(
            command(
                crate::i18n::t("palette.set_row_limit"),
                icon::TABLE,
                Command::PickRowLimit,
                ROWS,
            )
            .hint(limit.map_or_else(
                || crate::i18n::t("row_limit.no_limit").to_string(),
                rows_label,
            )),
        );
    }

    let (at, len) = match workspace.pane() {
        Some(pane) => (
            pane.tabs.iter().position(|view| view == &pane.selected),
            pane.tabs.len(),
        ),
        None => {
            let strip = session.strip_tabs();
            (
                strip.iter().position(|tab| *tab == session.active),
                strip.len(),
            )
        }
    };
    if let Some(at) = at {
        if at > 0 {
            items.push(bound(
                command(
                    crate::i18n::t("palette.move_tab_left"),
                    icon::CHEVRON_LEFT,
                    Command::MoveTabLeft,
                    TAB,
                ),
                "move_tab_left",
            ));
        }
        if at + 1 < len {
            items.push(bound(
                command(
                    crate::i18n::t("palette.move_tab_right"),
                    icon::CHEVRON_RIGHT,
                    Command::MoveTabRight,
                    TAB,
                ),
                "move_tab_right",
            ));
        }
    }

    // Wherever the user is standing: the export runs apart from every tab.
    if session.exporting.is_some() {
        items.push(command(
            crate::i18n::t("palette.cancel_export"),
            icon::CLOSE,
            Command::CancelExport,
            RESULTS,
        ));
    }

    // Only over a grid that has a result set behind it. A surface that has run
    // nothing has nothing to write out.
    if workspace.has_results(cx) {
        items.push(bound(
            command(
                crate::i18n::t("palette.go_to_column"),
                icon::STRUCTURE,
                Command::GoToColumn,
                RESULTS,
            ),
            "go_to_column",
        ));
        items.push(command(
            crate::i18n::t("palette.export_results_to_file"),
            icon::SAVE,
            Command::ExportResults,
            RESULTS,
        ));
        items.push(command(
            crate::i18n::t("palette.copy_results_to_clipboard"),
            icon::COPY,
            Command::CopyResults(None),
            RESULTS,
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.copy_results_as_tsv"),
                icon::COPY,
                Command::CopyResults(Some(ExportFormat::Tsv)),
                RESULTS,
            ),
            "copy_results",
        ));
        let engine = profile.config.engine();
        let target = workspace.insert_target(cx);
        let selected = session.export_format().effective(engine, &target);
        for format in ExportFormat::ALL
            .into_iter()
            .filter(|format| format.offered_on(engine, &target) && *format != selected)
        {
            items.push(command(
                &crate::i18n::tf("palette.export_as", &[("format_label", &(format.label()))]),
                icon::SAVE,
                Command::SetExportFormat(format),
                RESULTS,
            ));
        }
    }

    // The switcher's chips, where it is drawn.
    if let Some(tab) = session.active_query_tab() {
        let chips = tab.switcher_chips();
        if !chips.is_empty() {
            items.push(bound(
                command(
                    crate::i18n::t("palette.next_result"),
                    icon::CHEVRON_RIGHT,
                    Command::NextResult,
                    RESULTS,
                ),
                "next_result",
            ));
            items.push(bound(
                command(
                    crate::i18n::t("palette.previous_result"),
                    icon::CHEVRON_LEFT,
                    Command::PreviousResult,
                    RESULTS,
                ),
                "previous_result",
            ));
        }
        if chips.contains(&None) {
            let label = match tab.switcher_selected() {
                Some(_) => crate::i18n::t("palette.show_messages"),
                None => crate::i18n::t("palette.show_result"),
            };
            items.push(bound(
                command(label, icon::HISTORY, Command::ToggleMessages, RESULTS),
                "show_messages",
            ));
        }
    }

    if workspace.has_active_cell(cx) {
        items.push(bound(
            command(
                crate::i18n::t("palette.copy_row"),
                icon::COPY,
                Command::CopyRow,
                RESULTS,
            ),
            "copy_row",
        ));
    }

    // The cell menu's own entries, offered where it offers them: on a grid
    // on screen, which a plan or the messages stand in front of.
    let grid_shown = session
        .active_query_tab()
        .is_none_or(|tab| tab.plan_shown().is_none() && !tab.messages_shown());
    let shown_grid = session
        .active_results()
        .filter(|_| grid_shown)
        .map(|results| results.read(cx).delegate());
    if let Some(grid) = shown_grid
        && let Some((row, col)) = grid.active()
        && let Some(name) = grid.columns().get(col).map(|column| column.name.clone())
    {
        let rows = match grid.copied_row_count() {
            0 | 1 => crate::i18n::t("palette.row"),
            _ => crate::i18n::t("palette.rows_2"),
        };
        let engine = profile.config.engine();
        for kind in FixedCopy::ALL
            .into_iter()
            .filter(|kind| kind.offered_on(engine))
        {
            let (shape, id) = match kind {
                FixedCopy::Text => ("text", "copy_rows_text"),
                FixedCopy::Csv => ("CSV", "copy_rows_csv"),
                FixedCopy::CsvWithHeader => (
                    crate::i18n::t("palette.csv_with_header"),
                    "copy_rows_csv_header",
                ),
                FixedCopy::Json => ("JSON", "copy_rows_json"),
                FixedCopy::InsertSql => (
                    crate::i18n::t("export.format.insert_sql"),
                    "copy_rows_insert",
                ),
            };
            items.push(bound(
                command(
                    &crate::i18n::tf("palette.copy_as", &[("rows", &rows), ("shape", &shape)]),
                    icon::COPY,
                    Command::CopyRows(kind),
                    RESULTS,
                ),
                id,
            ));
        }
        if grid.can_preview_key(row, col) {
            items.push(command(
                crate::i18n::t("key_preview.action"),
                icon::FOLLOW_KEY,
                Command::PreviewForeignKey,
                CELL,
            ));
        }
        if grid.follows_a_key(col) && grid.cell(row, col).is_some() {
            items.push(bound(
                command(
                    crate::i18n::t("palette.follow_foreign_key"),
                    icon::FOLLOW_KEY,
                    Command::FollowForeignKey,
                    CELL,
                ),
                "follow_foreign_key",
            ));
        } else if let Some(opens) = grid.opens(row) {
            items.push(bound(
                command(
                    &crate::i18n::tf("palette.open", &[("opens", &(opens))]),
                    icon::FOLLOW_KEY,
                    Command::FollowForeignKey,
                    CELL,
                ),
                "follow_foreign_key",
            ));
        }
        if grid.is_referenced(row, col) {
            items.push(bound(
                command(
                    crate::i18n::t("palette.show_references"),
                    icon::REFERENCED_BY,
                    Command::ShowReferences,
                    CELL,
                ),
                "show_references",
            ));
        }
        items.push(bound(
            command(
                &crate::i18n::tf("palette.sort_by", &[("name", &(name))]),
                icon::SORTABLE,
                Command::SortActiveColumn,
                RESULTS,
            ),
            "sort_active_column",
        ));
        if grid.columns().len() - grid.hidden_columns() > 1 {
            items.push(bound(
                command(
                    &crate::i18n::tf("palette.hide_column", &[("name", &(name))]),
                    icon::CLOSE,
                    Command::HideColumn,
                    RESULTS,
                ),
                "hide_column",
            ));
        }
        let pin = match grid.is_pinned(col) {
            true => crate::i18n::tf("palette.unpin_column", &[("name", &(name))]),
            false => crate::i18n::tf("palette.pin_column_to_the_left", &[("name", &(name))]),
        };
        items.push(bound(
            command(&pin, icon::CHEVRON_LEFT, Command::TogglePinColumn, RESULTS),
            "toggle_pin_column",
        ));
    }
    // The status bar's Server and Client, as the one that is not in force.
    if let Some(client) = crate::views::view_sorts_on_client(profile, cx) {
        let label = match client {
            true => crate::i18n::t("palette.sort_on_the_server"),
            false => crate::i18n::t("palette.sort_on_the_client"),
        };
        items.push(command(
            label,
            icon::SORTABLE,
            Command::SetViewSorting(!client),
            RESULTS,
        ));
    }
    // The status bar's edit modes: one row for each the view is not in.
    let edit_mode = crate::views::view_edit_mode(profile);
    if let Some(mode) = edit_mode {
        for other in crate::session::EditMode::offered(profile.config.target())
            .filter(|other| *other != mode)
        {
            items.push(command(
                &crate::i18n::tf("palette.edit_in_mode", &[("other_label", &(other.label()))]),
                icon::RENAME,
                Command::SetEditMode(other),
                RESULTS,
            ));
        }
    }
    // Not the active cell's: the columns come back whichever cell is ringed.
    if let Some(hidden) = shown_grid
        .map(|grid| grid.hidden_columns())
        .filter(|hidden| *hidden > 0)
    {
        items.push(bound(
            command(
                &crate::i18n::tf("palette.show_all_columns_hidden", &[("hidden", &hidden)]),
                icon::VIEW,
                Command::ShowAllColumns,
                RESULTS,
            ),
            "show_all_columns",
        ));
    }

    // Only where the ring is on a cell that can actually take one.
    if workspace.has_editable_cell(cx) {
        items.push(bound(
            command(
                crate::i18n::t("palette.set_cell_to_null"),
                icon::RENAME,
                Command::SetNull,
                CELL,
            ),
            "set_null",
        ));
        items.push(command(
            crate::i18n::t("palette.set_cell_to_empty"),
            icon::RENAME,
            Command::SetEmpty,
            CELL,
        ));
        // Offered on every editable cell rather than only where a default is
        // known. The palette is reached from anywhere and knows no column; the
        // cell menu is the surface that hides what would be refused.
        items.push(command(
            crate::i18n::t("palette.set_cell_to_default"),
            icon::RENAME,
            Command::SetDefault,
            CELL,
        ));
    }

    // Only where the active cell holds an edit to drop.
    if workspace.has_revertible_cell(cx) {
        items.push(command(
            crate::i18n::t("palette.revert_cell"),
            icon::RENAME,
            Command::RevertCell,
            CELL,
        ));
    }

    // Only while there is something to write back, for the reason the footer's
    // pair of buttons is conditional too.
    if workspace.has_pending_edits(cx) {
        items.push(command(
            crate::views::apply_label(edit_mode),
            icon::SAVE,
            Command::ApplyEdits,
            EDITS,
        ));
        items.push(command(
            crate::i18n::t("palette.discard_edits"),
            icon::DELETE,
            Command::DiscardEdits,
            EDITS,
        ));
        items.push(command(
            crate::i18n::t("palette.next_edit"),
            icon::CHEVRON_RIGHT,
            Command::NextEdit,
            EDITS,
        ));
        items.push(command(
            crate::i18n::t("palette.previous_edit"),
            icon::CHEVRON_LEFT,
            Command::PreviousEdit,
            EDITS,
        ));
    }

    if workspace.current_group_members().len() > 1 {
        items.push(bound(
            command(
                crate::i18n::t("palette.next_connection"),
                icon::DATABASE,
                Command::NextProfile,
                CONNECTION,
            ),
            "next_profile",
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.previous_connection"),
                icon::DATABASE,
                Command::PreviousProfile,
                CONNECTION,
            ),
            "previous_profile",
        ));
    }

    items.extend(starting_items(workspace));
    // The active connection's share of what the Connections scope offers
    // every connection on its row's actions, for whoever looks for the verb.
    let active = workspace.active.unwrap_or_default();
    items.push(bound(
        command(
            crate::i18n::t("palette.switch_connection"),
            icon::DATABASE,
            Command::SwitchConnection,
            CONNECTION,
        ),
        "switch_connection",
    ));
    items.push(bound(
        command(
            crate::i18n::t("menu.disconnect"),
            icon::DISCONNECT,
            Command::Disconnect,
            CONNECTION,
        ),
        "disconnect",
    ));
    items.push(command(
        crate::i18n::t("palette.crumb.edit_connection"),
        icon::RENAME,
        Command::EditConnection(active),
        CONNECTION,
    ));
    items.push(command(
        crate::i18n::t("palette.duplicate_connection"),
        icon::COPY,
        Command::DuplicateConnection(active),
        CONNECTION,
    ));
    items.push(if profile.agent_visible {
        command(
            crate::i18n::t("palette.hide_connection_from_agents"),
            icon::AGENT_VISIBLE,
            Command::HideFromAgents(active),
            CONNECTION,
        )
    } else {
        command(
            crate::i18n::t("palette.make_connection_visible_to_agents"),
            icon::AGENT_VISIBLE,
            Command::ShowToAgents(active),
            CONNECTION,
        )
    });
    if !workspace.projects.is_empty() {
        items.push(command(
            crate::i18n::t("palette.move_connection_to_a_project"),
            icon::ADD_TO_PROJECT,
            Command::ChooseProject(active),
            CONNECTION,
        ));
    }
    items.push(command(
        crate::i18n::t("palette.remove_connection_2"),
        icon::DELETE,
        Command::Confirm(Target::Connection(active)),
        CONNECTION,
    ));
    items.push(bound(
        command(
            crate::i18n::t("palette.cycle_access_level"),
            mode_icon(profile.mode.next()),
            Command::CycleMode,
            CONNECTION,
        ),
        "cycle_mode",
    ));
    for (mode, id) in sql::Mode::ALL.into_iter().zip([
        "set_mode_read_only",
        "set_mode_read_write",
        "set_mode_full",
    ]) {
        items.push(bound(
            command(
                &crate::i18n::tf("palette.access_level", &[("mode_label", &(mode.label()))]),
                mode_icon(mode),
                Command::SetMode(mode),
                CONNECTION,
            )
            .current(mode == profile.mode),
            id,
        ));
    }
    // As the titlebar's menu offers it: only once something was silenced.
    let silenced = profile
        .confirmed
        .iter()
        .map(|kind| kind.label())
        .chain(
            profile
                .confirmed_stale
                .then_some(crate::i18n::t("palette.stale_rows")),
        )
        .collect::<Vec<_>>();
    if !silenced.is_empty() {
        items.push(bound(
            command(
                &crate::i18n::tf(
                    "palette.reset_silenced_confirmations",
                    &[("silenced_join", &(silenced.join(", ")))],
                ),
                icon::RESET,
                Command::ResetConfirmations,
                CONNECTION,
            ),
            "reset_confirmations",
        ));
    }
    if !workspace.projects.is_empty() {
        items.push(command(
            crate::i18n::t("palette.crumb.rename_project"),
            icon::RENAME,
            Command::PickProject(ProjectVerb::Rename),
            PROJECT,
        ));
        items.push(command(
            crate::i18n::t("palette.crumb.delete_project"),
            icon::DELETE,
            Command::PickProject(ProjectVerb::Delete),
            PROJECT,
        ));
    }
    items.push(bound(
        command(
            crate::i18n::t("palette.refresh_schema"),
            icon::REFRESH,
            Command::RefreshConnection,
            CONNECTION,
        ),
        "refresh_connection",
    ));
    // For a socket that hangs rather than fails, which nothing else can tell
    // from a slow server. A refresh keeps the session; this is the way out of it.
    items.push(command(
        crate::i18n::t("palette.reconnect"),
        icon::DATABASE,
        Command::Reconnect,
        CONNECTION,
    ));
    const REPORTS: &str = "Server Reports";
    if profile.connection().is_some() {
        for report in profile.config.target().server_reports() {
            items.push(
                command(
                    report.label,
                    icon::SCRATCH_QUERY,
                    Command::ServerReport {
                        profile: profile.id.clone(),
                        generation: profile.generation,
                        report,
                    },
                    REPORTS,
                )
                .also(vec![REPORTS.into(), report.aliases.into()])
                .hint(crate::i18n::t("palette.open_sql")),
            );
        }
    }
    if profile.config.target().switches_database() {
        items.push(bound(
            command(
                crate::i18n::t("palette.select_database"),
                icon::DATABASE,
                Command::SelectDatabase,
                CONNECTION,
            ),
            "select_database",
        ));
    }
    if profile.draws_diagrams() && profile.connection().is_some() {
        items.extend(
            Workspace::diagram_schemas(profile)
                .into_iter()
                .map(|(database, schema)| {
                    let label = match &database {
                        Some(database) => crate::i18n::tf(
                            "palette.show_diagram_of_in",
                            &[("schema", &schema), ("database", &database)],
                        ),
                        None => crate::i18n::tf("palette.show_diagram_of", &[("schema", &schema)]),
                    };
                    command(
                        &label,
                        icon::DIAGRAM,
                        Command::ShowDiagram {
                            database,
                            schema,
                            centre: None,
                        },
                        CONNECTION,
                    )
                }),
        );
    }
    // Offered where there are databases to choose between, and omitted rather
    // than disabled where there are none.
    if profile.offers_filter() {
        // Only the count the tree draws, which simple mode and Show counts
        // off both leave out.
        let row = connection_row(&profile.id);
        let counted = (workspace.view_mode() == ViewMode::Complex
            && workspace.settings.show_counts)
            .then(|| {
                let shown = workspace.connections.counts.get(&row)?;
                let total = workspace.connections.totals.get(&row)?;
                Some(count_text(*shown, Some(*total)))
            })
            .flatten();
        let item = command(
            crate::i18n::t("palette.filter_databases"),
            icon::DATABASE,
            Command::FilterDatabases,
            CONNECTION,
        );
        items.push(match counted {
            Some(count) => item.hint(count),
            None => item,
        });
    }
    if let Some(scope) = workspace.front_table_scope() {
        // The schema row's count, as the tree draws it.
        // Under the database row only where the shape has schemas inside a
        // database.
        let under = (profile.config.target().levels() == crate::db::Levels::DatabaseThenSchema)
            .then_some(scope.database.as_deref())
            .flatten();
        let row = scoped_row(
            &profile.id,
            under,
            &crate::explorer::schema_row(&scope.schema),
        );
        let counted = (workspace.view_mode() == ViewMode::Complex
            && workspace.settings.show_counts)
            .then(|| {
                let shown = workspace.connections.counts.get(&row)?;
                let total = workspace.connections.totals.get(&row)?;
                Some(count_text(*shown, Some(*total)))
            })
            .flatten();
        let item = command(
            crate::i18n::t("palette.filter_tables"),
            icon::TABLE,
            Command::FilterTables,
            CONNECTION,
        );
        items.push(match counted {
            Some(count) => item.hint(count),
            None => item,
        });
    }
    if profile.config.target().picks_schema() {
        items.push(command(
            crate::i18n::t("palette.select_schema"),
            icon::PROJECT,
            Command::SelectSchema,
            CONNECTION,
        ));
    }
    for tool in crate::workspace::database_tools(profile) {
        items.push(
            command(
                tool.label(),
                icon::DATABASE,
                Command::DatabaseTool(tool),
                crate::i18n::t("palette.database_tools"),
            )
            .also(vec![crate::i18n::t("palette.database_tools").into()]),
        );
    }
    if profile.config.target().exports_schema().is_some() {
        items.push(command(
            crate::i18n::t("palette.export_schema_as_sql"),
            icon::SAVE,
            Command::PickSchemaToExport,
            CONNECTION,
        ));
    }
    items.extend(appearance_items(overrides));
    items.extend(agent_items(workspace));
    items.extend(workspace.update.iter().flat_map(update_items));
    if !profile.session.strip_tabs().is_empty() {
        items.push(bound(
            command(
                crate::i18n::t("palette.close_all_tabs"),
                icon::CLOSE,
                Command::CloseAllTabs,
                TAB,
            ),
            "close_all_tabs",
        ));
    }
    // One row rather than a Show/Hide pair: the palette is built from the
    // session, which does not know whether the column is folded.
    items.push(bound(
        command(
            crate::i18n::t("palette.toggle_sidebar"),
            icon::SIDEBAR,
            Command::ToggleSidebar,
            WINDOW,
        ),
        "toggle_sidebar",
    ));
    if workspace.settings.ai_features {
        items.push(bound(
            command(
                crate::i18n::t("palette.toggle_agent_panel"),
                icon::AGENT_VISIBLE,
                Command::ToggleAgentPanel,
                AGENTS,
            ),
            "toggle_agent_panel",
        ));
    }
    items.push(bound(
        command(
            crate::i18n::t("palette.focus_sidebar"),
            icon::SIDEBAR,
            Command::FocusSidebar,
            WINDOW,
        ),
        "focus_sidebar",
    ));
    if matches!(&profile.catalog, CatalogState::Loaded(catalog, _) if !catalog.schemas.is_empty()) {
        items.push(bound(
            command(
                crate::i18n::t("palette.expand_all_schemas"),
                icon::EXPAND_ALL,
                Command::ExpandAllSchemas,
                WINDOW,
            ),
            "expand_all_schemas",
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.collapse_all_schemas"),
                icon::COLLAPSE_ALL,
                Command::CollapseAllSchemas,
                WINDOW,
            ),
            "collapse_all_schemas",
        ));
    }
    if workspace.split.is_some() {
        use crate::tab_drag::Side;
        for (label, id, side) in [
            (
                crate::i18n::t("palette.focus_pane_left"),
                "focus_pane_left",
                Side::Left,
            ),
            (
                crate::i18n::t("palette.focus_pane_right"),
                "focus_pane_right",
                Side::Right,
            ),
            (
                crate::i18n::t("palette.focus_pane_up"),
                "focus_pane_up",
                Side::Up,
            ),
            (
                crate::i18n::t("palette.focus_pane_down"),
                "focus_pane_down",
                Side::Down,
            ),
        ] {
            items.push(bound(
                command(label, icon::SPLIT, Command::FocusPane(side), WINDOW),
                id,
            ));
        }
    }
    if session.is_open(session.active) {
        items.push(bound(
            command(
                crate::i18n::t("palette.split_right"),
                icon::SPLIT,
                Command::SplitRight,
                WINDOW,
            ),
            "split_right",
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.split_left"),
                icon::SPLIT,
                Command::SplitLeft,
                WINDOW,
            ),
            "split_left",
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.split_up"),
                icon::SPLIT_DOWN,
                Command::SplitUp,
                WINDOW,
            ),
            "split_up",
        ));
        items.push(bound(
            command(
                crate::i18n::t("palette.split_down"),
                icon::SPLIT_DOWN,
                Command::SplitDown,
                WINDOW,
            ),
            "split_down",
        ));
        if workspace.split.is_some() {
            items.push(bound(
                command(
                    crate::i18n::t("palette.hide_pane"),
                    icon::CLOSE,
                    Command::HidePane,
                    WINDOW,
                ),
                "hide_pane",
            ));
        }
        items.push(bound(
            command(
                crate::i18n::t("palette.toggle_split_screen"),
                icon::SPLIT,
                Command::ToggleSplit,
                WINDOW,
            ),
            "toggle_split",
        ));
    }
    if session.active_results().is_some() || session.active_object().is_some() {
        items.push(bound(
            command(
                crate::i18n::t("palette.focus_results"),
                icon::ROW_PANEL,
                Command::ToggleResultsFocus,
                WINDOW,
            ),
            "toggle_results_focus",
        ));
    }
    if matches!(session.active, Tab::Query(_)) {
        items.push(bound(
            command(
                crate::i18n::t("palette.toggle_results"),
                icon::RESULTS,
                Command::ToggleResults,
                WINDOW,
            ),
            "toggle_results",
        ));
    }
    items.push(bound(
        command(
            crate::i18n::t("palette.toggle_row_panel"),
            icon::ROW_PANEL,
            Command::ToggleRowPanel,
            WINDOW,
        ),
        "toggle_row_panel",
    ));
    items.push(bound(
        command(
            crate::i18n::t("palette.toggle_row_panel_edit_mode"),
            icon::EDIT,
            Command::ToggleRowEdit,
            WINDOW,
        ),
        "toggle_row_edit",
    ));
    if session.offers_result_views(cx) {
        let shown = session.shown_view(cx);
        for view in ResultView::ALL {
            if view == ResultView::Table || !session.offers(view, cx) {
                continue;
            }
            let to = match shown == view {
                true => ResultView::Table,
                false => view,
            };
            let item = command(
                &crate::i18n::tf("palette.show_results", &[("to_phrase", &(to.phrase()))]),
                to.icon(),
                Command::ShowResults(to),
                WINDOW,
            );
            items.push(match view.binding() {
                Some(binding) => bound(item, binding),
                None => item,
            });
        }
    }
    if matches!(session.active, Tab::Query(_)) {
        items.push(bound(
            command(
                crate::i18n::t("palette.reset_editor_zoom"),
                icon::SEARCH,
                Command::ResetEditorZoom,
                WINDOW,
            ),
            "reset_editor_zoom",
        ));
    }
    if session.import_rows.is_some() {
        items.retain(|item| beside_import(&item.command));
    }
    items
}

/// Whether `command` acts on the app or a connection rather than the tab the
/// import dialog covers, where it would act out of sight or open under it.
fn beside_import(command: &Command) -> bool {
    matches!(
        command,
        Command::SwitchProfile(_)
            | Command::SwitchConnection
            | Command::Disconnect
            | Command::EditConnection(_)
            | Command::DuplicateConnection(_)
            | Command::ChooseProject(_)
            | Command::Confirm(_)
            | Command::NextProfile
            | Command::PreviousProfile
            | Command::NewConnection
            | Command::NewProject
            | Command::PickProject(_)
            | Command::ImportConnections(_)
            | Command::ImportFromStable
            | Command::RefreshConnection
            | Command::Reconnect
            | Command::SelectTheme
            | Command::SelectLanguage
            | Command::SetLanguage(_)
            | Command::PickFont(_)
            | Command::OpenSettings
            | Command::ShowSsmCleanup
            | Command::ToggleSidebar
            | Command::CollapseAllSchemas
            | Command::ExpandAllSchemas
            | Command::CycleMode
            | Command::SetMode(_)
            | Command::ResetConfirmations
            | Command::OpenLogsFolder
            | Command::CopyDiagnostics
            | Command::CheckForUpdates
            | Command::About
            | Command::DownloadUpdate(_)
            | Command::InstallUpdate
            | Command::RestartIntoUpdate(_)
            // The kill switch is never out of reach.
            | Command::DisconnectAgents
    )
}

pub(crate) fn kind_label(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Relation(RelationKind::Table) => crate::i18n::t("palette.table"),
        ObjectKind::Relation(RelationKind::PartitionedTable) => {
            crate::i18n::t("palette.partitioned_table")
        }
        ObjectKind::Relation(RelationKind::View) => crate::i18n::t("palette.view"),
        ObjectKind::Relation(RelationKind::MaterializedView) => {
            crate::i18n::t("palette.materialized_view")
        }
        ObjectKind::Relation(RelationKind::ForeignTable) => crate::i18n::t("palette.foreign_table"),
        ObjectKind::Relation(RelationKind::Dictionary) => crate::i18n::t("palette.dictionary"),
        ObjectKind::Routine(RoutineKind::Function) => crate::i18n::t("palette.function"),
        ObjectKind::Routine(RoutineKind::Procedure) => crate::i18n::t("palette.procedure"),
        ObjectKind::Sequence => crate::i18n::t("palette.sequence"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Engine;

    fn item(label: &str, scope: Scope, group: &'static str) -> Item {
        Item::new(label, icon::TABLE, Command::NewQuery)
            .scope(scope)
            .group(match group {
                "" => Group::Bare,
                name => Group::Named(name),
            })
    }

    fn labels(items: &[Item], rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Header(name) => format!("# {name}"),
                Row::Item(index) => items[*index].label.to_string(),
            })
            .collect()
    }

    fn update_in(state: update::State) -> update::Update {
        update::Update {
            driver_list: None,
            release: update::Release {
                version: "9.9.9".into(),
                url: "https://example.test/v9.9.9".into(),
            },
            state,
        }
    }

    // `Failed` holds the platform's installer, which a test cannot build
    // here; `Ready` is the same row as a retry without the download.
    #[test]
    fn the_kill_switch_stays_beside_an_import() {
        assert!(beside_import(&Command::DisconnectAgents));
    }

    #[test]
    fn an_update_installed_elsewhere_offers_a_restart_into_it() {
        let installed = std::path::PathBuf::from("/home/me/.local/bin/dbdelve");
        let items = update_items(&update_in(update::State::Superseded(installed.clone())));
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].label,
            format!(
                "Restart {} to finish updating to 9.9.9",
                crate::channel::Channel::current().display_name()
            )
        );
        assert!(
            matches!(&items[0].command, Command::RestartIntoUpdate(path) if *path == installed)
        );
        assert!(beside_import(&items[0].command));
    }

    #[test]
    fn an_update_this_install_cannot_take_offers_the_download() {
        let items = update_items(&update_in(update::State::Link));
        assert_eq!(items.len(), 1);
        let expected = match crate::channel::Channel::current() {
            crate::channel::Channel::Stable => "Download DBDelve 9.9.9",
            crate::channel::Channel::Nightly => "Download the new nightly",
        };
        assert_eq!(items[0].label, expected);
        assert!(
            matches!(&items[0].command, Command::DownloadUpdate(url) if url == "https://example.test/v9.9.9")
        );
    }

    #[test]
    fn the_help_commands_are_found_by_help_and_by_log() {
        let items = help_items(&HashMap::new());
        for query in ["help", "log"] {
            let found = arranged(&items, None, query, &[]);
            assert!(found.contains(&"Copy diagnostics".to_string()), "{query}");
            assert!(found.contains(&"Open logs folder".to_string()), "{query}");
        }
        let about = format!(
            "About {}",
            crate::channel::Channel::current().display_name()
        );
        for query in ["update", "version"] {
            let found = arranged(&items, None, query, &[]);
            assert!(found.contains(&"Check for updates".to_string()), "{query}");
        }
        assert!(arranged(&items, None, "version", &[]).contains(&about));
        assert!(arranged(&items, None, "about", &[]).contains(&about));
    }

    fn arranged(
        items: &[Item],
        scope: Option<Scope>,
        query: &str,
        recents: &[&str],
    ) -> Vec<String> {
        let recents: Vec<(Scope, String)> = recents
            .iter()
            .map(|label| (Scope::Commands, label.to_string()))
            .collect();
        let arranged = arrange(
            items,
            scope,
            &Query::new(query),
            &mut Fuzzy::new(),
            &recents,
            &HashSet::new(),
            HistoryView::default(),
        );
        labels(items, &arranged.rows)
    }

    fn sample() -> Vec<Item> {
        vec![
            item("Scratch query", Scope::Queries, ""),
            item("public.accounts", Scope::Objects, ""),
            item("public.events", Scope::Objects, ""),
            item("analytics.events", Scope::Objects, ""),
            item("Run query", Scope::Commands, QUERY),
            item("Format query", Scope::Commands, QUERY),
            item("Close tab", Scope::Commands, TAB),
            item("Toggle sidebar", Scope::Commands, WINDOW),
            item("staging", Scope::Connections, ""),
        ]
    }

    #[test]
    fn with_nothing_typed_a_scope_lists_its_groups_in_the_order_they_were_built() {
        assert_eq!(
            arranged(&sample(), Some(Scope::Commands), "", &[]),
            [
                "# Query",
                "Run query",
                "Format query",
                "# Tab",
                "Close tab",
                "# Window",
                "Toggle sidebar"
            ]
        );
    }

    #[test]
    fn a_scope_keeps_only_its_own_rows() {
        assert_eq!(
            arranged(&sample(), Some(Scope::Objects), "events", &[]),
            ["public.events", "analytics.events"]
        );
    }

    #[test]
    fn all_groups_by_scope_and_puts_the_group_holding_the_best_match_first() {
        assert_eq!(
            arranged(&sample(), Some(Scope::All), "query", &[]),
            [
                "# Commands",
                "Run query",
                "Format query",
                "# Queries",
                "Scratch query"
            ]
        );
        assert_eq!(
            arranged(&sample(), Some(Scope::All), "acc", &[]),
            ["# Objects", "public.accounts"]
        );
    }

    #[test]
    fn all_cuts_each_group_to_its_best_few() {
        let items: Vec<Item> = (0..12)
            .map(|n| item(&format!("public.table_{n}"), Scope::Objects, ""))
            .collect();
        let rows = arranged(&items, Some(Scope::All), "table", &[]);
        assert_eq!(rows.len(), 1 + ALL_SCOPE_GROUP_ROWS);
        assert_eq!(
            arranged(&items, Some(Scope::Objects), "table", &[]).len(),
            12
        );
    }

    #[test]
    fn rows_run_last_lead_under_recent_until_something_is_typed() {
        let items = sample();
        assert_eq!(
            arranged(&items, Some(Scope::Commands), "", &["Close tab", "gone"]),
            [
                "# Recent",
                "Close tab",
                "# Query",
                "Run query",
                "Format query",
                "# Window",
                "Toggle sidebar"
            ]
        );
        assert_eq!(
            arranged(&items, Some(Scope::Commands), "tab", &["Close tab"]),
            ["# Tab", "Close tab"]
        );
    }

    #[test]
    fn a_recent_row_comes_back_from_the_scope_it_was_run_in() {
        let items = [
            item("New query", Scope::Queries, ""),
            item("New query", Scope::Commands, QUERY),
        ];
        let recents = [(Scope::Commands, "New query".to_string())];
        let rows = arrange(
            &items,
            Some(Scope::All),
            &Query::new(""),
            &mut Fuzzy::new(),
            &recents,
            &HashSet::new(),
            HistoryView::default(),
        )
        .rows;
        assert_eq!(rows[..2], [Row::Header(RECENT_GROUP.into()), Row::Item(1)]);
    }

    #[test]
    fn cmd_p_opens_on_objects_and_closes_from_there() {
        let objects = Mode::Search(Scope::Objects);
        let commands = Mode::Search(Scope::Commands);
        let all = Mode::Search(Scope::All);
        assert_eq!(stroke(objects, objects, objects), Stroke::Close);
        assert_eq!(stroke(objects, all, objects), Stroke::Close);
        assert_eq!(stroke(commands, objects, objects), Stroke::Close);
        assert_eq!(
            stroke(commands, all, objects),
            Stroke::Rescope(Scope::Objects)
        );
        assert_eq!(
            stroke(objects, objects, commands),
            Stroke::Rescope(Scope::Commands)
        );
        assert_eq!(stroke(commands, objects, all), Stroke::Rescope(Scope::All));
        assert_eq!(stroke(objects, all, all), Stroke::Close);
    }

    #[test]
    fn recent_objects_lead_the_objects_scope_until_something_is_typed() {
        let items = sample();
        let recents = [(Scope::Objects, "public.events".to_string())];
        let rows = arrange(
            &items,
            Some(Scope::Objects),
            &Query::new(""),
            &mut Fuzzy::new(),
            &recents,
            &HashSet::new(),
            HistoryView::default(),
        )
        .rows;
        assert_eq!(
            labels(&items, &rows),
            [
                "# Recent",
                "public.events",
                "# Objects",
                "public.accounts",
                "analytics.events"
            ]
        );
    }

    #[test]
    fn the_stroke_that_opened_the_palette_closes_it_from_any_scope() {
        let all = Mode::Search(Scope::All);
        let commands = Mode::Search(Scope::Commands);
        let objects = Mode::Search(Scope::Objects);
        assert_eq!(stroke(all, all, all), Stroke::Close);
        assert_eq!(stroke(all, objects, all), Stroke::Close);
        assert_eq!(
            stroke(all, objects, commands),
            Stroke::Rescope(Scope::Commands)
        );
        assert_eq!(stroke(all, commands, commands), Stroke::Close);
        assert_eq!(stroke(commands, all, commands), Stroke::Close);
        assert_eq!(stroke(all, all, commands), Stroke::Rescope(Scope::Commands));
        let themes = Mode::Theme(None);
        let light = Mode::Theme(Some(Appearance::Light));
        assert_eq!(stroke(themes, themes, all), Stroke::Replace);
        assert_eq!(stroke(all, objects, themes), Stroke::Replace);
        assert_eq!(stroke(themes, themes, themes), Stroke::Close);
        assert_eq!(stroke(light, light, themes), Stroke::Replace);
    }

    #[test]
    fn a_side_list_holds_that_side_and_imports_for_it() {
        let light = Some(Appearance::Light);
        let items = theme_items(light, "GitHub Light", false);
        assert!(matches!(items[0].command, Command::MatchSystemColors));
        for item in &items[1..] {
            match &item.command {
                Command::SetTheme(side, candidate) => {
                    assert_eq!(*side, light);
                    assert_eq!(candidate.appearance, Appearance::Light);
                }
                Command::BrowseThemes(_, side) => assert_eq!(*side, light),
                Command::AddTheme(_) | Command::LinkPalette | Command::OpenThemesFolder => {}
                _ => panic!("{} is neither a theme nor an import", item.label),
            }
        }
        let picked: Vec<&str> = items
            .iter()
            .filter(|item| item.hint.as_ref() == "current")
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(picked, ["GitHub Light"]);
        let matching = theme_items(light, "GitHub Light", true);
        assert_eq!(matching[0].hint.as_ref(), "current");
        assert_eq!(hint_of(&matching, "GitHub Light"), "");
    }

    #[test]
    fn the_font_list_leads_with_the_default_by_name() {
        let names = ["Menlo", ".SF NS", "Lilex", "Fira Code", "Menlo"].map(String::from);
        let items = font_items_from(FontSlot::Editor, "Menlo", names.to_vec());
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["Default (Lilex)", "Fira Code", "Lilex", "Menlo"]);
        assert!(matches!(
            &items[0].command,
            Command::SetFont(FontSlot::Editor, family) if family == "Lilex"
        ));
        assert_eq!(hint_of(&items, "Menlo"), "current");
        assert_eq!(hint_of(&items, "Lilex"), "");

        let names = ["IBM Plex Sans", "Lilex"].map(String::from);
        let items = font_items_from(FontSlot::Chrome, "IBM Plex Sans", names.to_vec());
        assert_eq!(items[0].label, "Default (IBM Plex Sans)");
        assert_eq!(hint_of(&items, "Default (IBM Plex Sans)"), "");
        assert_eq!(hint_of(&items, "IBM Plex Sans"), "current");
    }

    #[test]
    fn the_selection_skips_headers_and_wraps_both_ways() {
        let rows = [
            Row::Header("A".into()),
            Row::Item(0),
            Row::Item(1),
            Row::Header("B".into()),
            Row::Item(2),
        ];
        assert_eq!(first_item(&rows), Some(1));
        assert_eq!(step(&rows, Some(1), 1), Some(2));
        assert_eq!(step(&rows, Some(2), 1), Some(4));
        assert_eq!(step(&rows, Some(4), 1), Some(1));
        assert_eq!(step(&rows, Some(1), -1), Some(4));
        assert_eq!(step(&rows, None, -1), Some(4));
        assert_eq!(step(&[Row::Header("A".into())], None, 1), None);
    }

    #[test]
    fn the_scopes_cycle_with_tab_and_wrap() {
        assert_eq!(Scope::All.step(1), Scope::Commands);
        assert_eq!(Scope::All.step(-1), Scope::Connections);
        assert_eq!(Scope::Connections.step(1), Scope::All);
    }

    #[test]
    fn the_arrows_switch_scope_only_from_the_edge_the_caret_is_at() {
        assert_eq!(arrow(0..0, 0, -1), Arrow::Scope);
        assert_eq!(arrow(0..0, 0, 1), Arrow::Scope);
        assert_eq!(arrow(0..0, 5, -1), Arrow::Scope);
        assert_eq!(arrow(0..0, 5, 1), Arrow::Caret);
        assert_eq!(arrow(5..5, 5, 1), Arrow::Scope);
        assert_eq!(arrow(5..5, 5, -1), Arrow::Caret);
        assert_eq!(arrow(2..2, 5, -1), Arrow::Caret);
        assert_eq!(arrow(2..2, 5, 1), Arrow::Caret);
        // A selection reaching the edge collapses first, as in any field.
        assert_eq!(arrow(0..5, 5, -1), Arrow::Caret);
        assert_eq!(arrow(0..5, 5, 1), Arrow::Caret);
    }

    #[test]
    fn a_statement_written_across_lines_reads_and_matches_as_one() {
        let sql = "SELECT *\n  FROM accounts\n WHERE id = 1;";
        assert_eq!(one_line(sql), "SELECT * FROM accounts WHERE id = 1;");
        let items = [item(&one_line(sql), Scope::History, "")];
        assert_eq!(
            arranged(&items, Some(Scope::History), "from accounts", &[]).len(),
            1
        );
    }

    #[test]
    fn history_shares_long_statements_and_only_normalizes_the_label() {
        let sql = format!("SELECT {}id FROM records", "column, ".repeat(1024));
        let entry = HistoryEntry::started(sql.as_str());
        let item = history_item(&entry, 0);
        assert_eq!(item.label.as_ptr(), entry.sql.as_ptr());
        let Command::RecallStatement(recalled) = item.command else {
            panic!()
        };
        assert_eq!(recalled.as_ptr(), entry.sql.as_ptr());
        for sql in [
            "",
            " ",
            " a",
            "a ",
            "a b",
            "a  b",
            "SELECT\n  'a  b'\tFROM\u{2003}café",
        ] {
            let entry = HistoryEntry::started(sql);
            let item = history_item(&entry, 0);
            assert_eq!(item.label, one_line(sql));
            assert!(matches!(item.command, Command::RecallStatement(original) if original == sql));
        }
    }

    #[test]
    fn history_excerpts_show_late_matches_without_shaping_the_whole_statement() {
        let sql = format!(
            "select {} from café where {}",
            "column, ".repeat(300),
            "x".repeat(500)
        );
        let ranges = Fuzzy::new().highlights(&Query::new("select café"), &sql);
        let label = history_excerpt(&sql, ranges);
        assert!(label.text.starts_with('…') && label.text.ends_with('…'));
        assert!(label.text.len() < 150);
        assert_eq!(label.ranges.len(), 1);
        assert_eq!(&label.text[label.ranges[0].clone()], "café");

        let sql = format!("{}z", "e\u{301}".repeat(121));
        let clipped = history_excerpt(&sql, Vec::new());
        assert_eq!(
            clipped.text.as_ref(),
            format!("{}…", "e\u{301}".repeat(120))
        );
        assert_eq!(
            history_excerpt("select 1", Vec::new()).text.as_ref(),
            "select 1"
        );
    }

    fn run(sql: &str, outcome: Option<Outcome>, ms: Option<u64>, rows: Option<u64>) -> Item {
        item(sql, Scope::History, "").ran(Ran { outcome, ms, rows })
    }

    fn history(
        items: &[Item],
        query: &str,
        status: HistoryStatus,
        order: HistoryOrder,
    ) -> Vec<String> {
        let rows = arrange(
            items,
            Some(Scope::History),
            &Query::new(query),
            &mut Fuzzy::new(),
            &[],
            &HashSet::new(),
            HistoryView { status, order },
        )
        .rows;
        labels(items, &rows)
    }

    #[test]
    fn history_filters_by_how_a_run_ended_and_sorts_with_the_unmeasured_last() {
        use HistoryOrder::*;
        use HistoryStatus::*;
        let items = [
            run("select fast", Some(Outcome::Succeeded), Some(5), Some(900)),
            run("select broken", Some(Outcome::Failed), Some(40), None),
            run("select legacy", None, None, None),
            run("select slow", Some(Outcome::Succeeded), Some(800), Some(3)),
            run(
                "select stopped",
                Some(Outcome::Cancelled),
                Some(2_000),
                None,
            ),
        ];

        assert_eq!(
            history(&items, "", All, Newest),
            [
                "select fast",
                "select broken",
                "select legacy",
                "select slow",
                "select stopped"
            ]
        );
        assert_eq!(
            history(&items, "", Succeeded, Newest),
            ["select fast", "select slow"]
        );
        assert_eq!(history(&items, "", Failed, Newest), ["select broken"]);
        assert_eq!(
            history(&items, "", All, Slowest),
            [
                "select stopped",
                "select slow",
                "select broken",
                "select fast",
                "select legacy"
            ]
        );
        // Ties and the unmeasured keep the order they had, newest first.
        assert_eq!(
            history(&items, "", All, MostRows),
            [
                "select fast",
                "select slow",
                "select broken",
                "select legacy",
                "select stopped"
            ]
        );
        // What is typed still decides which rows are listed.
        assert_eq!(history(&items, "slow", All, MostRows), ["select slow"]);
        // Under All the history keeps its own order, whatever History is set to.
        let all = arrange(
            &items,
            Some(Scope::All),
            &Query::new(""),
            &mut Fuzzy::new(),
            &[],
            &HashSet::new(),
            HistoryView {
                status: Failed,
                order: Slowest,
            },
        )
        .rows;
        assert_eq!(labels(&items, &all)[1], "select fast");
    }

    #[test]
    fn a_runs_hint_says_when_what_it_came_to_and_how_long() {
        let minute = 60_000;
        let now = 1_761_900_000_000; // 2025-10-31
        let at = |ago: u64| HistoryEntry {
            sql: "select 1".into(),
            at: Some(now - ago),
            ..HistoryEntry::default()
        };
        let hint = |entry: HistoryEntry| history_hint(&entry, now);

        assert_eq!(hint(HistoryEntry::default()), "");
        assert_eq!(hint(at(0)), "just now");
        assert_eq!(
            hint(HistoryEntry {
                rows: Some(1),
                ms: Some(18),
                ..at(3 * minute)
            }),
            "3m ago · 1 row · 18 ms"
        );
        assert_eq!(
            hint(HistoryEntry {
                rows: Some(1_000),
                capped: true,
                ms: Some(1_250),
                ..at(2 * 60 * minute)
            }),
            "2h ago · 1,000 rows · capped · 1.2 s"
        );
        assert_eq!(
            hint(HistoryEntry {
                affected: Some(5),
                ms: Some(123_000),
                ..at(30 * 60 * minute)
            }),
            "yesterday · 5 affected · 2m 3s"
        );
        assert_eq!(
            hint(HistoryEntry {
                error: Some("no such table".into()),
                ms: Some(4),
                ..at(3 * 24 * 60 * minute)
            }),
            "3d ago · failed · 4 ms"
        );
        assert_eq!(
            hint(HistoryEntry {
                cancelled: true,
                ..at(20 * 24 * 60 * minute)
            }),
            "Oct 11 · cancelled"
        );
        assert_eq!(hint(at(400 * 24 * 60 * minute)), "Sep 26, 2024");
    }

    #[test]
    fn the_csv_options_are_listed_with_a_connection_or_none_and_a_result_or_none() {
        // Both the welcome palette and a connection's list every app-wide row,
        // whether or not a result is in front.
        let labels: Vec<_> = appearance_items(&HashMap::new())
            .into_iter()
            .filter(|item| matches!(item.command, Command::CsvExportOptions))
            .map(|item| item.label)
            .collect();
        assert_eq!(labels, ["Export: CSV Options…"]);
    }

    #[test]
    fn the_filter_rows_are_found_by_the_word_the_user_would_type() {
        // A palette row nobody can find by typing the obvious word is a row
        // that is not in the palette.
        let items = [
            item("Filter rows…", Scope::Commands, ROWS),
            item("Clear filter", Scope::Commands, ROWS),
            item("Next page", Scope::Commands, ROWS),
        ];
        assert_eq!(
            arranged(&items, Some(Scope::Commands), "filter", &[]),
            ["# Rows", "Filter rows…", "Clear filter"]
        );
    }

    fn listed<'a>(id: &'a str, name: &'a str, host: &str) -> Listed<'a> {
        Listed {
            id,
            name,
            host: host.to_string(),
            endpoint: host.to_string(),
            logo: Engine::Postgres.logo(),
            color: None,
            agent_visible: false,
            unavailable: None,
        }
    }

    fn project(name: &str, connections: &[&str]) -> StoredProject {
        StoredProject {
            name: name.into(),
            connections: connections.iter().map(|id| id.to_string()).collect(),
            ..Default::default()
        }
    }

    fn connections() -> (Vec<Listed<'static>>, Vec<StoredProject>) {
        (
            vec![
                listed("orders", "Orders", "db.internal"),
                listed("scratch", "Scratch", "localhost"),
                listed("ledger", "Ledger", "localhost"),
                listed("warehouse", "Warehouse", "localhost"),
            ],
            vec![
                project("Billing", &["ledger", "orders"]),
                project("Empty", &[]),
                project("Analytics", &["warehouse"]),
            ],
        )
    }

    fn with_unavailable() -> (Vec<Listed<'static>>, Vec<StoredProject>) {
        let (mut rows, mut projects) = connections();
        rows.push(Listed {
            unavailable: Some((0, "Needs the odbc plugin".into())),
            logo: icon::DATABASE,
            ..listed("ch", "Oracle", "")
        });
        projects[0].connections.push("ch".into());
        (rows, projects)
    }

    #[test]
    fn object_selection_survives_reindexing_and_colliding_labels_stay_distinct() {
        let relation = |schema: &str, name: &str, relation_index| {
            Item::new(
                format!("{schema}.{name}"),
                icon::TABLE,
                Command::OpenObject(ExplorerTarget::Relation {
                    schema_index: 0,
                    relation_index,
                }),
            )
            .object_identity(false, schema, name)
            .scope(Scope::Objects)
        };
        let routine = |schema: &str, name: &str| {
            Item::new(
                format!("{schema}.{name}"),
                icon::FUNCTION,
                Command::OpenObject(ExplorerTarget::Routine {
                    schema_index: 0,
                    routine_index: 0,
                }),
            )
            .object_identity(true, schema, name)
            .scope(Scope::Objects)
        };
        let unavailable = |index| {
            Item::new(
                "Offline",
                icon::DATABASE,
                Command::Confirm(Target::Unavailable(index)),
            )
        };
        let file = |path: &str| {
            Item::new(
                "q.sql — reports",
                QUERY,
                Command::OpenFile(std::path::PathBuf::from(path)),
            )
            .scope(Scope::Queries)
        };
        assert!(
            relation("main", "birds", 1).selection_key()
                == relation("main", "birds", 0).selection_key()
        );
        assert!(relation("a", "b.c", 0).selection_key() != relation("a.b", "c", 0).selection_key());
        assert!(
            relation("main", "birds", 0).selection_key()
                != routine("main", "birds").selection_key()
        );
        assert!(
            file("/a/reports/q.sql").selection_key() != file("/b/reports/q.sql").selection_key()
        );
        assert!(unavailable(1).selection_key() != unavailable(0).selection_key());
    }

    #[test]
    fn an_unavailable_connection_is_listed_greyed_in_its_project() {
        let (rows, projects) = with_unavailable();
        let items = listed_connections(&rows, &projects, Some(0));
        let row = items.iter().find(|item| item.label == "Oracle").unwrap();
        assert!(matches!(
            row.command,
            Command::Confirm(Target::Unavailable(0))
        ));
        assert_eq!(row.hint.as_ref(), "Needs the odbc plugin");
        assert!(row.muted && !row.in_all);
        assert!(row.status.is_none() && row.tint.is_none());
        assert!(matches!(row.group, Group::Project(0, _)));
        let billing = items
            .iter()
            .find(|item| matches!(item.command, Command::ToggleProject(0)))
            .unwrap();
        assert_eq!(billing.hint.as_ref(), "3 connections");
    }

    #[test]
    fn a_visible_connection_row_carries_the_agent_marker() {
        let (mut rows, projects) = with_unavailable();
        rows[1] = Listed {
            agent_visible: true,
            ..listed("scratch", "Scratch", "localhost")
        };
        let items = listed_connections(&rows, &projects, Some(0));
        let marked = |label: &str| {
            items
                .iter()
                .find(|item| item.label == label)
                .unwrap()
                .agent_visible
        };
        assert!(marked("Scratch"));
        assert!(!marked("Orders"));
        assert!(!marked("Oracle"));
    }

    #[test]
    fn a_visibility_command_is_never_remembered() {
        for scope in [Scope::Commands, Scope::Connections] {
            assert!(!remembered(scope, &Command::ShowToAgents(0)));
            assert!(!remembered(scope, &Command::HideFromAgents(0)));
        }
    }

    #[test]
    fn agent_access_rows_are_never_remembered() {
        for scope in [Scope::Commands, Scope::Connections] {
            assert!(!remembered(scope, &Command::TurnOnAgentAccess));
            assert!(!remembered(scope, &Command::DisconnectAgents));
        }
    }

    #[test]
    fn enter_on_an_unavailable_row_says_remove() {
        let (rows, projects) = with_unavailable();
        let items = listed_connections(&rows, &projects, Some(0));
        let verb = |label: &str| {
            row_verb(
                Mode::Search(Scope::Connections),
                items.iter().find(|item| item.label == label),
                &HashSet::new(),
            )
        };
        assert_eq!(verb("Oracle"), "Remove");
        assert_eq!(verb("Orders"), "Switch");
    }

    #[test]
    fn with_no_connection_the_welcome_verbs_and_unavailable_ones_open_beside_themes_engines_and_fonts()
     {
        let open = |mode, unavailable| without_a_connection(mode, false, unavailable);
        assert!(open(Mode::Engine, false) == Some(Mode::Engine));
        assert!(open(Mode::Theme(None), false) == Some(Mode::Theme(None)));
        assert!(open(Mode::Font(FontSlot::Grid), false) == Some(Mode::Font(FontSlot::Grid)));
        for mode in [Mode::Search(Scope::Commands), Mode::Search(Scope::All)] {
            assert!(open(mode, false) == Some(mode));
        }
        for mode in [
            Mode::Search(Scope::Objects),
            Mode::Search(Scope::Connections),
            Mode::Confirm(Target::Unavailable(0)),
        ] {
            assert!(open(mode, false).is_none());
        }
        for mode in [
            Mode::Search(Scope::Commands),
            Mode::Search(Scope::All),
            Mode::Search(Scope::Connections),
        ] {
            assert!(open(mode, true) == Some(Mode::Search(Scope::Connections)));
        }
        assert!(
            open(Mode::Confirm(Target::Unavailable(0)), true)
                == Some(Mode::Confirm(Target::Unavailable(0)))
        );
        assert!(open(Mode::Confirm(Target::Connection(0)), true).is_none());
        assert!(open(Mode::Schema(SchemaPick::Activate), true).is_none());
    }

    #[test]
    fn a_translated_selection_mark_is_independent_of_hint_text() {
        i18n::set_language(Language::ZhCn);
        let items = language_items(Language::ZhCn);
        let active = items.iter().find(|item| item.selected).unwrap();
        let same_hint = Item::new("Test", icon::SETTINGS, Command::SetLanguage(Language::En))
            .hint(active.hint.clone());
        i18n::set_language(Language::En);
        assert_eq!(active.label.as_str(), "简体中文");
        assert_ne!(active.hint.as_ref(), "current");
        assert!(!same_hint.selected);
    }

    #[test]
    fn the_schema_list_exports_or_activates_as_it_was_opened_for() {
        let names = ["main".to_string(), "sales".to_string()];
        let rows = |pick| schema_items_from(names.iter(), Some("sales"), Some("shop"), pick);
        let exporting = rows(SchemaPick::Export);
        assert!(matches!(
            &exporting[1].command,
            Command::ExportSchema(Some(database), name) if database == "shop" && name == "sales"
        ));
        assert_eq!(exporting[1].hint.as_ref(), "active");
        let activating = rows(SchemaPick::Activate);
        assert!(matches!(&activating[0].command, Command::SetSchema(name) if name == "main"));
    }

    #[test]
    fn a_connection_row_wears_its_engines_logo() {
        let (mut listed, projects) = connections();
        listed[1].logo = Engine::Sqlite.logo();
        let items = listed_connections(&listed, &projects, Some(0));
        for item in &items {
            if let Command::SwitchProfile(index) = item.command {
                assert_eq!(item.icon, listed[index].logo, "{}", item.label);
            }
        }
    }

    /// The Connections scope's rows, each marked with a `|` for every project
    /// it is in, and the row it opens on.
    fn tree_of(items: &[Item], query: &str, collapsed: &[&str]) -> (Vec<String>, Option<String>) {
        let collapsed = collapsed.iter().map(|name| name.to_string()).collect();
        let Arranged { rows, lead } = arrange(
            items,
            Some(Scope::Connections),
            &Query::new(query),
            &mut Fuzzy::new(),
            &[],
            &collapsed,
            HistoryView::default(),
        );
        let drawn = rows
            .iter()
            .map(|row| match row {
                Row::Header(name) => format!("# {name}"),
                Row::Item(index) => {
                    let item = &items[*index];
                    format!("{}{}", "| ".repeat(item.depth), item.label)
                }
            })
            .collect();
        let lead = lead.map(|at| labels(items, &rows)[at].clone());
        (drawn, lead)
    }

    fn with_manage(mut items: Vec<Item>) -> Vec<Item> {
        items.push(item("New connection…", Scope::Connections, MANAGE));
        items.push(item("New project…", Scope::Connections, MANAGE));
        items
    }

    fn hint_of<'a>(items: &'a [Item], label: &str) -> &'a str {
        items
            .iter()
            .find(|item| item.label == label)
            .map(|item| item.hint.as_ref())
            .unwrap()
    }

    #[test]
    fn the_connections_scope_is_a_tree_of_projects_with_manage_below() {
        let (listed, projects) = connections();
        let items = with_manage(listed_connections(&listed, &projects, Some(0)));
        let (rows, lead) = tree_of(&items, "", &[]);
        assert_eq!(
            rows,
            [
                "# No project",
                "Scratch",
                "# Projects",
                "Billing",
                "| Orders",
                "| Ledger",
                "Empty",
                "| New connection in Empty…",
                "Analytics",
                "| Warehouse",
                "# Manage",
                "New connection…",
                "New project…"
            ]
        );
        assert_eq!(lead.as_deref(), Some("Scratch"));
        assert_eq!(hint_of(&items, "Orders"), "current");
        assert_eq!(hint_of(&items, "Billing"), "2 connections");
        assert_eq!(hint_of(&items, "Analytics"), "1 connection");
        assert_eq!(hint_of(&items, "Empty"), "empty");
    }

    #[test]
    fn disconnect_heads_the_tree_only_with_a_connection_in_front_and_never_opens_selected() {
        let (listed, projects) = connections();
        let tree = listed_connections(&listed, &projects, None);
        assert!(disconnect_row(None).is_none());
        assert!(tree.iter().all(|item| item.hint != "current"));

        let items = with_manage(
            disconnect_row(Some("Orders"))
                .into_iter()
                .chain(listed_connections(&listed, &projects, Some(0)))
                .collect(),
        );
        let (rows, lead) = tree_of(&items, "", &[]);
        assert_eq!(
            rows[..3],
            ["Disconnect from Orders", "# No project", "Scratch"]
        );
        assert_eq!(lead.as_deref(), Some("Scratch"));
        // Its label holds the name, and the connection's own row is the one
        // typing the name opens on.
        let (rows, lead) = tree_of(&items, "orders", &[]);
        assert_eq!(rows[0], "Disconnect from Orders");
        assert_eq!(lead.as_deref(), Some("Orders"));
        let (_, lead) = tree_of(&items, "disconnect", &[]);
        assert_eq!(lead.as_deref(), Some("Disconnect from Orders"));
        assert!(!items[0].in_all);
    }

    #[test]
    fn with_connections_but_none_in_front_the_palette_opens_on_them_and_their_lists() {
        let open = |mode| without_a_connection(mode, true, false);
        for scope in [Scope::Commands, Scope::All, Scope::Connections] {
            assert!(open(Mode::Search(scope)) == Some(Mode::Search(scope)));
        }
        for scope in [Scope::Objects, Scope::Queries, Scope::History] {
            assert!(open(Mode::Search(scope)) == Some(Mode::Search(Scope::Connections)));
        }
        for mode in [
            Mode::MoveToProject(0),
            Mode::Confirm(Target::Connection(0)),
            Mode::NameProject(None),
        ] {
            assert!(open(mode) == Some(mode));
        }
        for mode in [
            Mode::Schema(SchemaPick::Activate),
            Mode::Schema(SchemaPick::Export),
            Mode::Database,
            Mode::Columns,
            Mode::DeleteQuery,
        ] {
            assert!(open(mode).is_none());
        }
    }

    #[test]
    fn a_folded_project_hides_its_connections_until_something_is_typed() {
        let (listed, projects) = connections();
        let items = with_manage(listed_connections(&listed, &projects, Some(0)));
        let (rows, _) = tree_of(&items, "", &["Billing", "Empty"]);
        assert_eq!(
            rows[2..7],
            ["# Projects", "Billing", "Empty", "Analytics", "| Warehouse"]
        );
        let (rows, lead) = tree_of(&items, "ledg", &["Billing"]);
        assert_eq!(rows, ["# Projects", "Billing", "| Ledger"]);
        assert_eq!(lead.as_deref(), Some("Ledger"));
    }

    #[test]
    fn a_matching_connection_brings_its_projects_row_unmarked() {
        let (listed, projects) = connections();
        let items = with_manage(listed_connections(&listed, &projects, Some(1)));
        let (rows, lead) = tree_of(&items, "internal", &[]);
        assert_eq!(rows, ["# Projects", "Billing", "| Orders"]);
        assert_eq!(lead.as_deref(), Some("Orders"));
        let mut fuzzy = Fuzzy::new();
        assert!(
            fuzzy
                .highlights(&Query::new("internal"), "Billing")
                .is_empty()
        );
        assert!(
            fuzzy
                .highlights(&Query::new("internal"), "Orders")
                .is_empty()
        );
    }

    #[test]
    fn a_matching_project_brings_every_connection_it_holds() {
        let (listed, projects) = connections();
        let items = with_manage(listed_connections(&listed, &projects, Some(1)));
        let (rows, lead) = tree_of(&items, "billing", &["Billing"]);
        assert_eq!(rows, ["# Projects", "Billing", "| Orders", "| Ledger"]);
        assert_eq!(lead.as_deref(), Some("Billing"));
    }

    #[test]
    fn the_project_holding_the_best_match_comes_first() {
        let (listed, projects) = connections();
        let items = with_manage(listed_connections(&listed, &projects, Some(1)));
        let (rows, _) = tree_of(&items, "warehouse", &[]);
        assert_eq!(rows, ["# Projects", "Analytics", "| Warehouse"]);
        let (rows, lead) = tree_of(&items, "an", &[]);
        assert_eq!(rows[..3], ["# Projects", "Analytics", "| Warehouse"]);
        assert_eq!(lead.as_deref(), Some("Analytics"));
    }

    fn nested() -> Vec<Item> {
        let (listed, _) = connections();
        let projects = [
            project("Clients", &["orders"]),
            project("Clients/Acme", &[]),
            project("Clients/Acme/Dev", &["ledger"]),
            project("Clients/Beta", &["warehouse"]),
            project("Dev", &["scratch"]),
        ];
        listed_connections(&listed, &projects, Some(0))
    }

    #[test]
    fn a_nested_project_is_drawn_in_the_one_that_holds_it_and_folds_with_it() {
        let items = nested();
        let (rows, _) = tree_of(&items, "", &[]);
        assert_eq!(
            rows,
            [
                "# Projects",
                "Clients",
                "| Orders",
                "| Acme",
                "| | Dev",
                "| | | Ledger",
                "| Beta",
                "| | Warehouse",
                "Dev",
                "| Scratch",
            ]
        );
        assert_eq!(hint_of(&items, "Clients"), "3 connections");
        assert_eq!(hint_of(&items, "Acme"), "1 connection");
        // Told apart by its whole name: folding one Dev leaves the other open.
        let (rows, _) = tree_of(&items, "", &["Clients/Acme/Dev", "Clients/Beta"]);
        assert_eq!(rows[4..], ["| | Dev", "| Beta", "Dev", "| Scratch"]);
        let (rows, _) = tree_of(&items, "", &["Clients"]);
        assert_eq!(rows, ["# Projects", "Clients", "Dev", "| Scratch"]);
    }

    #[test]
    fn a_match_in_a_nested_project_brings_every_project_it_is_in() {
        let items = nested();
        let (rows, lead) = tree_of(&items, "ledg", &["Clients"]);
        assert_eq!(
            rows,
            ["# Projects", "Clients", "| Acme", "| | Dev", "| | | Ledger"]
        );
        assert_eq!(lead.as_deref(), Some("Ledger"));
        // A project that matches brings what is nested in it, and is found by
        // the names above it.
        let (rows, lead) = tree_of(&items, "acme/dev", &[]);
        assert_eq!(
            rows,
            ["# Projects", "Clients", "| Acme", "| | Dev", "| | | Ledger"]
        );
        assert_eq!(lead.as_deref(), Some("Dev"));
        let (rows, _) = tree_of(&items, "acme", &[]);
        assert_eq!(rows[1..], ["Clients", "| Acme", "| | Dev", "| | | Ledger"]);
    }

    #[test]
    fn a_project_moves_to_the_top_level_or_any_project_not_inside_it() {
        let projects =
            ["Clients", "Clients/Acme", "Clients/Acme/Dev", "Ops"].map(|name| project(name, &[]));
        let rows = |at| {
            nest_items(at, &projects)
                .into_iter()
                .map(|item| match item.command {
                    Command::RenameProject(_, to) => (item.label.to_string(), to),
                    _ => unreachable!("every row renames"),
                })
                .collect::<Vec<_>>()
        };
        let row = |label: &str, to: &str| (label.to_string(), to.to_string());
        assert_eq!(
            rows(1),
            [
                row("Top level", "Acme"),
                row("Clients", "Clients/Acme"),
                row("Ops", "Ops/Acme")
            ]
        );
        assert_eq!(current_parent_row(1, &projects), Some(1));
        assert_eq!(
            rows(0),
            [row("Top level", "Clients"), row("Ops", "Ops/Clients")]
        );
        assert_eq!(current_parent_row(0, &projects), Some(0));
    }

    #[test]
    fn an_empty_project_holds_one_row_that_adds_a_connection_to_it() {
        let (listed, projects) = connections();
        let items = listed_connections(&listed, &projects, Some(0));
        let (rows, _) = tree_of(&items, "empty", &[]);
        assert_eq!(rows, ["# Projects", "Empty", "| New connection in Empty…"]);
        let child = items
            .iter()
            .find(|item| item.label == "New connection in Empty…")
            .unwrap();
        assert!(matches!(
            &child.command,
            Command::NewConnectionIn(Some(name)) if name == "Empty"
        ));
    }

    #[test]
    fn a_projects_actions_offer_its_sidebar_view_with_its_own_choice_marked() {
        let rows = |project: &StoredProject| {
            project_action_items(0, std::slice::from_ref(project), Group::Bare)
                .into_iter()
                .filter(|item| item.label.starts_with("Sidebar in "))
                .map(|item| (item.label, item.hint.to_string(), item.command))
                .collect::<Vec<_>>()
        };
        let complex = StoredProject {
            view_mode: Some("complex".into()),
            ..project("Zoo", &[])
        };
        let rows_of_complex = rows(&complex);
        let marked: Vec<(&str, &str)> = rows_of_complex
            .iter()
            .map(|(label, hint, _)| (label.as_str(), hint.as_str()))
            .collect();
        assert_eq!(
            marked,
            [
                ("Sidebar in Zoo: follow the setting", ""),
                ("Sidebar in Zoo: the connection in front", ""),
                ("Sidebar in Zoo: every connection", "current"),
            ]
        );
        assert!(matches!(
            rows_of_complex[0].2,
            Command::SetProjectViewMode(0, None)
        ));
        assert!(matches!(
            rows_of_complex[1].2,
            Command::SetProjectViewMode(0, Some(ViewMode::Simple))
        ));
        assert!(matches!(
            rows_of_complex[2].2,
            Command::SetProjectViewMode(0, Some(ViewMode::Complex))
        ));

        // A project with no choice of its own marks the one that follows.
        let following = rows(&project("Zoo", &[]));
        let current: Vec<&str> = following
            .iter()
            .filter(|(_, hint, _)| hint == "current")
            .map(|(label, ..)| label.as_str())
            .collect();
        assert_eq!(current, ["Sidebar in Zoo: follow the setting"]);
    }

    #[test]
    fn a_projects_actions_offer_its_listing_scope_with_its_own_choice_marked() {
        let rows = |project: &StoredProject| {
            project_action_items(0, std::slice::from_ref(project), Group::Bare)
                .into_iter()
                .filter(|item| item.label.starts_with("Connections in "))
                .map(|item| (item.label, item.hint.to_string(), item.command))
                .collect::<Vec<_>>()
        };
        let current = StoredProject {
            listing_scope: Some("current".into()),
            ..project("Zoo", &[])
        };
        let rows_of_current = rows(&current);
        let marked: Vec<(&str, &str)> = rows_of_current
            .iter()
            .map(|(label, hint, _)| (label.as_str(), hint.as_str()))
            .collect();
        assert_eq!(
            marked,
            [
                ("Connections in Zoo: follow the setting", ""),
                ("Connections in Zoo: only this project", "current"),
                ("Connections in Zoo: every project", ""),
            ]
        );
        assert!(matches!(
            rows_of_current[0].2,
            Command::SetProjectListing(0, None)
        ));
        assert!(matches!(
            rows_of_current[1].2,
            Command::SetProjectListing(0, Some(ListingScope::Current))
        ));
        assert!(matches!(
            rows_of_current[2].2,
            Command::SetProjectListing(0, Some(ListingScope::All))
        ));

        let following = rows(&project("Zoo", &[]));
        let marked: Vec<&str> = following
            .iter()
            .filter(|(_, hint, _)| hint == "current")
            .map(|(label, ..)| label.as_str())
            .collect();
        assert_eq!(marked, ["Connections in Zoo: follow the setting"]);
    }

    #[test]
    fn a_projects_row_folds_on_enter_and_offers_its_actions() {
        let (listed, projects) = connections();
        let items = listed_connections(&listed, &projects, Some(0));
        let billing = items.iter().find(|item| item.label == "Billing").unwrap();
        assert!(matches!(billing.command, Command::ToggleProject(0)));
        assert!(!billing.in_all);
        let actions: Vec<_> = project_action_items(0, &[project("Billing", &[])], Group::Bare)
            .into_iter()
            .map(|item| item.label)
            .collect();
        assert_eq!(
            actions,
            [
                "New connection in Billing…",
                "New project in Billing…",
                "Rename Billing…",
                "Delete Billing…",
                "Sidebar in Billing: follow the setting",
                "Sidebar in Billing: the connection in front",
                "Sidebar in Billing: every connection",
                "Connections in Billing: follow the setting",
                "Connections in Billing: only this project",
                "Connections in Billing: every project",
            ]
        );
        assert!(
            project_action_items(0, &[project("Billing", &[])], Group::Bare)
                .iter()
                .all(|item| waits_for_import(Scope::Commands, &item.command))
        );
    }

    #[test]
    fn with_no_projects_the_connections_are_listed_bare() {
        let (listed, _) = connections();
        let items = listed_connections(&listed, &[], Some(1));
        assert_eq!(
            arranged(&items, Some(Scope::Connections), "", &[]),
            ["Orders", "Scratch", "Ledger", "Warehouse"]
        );
    }

    #[test]
    fn all_lists_only_the_other_connections_in_the_project_in_front() {
        let (listed, projects) = connections();
        let items = listed_connections(&listed, &projects, Some(0));
        assert_eq!(
            arranged(&items, Some(Scope::All), "", &[]),
            ["# Connections", "Ledger"]
        );
    }

    #[test]
    fn a_connection_moves_to_no_project_or_any_project_its_own_marked() {
        let (_, projects) = connections();
        let items = move_items(2, "ledger", &projects);
        let rows: Vec<(&str, &str)> = items
            .iter()
            .map(|item| (item.label.as_str(), item.hint.as_ref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("No project", ""),
                ("Billing", "current"),
                ("Empty", ""),
                ("Analytics", "")
            ]
        );
        assert!(matches!(
            &items[3].command,
            Command::MoveToProject(2, Some(name)) if name == "Analytics"
        ));
        assert!(matches!(items[0].command, Command::MoveToProject(2, None)));
        assert_eq!(current_project_row(2, "ledger", &projects), Some(1));
        assert_eq!(current_project_row(1, "scratch", &projects), Some(0));
    }

    #[test]
    fn the_name_field_offers_one_row_unless_the_name_is_empty_or_taken() {
        let naming = |renaming: Option<&str>| Naming {
            renaming: renaming.map(str::to_string),
            taken: vec!["Billing".into(), "Analytics".into()],
            refusal: None,
        };
        let (items, refusal) = naming_items("  ", &naming(None));
        assert!(items.is_empty() && refusal.is_none());
        let (items, refusal) = naming_items("Billing", &naming(None));
        assert!(items.is_empty());
        assert_eq!(
            refusal.as_deref(),
            Some("A project named Billing already exists.")
        );
        let (items, _) = naming_items(" Ops ", &naming(None));
        assert!(matches!(&items[0].command, Command::CreateProject(name) if name == "Ops"));
        let (items, _) = naming_items("Ops", &naming(Some("Billing")));
        assert!(matches!(
            &items[0].command,
            Command::RenameProject(old, new) if old == "Billing" && new == "Ops"
        ));
    }

    #[test]
    fn a_rename_to_the_name_it_has_offers_no_row() {
        let naming = Naming {
            renaming: Some("Billing".into()),
            taken: vec!["Billing".into()],
            refusal: None,
        };
        let (items, refusal) = naming_items(" Billing ", &naming);
        assert!(items.is_empty());
        assert_eq!(refusal.as_deref(), Some("Type a new name for Billing."));
    }

    #[test]
    fn rows_that_remove_or_switch_connections_are_not_remembered() {
        assert!(remembered(Scope::Commands, &Command::NewQuery));
        assert!(remembered(
            Scope::Commands,
            &Command::PickProject(ProjectVerb::Rename)
        ));
        assert!(!remembered(Scope::Connections, &Command::SwitchProfile(1)));
        assert!(!remembered(Scope::Connections, &Command::NewConnection));
        for command in [
            Command::Confirm(Target::Connection(0)),
            Command::Confirm(Target::Project(0)),
            Command::PickProject(ProjectVerb::Delete),
            Command::RemoveConnection(0),
            Command::DeleteProject("Billing".into()),
            Command::Disconnect,
        ] {
            assert!(!remembered(Scope::Commands, &command));
        }
        assert!(!remembered(Scope::Commands, &Command::RemoveUnavailable(0)));
        assert!(waits_for_import(
            Scope::Commands,
            &Command::RemoveUnavailable(0)
        ));
    }

    #[test]
    fn the_row_that_removes_something_opens_unselected() {
        let rows = [Row::Item(0)];
        assert_eq!(
            opening_selection(Mode::Confirm(Target::Connection(0)), first_item(&rows)),
            None
        );
        assert_eq!(
            opening_selection(Mode::Projects(ProjectVerb::Delete), first_item(&rows)),
            Some(0)
        );
        assert_eq!(step(&rows, None, 1), Some(0));
    }

    #[test]
    fn with_no_projects_the_connections_get_a_header_beside_manage() {
        let (mut listed, _) = connections();
        listed.push(listed_newsroom());
        let mut items = listed_connections(&listed, &[], Some(0));
        items.push(item("New connection…", Scope::Connections, MANAGE));
        assert_eq!(
            arranged(&items, Some(Scope::Connections), "new", &[]),
            ["# Connections", "Newsroom", "# Manage", "New connection…"]
        );
        assert_eq!(
            arranged(&items, Some(Scope::Connections), "newsroom", &[]),
            ["Newsroom"]
        );
    }

    fn listed_newsroom() -> Listed<'static> {
        listed("newsroom", "Newsroom", "localhost")
    }

    #[test]
    fn a_project_named_like_a_group_stays_a_group_of_its_own() {
        let (listed, _) = connections();
        let projects = [
            project(NO_PROJECT, &["ledger"]),
            project(MANAGE, &["warehouse"]),
        ];
        let mut items = listed_connections(&listed, &projects, Some(0));
        items.push(item("New connection…", Scope::Connections, MANAGE));
        assert_eq!(
            arranged(&items, Some(Scope::Connections), "", &[]),
            [
                "# No project",
                "Orders",
                "Scratch",
                "# Projects",
                "No project",
                "Ledger",
                "Manage",
                "Warehouse",
                "# Manage",
                "New connection…"
            ]
        );
    }

    #[test]
    fn a_match_never_runs_from_a_connections_name_into_its_host() {
        let (listed, projects) = connections();
        let items = listed_connections(&listed, &projects, Some(1));
        // "Ledger localhost" as one text would take the r, then the l and o.
        assert!(arranged(&items, Some(Scope::Connections), "rlo", &[]).is_empty());
        assert_eq!(
            arranged(&items, Some(Scope::Connections), "ledg", &[]),
            ["# Projects", "Billing", "Ledger"]
        );
    }

    #[test]
    fn while_an_import_asks_nothing_that_names_a_project_or_a_connection_is_listed() {
        let (listed, projects) = connections();
        let mut items = listed_connections(&listed, &projects, Some(0));
        items.extend([
            Item::new("Run query", icon::RUN, Command::RunQuery),
            Item::new("New connection…", icon::PLUS, Command::NewConnection),
            Item::new("New project…", icon::PLUS, Command::NewProject),
            Item::new(
                "Switch connection…",
                icon::DATABASE,
                Command::SwitchConnection,
            ),
            Item::new(
                "Remove connection…",
                icon::DELETE,
                Command::Confirm(Target::Connection(0)),
            ),
            Item::new(
                "Delete project…",
                icon::DELETE,
                Command::PickProject(ProjectVerb::Delete),
            ),
            Item::new(
                "Remove Orders from Billing",
                icon::LEAVE_PROJECT,
                Command::MoveToProject(0, None),
            ),
            Item::new(
                "New connection in Billing…",
                icon::PLUS,
                Command::NewConnectionIn(Some("Billing".into())),
            ),
            Item::new(
                "Rename Billing…",
                icon::RENAME,
                Command::NameProject(Some(0)),
            ),
        ]);
        items.retain(|item| !waits_for_import(item.scope, &item.command));
        let left: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(left, ["Run query", "New connection…"]);
    }

    #[test]
    fn a_schema_prefix_narrows_to_one_schema() {
        assert_eq!(
            arranged(&sample(), Some(Scope::Objects), "pub ev", &[]),
            ["public.events"]
        );
    }
}
