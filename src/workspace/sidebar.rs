//! The connections sidebar of complex mode: every connection under its
//! project, one tree for the window rather than one per connection.
//!
//! A connection's own rows are the rows simple mode draws for it
//! (`profiles::explorer_content`), under ids that name the connection, so the
//! same table of two connections is two rows. Acting on a row of a connection
//! that is not in front makes it the one in front first: the gate, the mode and
//! the engine a statement meets are always those of the connection it was
//! opened on.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use gpui::{Entity, SharedString, StyledText};
use gpui_base::actions::{SelectDown, SelectUp};
use gpui_component::{
    ActiveTheme as _,
    tooltip::Tooltip,
    tree::{TreeEvent, TreeItem, TreeState},
};

use super::forms::{
    ListedFiles, MenuRow, explorer_menu, file_row_menu, files_group_menu, is_shortcut_row,
    node_items, selection_menu, shortcut_row_menu,
};
use super::profiles::{database_content, explorer_content};
use super::*;
use crate::db::{Levels, Syntax};
use crate::explorer::{
    ExplorerLeaf, FILES_GROUP, Member, PINNED_GROUP, Shortcut, is_schema_row, saved_query,
    schema_row_name,
};
use crate::icons::{queries_group_icon, saved_query_icon};
use crate::session::Binding;
use crate::sidebar::{
    self as model, Content, Listed, Node, NodeAction, NodeKind, OPEN_ROWS_CAP, SelectedNode,
    Selection, SelectionAction, node_actions, schema_row_is_a_database, shown_size,
};
use crate::ui::{Status, clipped_line, row_icon_tinted, status_dot};

/// How wide a row's tooltip grows before it wraps, and how much of a comment it
/// holds: a tooltip has no width of its own and does not scroll, and a comment
/// can be any length.
const TOOLTIP_MAX_WIDTH: f32 = 480.0;
const TOOLTIP_COMMENT_CHARS: usize = 300;

/// What a pinned or foldered object the connection's filter hides says when
/// hovered, so it is not taken for one the server dropped.
pub(super) fn hidden_by_filter() -> &'static str {
    crate::i18n::t("sidebar.hidden_by_filter")
}

/// How far a coloured connection row's fill stops short of its slot, above and
/// below: half of it on each of two such rows makes the gap between them.
const FILLED_ROW_INSET: f32 = layout::SPACE_XS / 2.0;

/// The id of the row of `profile`'s front tab in the connections tree, if
/// the tab has one.
pub(crate) fn front_row_id(profile: &Profile) -> Option<String> {
    if let Some((database, row)) = profile.front_row_elsewhere() {
        return Some(model::listed_row(
            &profile.id,
            profile.config.target().levels(),
            Some(database),
            &row,
        ));
    }
    let row = profile.front_row()?;
    Some(model::listed_row(
        &profile.id,
        profile.config.target().levels(),
        profile.active_database().as_deref(),
        &row,
    ))
}

/// What a connection's row draws from its profile, copied once per frame for
/// the tree's row closure.
struct RowLook {
    color: Option<ConnectionColor>,
    status: Status,
    cached: bool,
    host: String,
    logo: &'static str,
    syntax: Syntax,
    levels: Levels,
    files: ListedFiles,
}

/// The name a test reads a drawn status by.
fn status_name(status: Status) -> &'static str {
    match status {
        Status::Idle => "idle",
        Status::Connecting => "connecting",
        Status::Connected => "connected",
        Status::Failed => "failed",
    }
}

/// The database and schema a New Query Here on `node` binds, by the shape of
/// its connection ([`Binding::for_schema_row`]): a connection row names no
/// database, so its tab is an ordinary one; a database row binds that
/// database; a schema row binds by its connection's levels, and where that is
/// no binding (a connection that switches no database, or a schema whose
/// database is not known) its tab is an ordinary one too.
pub(crate) fn new_query_binding(
    node: &SelectedNode,
    target: Target,
) -> (Option<String>, Option<String>) {
    match node.kind {
        NodeKind::Database => (Some(node.name.clone()), None),
        NodeKind::Schema => {
            match Binding::for_schema_row(target, node.database.as_deref(), &node.name) {
                Some(binding) => (Some(binding.database), binding.schema),
                None => (None, None),
            }
        }
        _ => (None, None),
    }
}

pub(crate) struct ConnectionsSidebar {
    pub(crate) tree: Entity<TreeState>,
    /// What each row stands for, by row id.
    pub(crate) nodes: Arc<HashMap<String, Node>>,
    pub(crate) highlights: Arc<HashMap<String, Vec<Range<usize>>>>,
    pub(crate) shortcuts: Arc<HashMap<String, Shortcut>>,
    /// How many rows each folder row holds, by row id.
    pub(crate) counts: Arc<HashMap<String, usize>>,
    /// How many listed connections the filter could not look inside.
    pub(crate) unsearched: usize,
    /// How many each count is of, where a filter left some out.
    pub(crate) totals: Arc<HashMap<String, usize>>,
    /// What each category row's objects add up to on disk, by row id.
    pub(crate) category_sizes: Arc<HashMap<String, u64>>,
    /// What the tree is narrowed by.
    pub(crate) filter: Entity<InputState>,
    /// The folds the tree had when the first key was typed, which come back
    /// when the field is cleared: while text is in it every kept row is open.
    pub(crate) folds_before_filter: Option<HashMap<String, bool>>,
    /// The rows a modifier click gathered; complex mode only.
    pub(crate) selection: Selection,
    /// Whether the selection is still the one stored, untouched since: rows
    /// of it under a connection that has not loaded yet wait for it, and join
    /// the selection as they appear. A selection of the user's ends it.
    restoring: bool,
    /// The rows the last build closed because nothing had loaded under them.
    unloaded: HashSet<String>,
    /// The rows the last build left folded with their rows left out, and the
    /// row each left-out row hangs from.
    pruned: HashSet<String>,
    hidden: HashMap<String, String>,
    /// Rows the next build opens whatever the folds say: the rows above one
    /// a reveal is after.
    reveal: Vec<String>,
    /// The group the last build was made for, which `None` outer says is no
    /// build yet. A build for another group opens that one.
    group: Option<Option<String>>,
}

impl ConnectionsSidebar {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("sidebar.filter_objects"))
        });
        cx.subscribe(&filter, |workspace, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                workspace.rebuild_connections(cx);
            }
        })
        .detach();
        // The tree emits `Expanded` for a click, `enter` and an arrow, and
        // also for every ancestor a reveal opens, so what listens must be
        // happy to hear it twice (`expand_node`).
        cx.subscribe(&tree, |workspace, _, event: &TreeEvent, cx| {
            if let TreeEvent::Expanded(id) = event {
                workspace.expand_node(id, cx);
            }
            workspace.tree_folded(cx);
        })
        .detach();
        Self {
            tree,
            nodes: Arc::default(),
            highlights: Arc::default(),
            shortcuts: Arc::default(),
            counts: Arc::default(),
            unsearched: 0,
            totals: Arc::default(),
            category_sizes: Arc::default(),
            filter,
            folds_before_filter: None,
            selection: Selection::default(),
            restoring: true,
            unloaded: HashSet::new(),
            pruned: HashSet::new(),
            hidden: HashMap::new(),
            reveal: Vec::new(),
            group: None,
        }
    }
}

impl Workspace {
    /// The tree again from what every connection has loaded. Folds and the
    /// selected row are put back by id, so nothing a landing changes moves the
    /// user's place.
    pub(crate) fn rebuild_connections(&mut self, cx: &mut Context<Self>) {
        if self.view_mode() != model::ViewMode::Complex {
            return;
        }
        let tree = self.connections.tree.clone();
        let state = tree.read(cx);
        let roots: Vec<_> = explorer::roots(state).collect();
        let mut folds = model::held_folds(&roots, &self.connections.unloaded);
        // The tree is the user's unless a filter has opened it: the folds it
        // had are kept aside from the first key, and what it holds in between
        // is not theirs to be remembered.
        if self.connections.folds_before_filter.is_none() {
            self.capture_rows(&roots, &folds);
        }
        // While text is in the filter every kept row is open, so the folds
        // the user had are kept aside from its first key and come back when
        // the field is empty. Read on every rebuild: a landing in the
        // background rebuilds mid-filter, and must not mistake the opened
        // tree for the user's.
        let text = self.connections.filter.read(cx).value();
        let filter = text.trim();
        match (
            filter.is_empty(),
            self.connections.folds_before_filter.take(),
        ) {
            (true, Some(before)) => folds = before,
            (false, None) => self.connections.folds_before_filter = Some(folds.clone()),
            (false, kept) => self.connections.folds_before_filter = kept,
            (true, None) => {}
        }
        // What was stored opens a row once the tree has one to open: the rows
        // the tree holds are as it has them, so a fold made since is kept, and
        // the rest wait for their subtree to load.
        for row in self.profiles.iter().flat_map(|profile| &profile.open_rows) {
            folds.entry(row.clone()).or_insert(true);
        }
        for row in std::mem::take(&mut self.connections.reveal) {
            folds.insert(row, true);
        }
        // The group in front starts open. What the last build left of its
        // fold is only how it started, so it is let go when the front
        // connection has moved to another group; a fold made in the group
        // it stays in is kept.
        let current = self.current_group().map(str::to_string);
        if self.connections.group.as_ref() != Some(&current) {
            folds.remove(&model::group_row(current.as_deref()));
            for project in &self.projects {
                if current
                    .as_deref()
                    .is_some_and(|front| projects::within(front, &project.name))
                {
                    folds.remove(&model::project_row(&project.name));
                }
            }
        }
        let selected = state.selected_item().map(|item| item.id.clone());

        // One matcher across all database names. Highlight only in the
        // later pass that actually draws those names.
        let mut names = explorer::Builder::new(filter);
        let listed = self
            .profiles
            .iter()
            .map(|profile| {
                let levels = profile.config.target().levels();
                let database = profile.active_database();
                // What the filter matches by name it keeps whole: a connection
                // or a database named for it lists everything it has.
                let narrowed = match model::keeps_rows_whole(
                    &mut names,
                    &profile.name,
                    levels,
                    database.as_deref(),
                ) {
                    true => "",
                    false => filter,
                };
                Listed {
                    id: &profile.id,
                    name: &profile.name,
                    content: match (&profile.state, &profile.catalog) {
                        // An unloaded row promises a read on expand. A missing
                        // driver would leave that row showing Loading forever.
                        (ProfileState::Idle, _)
                            if self
                                .driver_manager
                                .missing(profile.config.target())
                                .is_some() =>
                        {
                            Content::Failed(
                                crate::i18n::t("sidebar.install_in_settings_drivers").into(),
                            )
                        }
                        (ProfileState::Idle, _) => Content::Unloaded,
                        (ProfileState::Connecting { .. }, _) | (_, CatalogState::Loading) => {
                            Content::Loading
                        }
                        (ProfileState::Failed(message), _) | (_, CatalogState::Failed(message)) => {
                            Content::Failed(message.clone())
                        }
                        (ProfileState::Connected(_), CatalogState::Loaded(..)) => Content::Loaded(
                            explorer_content(profile, narrowed, self.settings.files_order),
                        ),
                    },
                    databases: match (&profile.state, &profile.catalog) {
                        (ProfileState::Connected(_), CatalogState::Loaded(..))
                            if levels.lists_other_databases() =>
                        {
                            let whole_connection = names.matches(&profile.name);
                            model::other_databases(&profile.databases.names, database.as_deref())
                                .into_iter()
                                .map(|name| {
                                    // A name the filter matches keeps its rows
                                    // whole, as the connection's own does, and
                                    // so does every database of a connection
                                    // named for it. One named for the filter
                                    // alongside it does not.
                                    let whole = whole_connection || names.matches(name);
                                    let narrowed = match whole {
                                        true => "",
                                        false => filter,
                                    };
                                    (name.to_string(), database_content(profile, name, narrowed))
                                })
                                .collect()
                        }
                        _ => Vec::new(),
                    },
                    roles: match (&profile.state, &profile.catalog) {
                        (ProfileState::Connected(_), CatalogState::Loaded(..)) => {
                            Self::roles_listing(profile)
                        }
                        _ => None,
                    },
                    levels,
                    database,
                    databases_left_out: profile.databases.left_out,
                }
            })
            .collect();
        let built = model::build(
            &self.projects,
            listed,
            &folds,
            self.listing_scope(),
            current.as_deref(),
            filter,
        );
        self.connections.group = Some(current);
        self.connections.unloaded = built.unloaded;
        self.connections.pruned = built.pruned;
        self.connections.hidden = built.hidden;
        let front = self
            .profile()
            .map(|profile| SharedString::from(front_row_id(profile).unwrap_or_default()));

        // A row that no longer exists is no longer selected. A filter hides
        // rows without removing them, so it keeps what it hides.
        if filter.is_empty() {
            self.connections
                .selection
                .retain(|id| built.nodes.contains_key(id));
        }
        // No selection of the user's yet, and the tree's row only the one it
        // falls to or one of what came back: what was stored comes back as
        // its rows appear, a connection loading later adding its own.
        let restored = filter.is_empty()
            && self.connections.restoring
            && selected.as_ref().is_none_or(|row| {
                front.as_ref().is_some_and(|front| front == row)
                    || self
                        .connections
                        .selection
                        .rows
                        .iter()
                        .any(|kept| kept == row)
            });
        if restored {
            let rows: Vec<String> = self
                .profiles
                .iter()
                .flat_map(|profile| &profile.selected_rows)
                .filter(|row| built.nodes.contains_key(row.as_str()))
                .cloned()
                .collect();
            if !rows.is_empty() && rows != self.connections.selection.rows {
                self.connections.selection = Selection {
                    anchor: rows.last().cloned(),
                    rows,
                };
            }
        }
        self.remember_selection();
        self.connections.nodes = Arc::new(built.nodes);
        self.connections.highlights = Arc::new(built.highlights);
        self.connections.shortcuts = Arc::new(built.shortcuts);
        self.connections.counts = Arc::new(built.counts);
        self.connections.unsearched = built.unsearched;
        self.connections.totals = Arc::new(built.totals);
        self.connections.category_sizes = Arc::new(built.category_sizes);
        // When the row the tree had is gone, one of the rows still selected
        // is where it goes, so the selection is not left with none of its own.
        let kept = self
            .connections
            .selection
            .rows
            .last()
            .map(|id| SharedString::from(id.clone()));
        tree.update(cx, |tree, cx| {
            tree.set_items(built.items, cx);
            // A row the user moved to stays selected: a landing in the
            // background must not send Enter elsewhere. A selection that has
            // just come back from the file is where the tree goes, not the
            // row it fell to.
            let at = |id: Option<SharedString>| id.and_then(|id| tree.index_of(&id));
            let row = match restored {
                true => at(kept.clone()).or_else(|| at(selected.clone())),
                false => at(selected.clone()).or_else(|| at(kept)),
            }
            .or_else(|| at(front));
            tree.set_selected_index(row, cx);
        });
    }

    /// What the tree holds of every profile's open rows, put on the profile:
    /// the rows open in the tree, then the ones it has no say over yet, which
    /// wait for their subtree to load. `held` is what the tree has a say over.
    /// The rows are written out with the profile at its next save.
    fn capture_rows(&mut self, roots: &[&TreeItem], held: &HashMap<String, bool>) {
        let connections = model::connection_rows(roots);
        for profile in &mut self.profiles {
            let open = model::open_rows_of(&connections, &profile.id);
            profile.open_rows = model::remembered_rows(open, &profile.open_rows, held);
        }
    }

    /// The selection, split between the profiles whose rows it holds. Nothing
    /// is selected until a click has, and nothing is written then, so a
    /// selection that is still on its way back from the file is not lost to
    /// one that was never made.
    fn remember_selection(&mut self) {
        let rows = &self.connections.selection.rows;
        // While it is still the one stored, what is stored is already it, and
        // holds the rows of connections not loaded yet besides.
        if rows.is_empty() || self.connections.restoring {
            return;
        }
        for profile in &mut self.profiles {
            profile.selected_rows = rows
                .iter()
                .filter(|row| model::profile_of_row(row) == Some(profile.id.as_str()))
                .take(OPEN_ROWS_CAP)
                .cloned()
                .collect();
        }
    }

    /// The connections tree as it stands now, put on the profiles that save
    /// it. Not while a filter has opened the tree: its folds are not the
    /// user's.
    pub(crate) fn capture_tree(&mut self, cx: &mut Context<Self>) {
        if self.view_mode() != model::ViewMode::Complex
            || self.connections.folds_before_filter.is_some()
        {
            return;
        }
        let state = self.connections.tree.clone();
        let state = state.read(cx);
        let roots: Vec<_> = explorer::roots(state).collect();
        let held = model::held_folds(&roots, &self.connections.unloaded);
        self.capture_rows(&roots, &held);
        self.remember_selection();
    }

    /// A row of the connections tree was opened or folded: the tree as the
    /// user has it now is what the next start comes back to, and nothing else
    /// saves it.
    fn tree_folded(&mut self, cx: &mut Context<Self>) {
        if self.view_mode() != model::ViewMode::Complex {
            return;
        }
        self.capture_tree(cx);
        // Soon rather than now: a run of folds writes the file once.
        self.remember_profiles_soon(cx);
    }

    /// What a row of one connection's own rows is: the object its leaf opens,
    /// resolved against the catalog that listed it, or the schema it names.
    /// `database` is the one the connections tree lists it under.
    pub(crate) fn row_node(
        &self,
        profile: &str,
        database: Option<&str>,
        inner: &str,
        leaf: Option<ExplorerLeaf>,
    ) -> Option<SelectedNode> {
        let (schema, name, kind) = match leaf {
            Some(leaf) => {
                let (schema, name, kind) = self.object_in(profile, database, leaf.target)?;
                (Some(schema), name, kind)
            }
            None => (None, schema_row_name(inner)?.to_string(), NodeKind::Schema),
        };
        let arguments =
            leaf.and_then(|leaf| self.routine_arguments(profile, database, leaf.target));
        Some(SelectedNode {
            profile: profile.to_string(),
            database: database.map(str::to_string),
            kind,
            name,
            schema,
            arguments,
            leaf,
        })
    }

    /// The node the sidebar has selected, in whichever tree is drawn.
    pub(crate) fn selected_node(&self, cx: &App) -> Option<SelectedNode> {
        if self.view_mode() == model::ViewMode::Complex {
            let id = self.connections.tree.read(cx).selected_item()?.id.clone();
            return self.connections_node(&id);
        }
        let profile = self.profile()?;
        let id = profile
            .session
            .explorer_tree
            .read(cx)
            .selected_item()?
            .id
            .clone();
        let leaf = profile.session.explorer_leaves.get(id.as_ref()).copied();
        self.row_node(&profile.id, None, &id, leaf)
    }

    /// An arrow moves the tree's row alone: a set modifier clicks gathered is
    /// let go of, down to the row the arrow leaves, so arrowing back onto one
    /// of its rows does not gather it again.
    fn let_go_of_gathered(&mut self, window: &Window, cx: &mut Context<Self>) {
        // A row's menu is drawn under the tree, and its arrows move through
        // the items of a menu that acts on the whole set.
        let in_menu = window
            .context_stack()
            .iter()
            .any(|context| context.contains("PopupMenu"));
        if in_menu || self.connections.selection.rows.len() < 2 {
            return;
        }
        if let Some(front) = self.connections.tree.read(cx).selected_item() {
            let front = front.id.to_string();
            self.connections.restoring = false;
            self.connections.selection.click(&front);
            cx.notify();
        }
    }

    /// The ids of the rows the connections tree has selected: the set a
    /// modifier click gathered while the tree's own row is in it, and that
    /// row alone once an arrow or a click has moved the tree off the set.
    pub(crate) fn selected_rows(&self, cx: &App) -> Vec<String> {
        let Some(front) = self
            .connections
            .tree
            .read(cx)
            .selected_item()
            .map(|item| item.id.to_string())
        else {
            return Vec::new();
        };
        let rows = &self.connections.selection.rows;
        match rows.contains(&front) {
            true => rows.clone(),
            false => vec![front],
        }
    }

    /// The nodes of those rows, in the order they were picked.
    pub(crate) fn selected_nodes(&self, cx: &App) -> Vec<SelectedNode> {
        self.nodes_of(&self.selected_rows(cx))
    }

    /// The nodes of the rows `ids` that are nodes an action applies to.
    fn nodes_of(&self, ids: &[String]) -> Vec<SelectedNode> {
        ids.iter()
            .filter_map(|id| self.connections_node(id))
            .collect()
    }

    /// What every one of `nodes` offers: the menu's and the palette's list of
    /// what a selection can do. Pin is withheld unless each is an object of
    /// its connection's own database that a shortcut can hold.
    pub(crate) fn selection_offers(&self, nodes: &[SelectedNode]) -> Vec<SelectionAction> {
        let mut items = Vec::new();
        for node in nodes {
            let Some(profile) = self.profiles.iter().find(|found| found.id == node.profile) else {
                return Vec::new();
            };
            items.push((node.kind, profile.config.target()));
        }
        let mut actions = model::selection_actions(&items);
        let pinnable = |node: &SelectedNode| {
            let own = self
                .profiles
                .iter()
                .find(|found| found.id == node.profile)
                .and_then(|found| found.active_database());
            let elsewhere = node
                .database
                .as_ref()
                .is_some_and(|database| own.as_ref() != Some(database));
            !elsewhere
                && node
                    .leaf
                    .is_some_and(|leaf| self.member_in(&node.profile, leaf.target).is_some())
        };
        if !nodes.iter().all(pinnable) {
            actions.retain(|action| *action != SelectionAction::Pin);
        }
        actions
    }

    /// Opens every row above `id` that the tree has left out, so that the row
    /// is there to be selected and scrolled to. The rows above it that are
    /// drawn are the tree's to open (`TreeState::reveal_item`).
    pub(crate) fn reveal_connections_row(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut above = Vec::new();
        let mut at = id.to_string();
        while let Some(parent) = self.connections.hidden.get(&at) {
            above.push(parent.clone());
            at = parent.clone();
        }
        if above.is_empty() {
            return;
        }
        self.connections.reveal.extend(above);
        self.rebuild_connections(cx);
    }

    /// What a click on the connections tree's row `id` does with `modifiers`
    /// held. Whether the tree is to be kept from its own click: a Cmd-, Ctrl-
    /// or Shift-click on a node changes the selection and nothing else, where
    /// the tree would also move its row and fold or unfold it.
    pub(crate) fn click_connections_row(
        &mut self,
        id: &str,
        opens: bool,
        modifiers: gpui::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if (modifiers.secondary() || modifiers.shift) && self.connections_node(id).is_some() {
            self.connections.restoring = false;
            // The tree's own row is where a range or a toggle starts, whether
            // or not a modifier click has been there before.
            let current = self.selected_rows(cx);
            let selection = &mut self.connections.selection;
            if selection.rows != current {
                *selection = Selection {
                    anchor: current.last().cloned(),
                    rows: current,
                };
            }
            match modifiers.shift {
                true => {
                    let visible = self.visible_nodes(cx);
                    self.connections.selection.extend_to(id, &visible);
                }
                false => self.connections.selection.toggle(id),
            }
            let rows = &self.connections.selection.rows;
            let shown = match rows.iter().any(|row| row == id) {
                true => id.to_string(),
                false => rows.last().cloned().unwrap_or_else(|| id.to_string()),
            };
            self.connections.tree.update(cx, |tree, cx| {
                tree.set_selected_index(tree.index_of(&shown.into()), cx);
            });
            // Nothing folds or opens, so nothing else would save it.
            self.capture_tree(cx);
            self.remember_profiles(cx);
            cx.notify();
            return true;
        }
        self.connections.restoring = false;
        self.connections.selection.click(id);
        // Saved by what the click does next, if it does anything: a fold, a
        // tab opened.
        self.capture_tree(cx);
        if opens {
            self.open_connection_row(id, window, cx);
        }
        false
    }

    /// The ids of the rows the tree is showing that an action applies to.
    fn visible_nodes(&self, cx: &App) -> Vec<String> {
        let tree = self.connections.tree.read(cx);
        (0..)
            .map_while(|ix| tree.entry(ix))
            .map(|entry| entry.item().id.to_string())
            .filter(|id| self.connections_node(id).is_some())
            .collect()
    }

    /// What the connections tree's row `id` is, if it is a node an action
    /// applies to: a connection, a database, a schema or an object.
    pub(crate) fn connections_node(&self, id: &str) -> Option<SelectedNode> {
        let named = |profile: &str, database: Option<&str>, kind, name: String| {
            Some(SelectedNode {
                profile: profile.to_string(),
                database: database.map(str::to_string),
                kind,
                name,
                schema: None,
                arguments: None,
                leaf: None,
            })
        };
        match self.connections.nodes.get(id)? {
            Node::Connection { profile } => {
                let name = self
                    .profiles
                    .iter()
                    .find(|found| found.id == *profile)?
                    .name
                    .clone();
                named(profile, None, NodeKind::Connection, name)
            }
            Node::Database { profile, database } => named(
                profile,
                Some(database),
                NodeKind::Database,
                database.clone(),
            ),
            Node::Row { leaf } => {
                let scoped = model::unscoped(id)?;
                self.row_node(scoped.profile, scoped.database, scoped.inner, *leaf)
            }
            Node::Group
            | Node::Notice
            | Node::Users { .. }
            | Node::RoleGroup { .. }
            | Node::Role { .. } => None,
        }
    }

    /// New Query Here: a query tab on `profile`, which comes to the front
    /// first, so the gate, the mode and the engine its statements meet are
    /// that connection's. Bound to `database` and `schema` where the
    /// connection has them to bind ([`Binding::for_target`]); on a connection
    /// row, which names no database, an ordinary tab on the profile's own
    /// session.
    pub(crate) fn new_query_here(
        &mut self,
        profile: &str,
        database: Option<String>,
        schema: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.profiles.iter().position(|p| p.id == profile) else {
            return;
        };
        if !self.ensure_front(index, cx) {
            return;
        }
        // The connection's own database row is its own session, as an object
        // of it is; a schema of it is still bound, which a tab needs to run in
        // a schema of its own.
        let database = match schema {
            None => self.elsewhere(database),
            Some(_) => database,
        };
        let binding = Binding::for_target(
            self.profiles[index].config.target(),
            database.as_deref(),
            schema.as_deref(),
        );
        self.open_query_tab(binding, window, cx);
    }

    /// A connection row was opened: connect it if it has not been asked to.
    /// Anything else lands here too (a reveal opens every ancestor of its
    /// row, a second expand repeats the first), and does nothing.
    pub(crate) fn expand_node(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        // A row built folded holds one inert row where its rows are: opened,
        // it is built again with them.
        if self.connections.pruned.contains(id.as_str()) {
            self.rebuild_connections(cx);
        }
        match self.connections.nodes.get(id.as_str()) {
            Some(Node::Connection { profile }) => {
                let profile = profile.clone();
                let Some(index) = self.profiles.iter().position(|p| p.id == profile) else {
                    return;
                };
                if matches!(
                    self.profiles[index].state,
                    ProfileState::Idle | ProfileState::Failed(_)
                ) {
                    if self
                        .missing_driver(self.profiles[index].config.target())
                        .is_some()
                    {
                        return;
                    }
                    self.begin_connect(index, cx);
                    return;
                }
                // Connected before the tree was in complex mode, or before
                // the server said what it holds: listed once, here.
                let profile = &self.profiles[index];
                if matches!(profile.catalog, CatalogState::Loaded(..))
                    && !profile.showing_cached_catalog()
                    && profile.databases.names.is_empty()
                {
                    let (id, generation) = (profile.id.clone(), profile.generation);
                    self.list_databases(&id, generation, cx);
                }
            }
            Some(Node::Database { profile, database }) => {
                let (profile, database) = (profile.clone(), database.clone());
                let Some(profile) = self.profiles.iter().find(|p| p.id == profile) else {
                    return;
                };
                // The connection's own database is read over its own
                // session; another is read over one of its own, opened on its
                // first expand and again after a failure to open it.
                let own = profile.active_database().as_deref() == Some(database.as_str());
                let reading = profile.bound.contains_key(&database)
                    || matches!(
                        profile.database_catalogs.get(&database),
                        Some(CatalogState::Loading | CatalogState::Loaded(..))
                    );
                if !own && !reading {
                    let id = profile.id.clone();
                    self.open_database(&id, database, cx);
                }
            }
            // A schema of the connection's own catalog listed unread is read
            // when its row opens.
            Some(Node::Row { leaf: None }) => {
                let read = model::unscoped(id).and_then(|scoped| {
                    let schema = schema_row_name(scoped.inner)?;
                    scoped
                        .database
                        .is_none()
                        .then(|| (scoped.profile.to_string(), schema.to_string()))
                });
                if let Some((profile, schema)) = read {
                    self.read_schema(&profile, &schema, cx);
                }
            }
            // Read when first opened, and again after a failure.
            Some(Node::Users { profile }) => {
                let profile = profile.clone();
                if self.profiles.iter().any(|found| {
                    found.id == profile
                        && matches!(found.roles, RolesState::Unloaded | RolesState::Failed(_))
                }) {
                    self.load_roles(&profile, cx);
                }
            }
            _ => {}
        }
    }

    /// What a click, or `enter`, on the row `id` does when the row opens
    /// something: the connection it belongs to comes to the front, then the
    /// object or the saved query opens on it. Whether it was one that does.
    pub(crate) fn open_connection_row(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.connections.nodes.get(id) {
            Some(Node::Users { profile }) => {
                let profile = profile.clone();
                self.open_users(&profile, None, window, cx);
                return true;
            }
            Some(Node::Role { profile, name, .. }) => {
                let (profile, name) = (profile.clone(), name.clone());
                self.open_users(&profile, Some(name), window, cx);
                return true;
            }
            _ => {}
        }
        let Some(model::Scoped {
            profile,
            database,
            inner: row,
        }) = model::unscoped(id)
        else {
            return false;
        };
        let Some(index) = self.profiles.iter().position(|p| p.id == profile) else {
            return false;
        };
        // A row under another database opens through the catalog read for it,
        // and only an object does: the connection's saved queries and
        // shortcuts are not listed there.
        let elsewhere = database
            .filter(|database| self.profiles[index].active_database().as_deref() != Some(database))
            .map(str::to_string);
        let leaf = match self.connections.nodes.get(id) {
            Some(Node::Row { leaf }) => *leaf,
            _ => None,
        };
        let query = saved_query(row)
            .or_else(|| self.connections.shortcuts.get(id).and_then(Shortcut::query))
            .map(str::to_string)
            .filter(|_| elsewhere.is_none());
        let file = self.profiles[index]
            .listed_files()
            .into_iter()
            .find(|path| explorer::file_row(path) == row);
        let hidden = self
            .connections
            .shortcuts
            .get(id)
            .and_then(Shortcut::hidden_relation)
            .filter(|_| elsewhere.is_none())
            .map(|(object, kind)| (object.clone(), kind));
        if leaf.is_none() && query.is_none() && file.is_none() && hidden.is_none() {
            return false;
        }
        if !self.ensure_front(index, cx) {
            return true;
        }
        if let Some(path) = file {
            self.open_listed_file(path, window, cx);
            return true;
        }
        match (query, leaf, elsewhere) {
            (Some(name), ..) => self.open_saved_query(name, window, cx),
            (None, Some(leaf), Some(database)) => {
                self.open_object_on(profile, database, leaf.target, window, cx)
            }
            (None, Some(leaf), None) => self.open_explorer_target(leaf.target, window, cx),
            (None, None, _) => {
                if let Some((object, kind)) = hidden {
                    self.open_hidden_relation(&object, kind, window, cx);
                }
            }
        }
        true
    }

    pub(crate) fn render_connections(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let workspace = cx.entity().downgrade();
        let nodes = self.connections.nodes.clone();
        let highlights = self.connections.highlights.clone();
        let shortcuts = self.connections.shortcuts.clone();
        let counts = self.connections.counts.clone();
        let totals = self.connections.totals.clone();
        let category_sizes = self.connections.category_sizes.clone();
        let show_host = self.settings.show_host;
        // What a connection's row says about it, read from the profile on
        // every frame rather than baked into the tree, so a colour or a state
        // shows on the next frame without a rebuild.
        let looks: HashMap<String, RowLook> = self
            .profiles
            .iter()
            .map(|profile| {
                (
                    profile.id.clone(),
                    RowLook {
                        color: profile.color,
                        status: Status::from(&profile.state),
                        cached: profile.showing_cached_catalog(),
                        host: if show_host {
                            profile.config.endpoint()
                        } else {
                            String::new()
                        },
                        logo: profile.config.target().logo(),
                        syntax: profile.config.engine().syntax(),
                        levels: profile.config.target().levels(),
                        files: ListedFiles::of(profile),
                    },
                )
            })
            .collect();
        // The rows a modifier click gathered, which the tree does not know to
        // draw as selected: a lone row is the tree's own.
        let selected = Arc::new(self.selected_rows(cx));
        let gathered: HashSet<String> = Some(selected.as_slice())
            .filter(|rows| rows.len() > 1)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let menu_workspace = workspace.clone();
        let menu_shortcuts = shortcuts.clone();
        let menu_selected = selected.clone();
        let (density, show_sizes, show_counts) = (
            self.settings.density,
            self.settings.show_sizes,
            self.settings.show_counts,
        );
        let state = &self.connections.tree;
        let tree = render_tree(state, move |index, entry, selected, _, cx| {
            let t = *theme(cx);
            let id = entry.item().id.as_str();
            let node = nodes.get(id);
            let scoped = model::unscoped(id);
            let inner = scoped.as_ref().map(|scoped| scoped.inner);
            let target = match (node, &scoped) {
                (Some(Node::Connection { profile }), _) => looks.get(profile.as_str()),
                (_, Some(scoped)) => looks.get(scoped.profile),
                _ => None,
            };
            let leaf = match node {
                Some(Node::Row { leaf }) => *leaf,
                _ => None,
            };
            let shortcut = shortcuts.get(id);
            let missing = matches!(shortcut, Some(Shortcut::Member { missing: true, .. }));
            let hidden = matches!(shortcut, Some(Shortcut::Member { hidden: true, .. }));
            let hidden_relation = shortcut.and_then(Shortcut::hidden_relation).is_some();
            let query = inner
                .and_then(saved_query)
                .or_else(|| shortcut.and_then(Shortcut::query));
            let listed = scoped
                .as_ref()
                .and_then(|scoped| Some((&target?.files, scoped.inner)));
            let file = listed.and_then(|(files, row)| files.paths.get(row).cloned());
            let file_missing = listed.is_some_and(|(files, row)| files.missing.contains(row));
            let pinned_group = inner == Some(PINNED_GROUP);
            let schema_row = inner.is_some_and(is_schema_row);
            let folder_shortcut = matches!(shortcut, Some(Shortcut::Folder(_)));
            let label = entry.item().label.clone();
            let matched = highlights.get(id).map_or(&[][..], Vec::as_slice);

            let (label, row) = match node {
                Some(Node::Notice) => (
                    StyledText::new(label),
                    ListItem::new(index).text_color(t.text_muted),
                ),
                _ if missing || file_missing => (
                    highlighted(label, matched, t),
                    ListItem::new(index).text_color(t.text_muted),
                ),
                _ if leaf.is_some()
                    || query.is_some()
                    || file.is_some()
                    || folder_shortcut
                    || hidden_relation =>
                {
                    (
                        highlighted(label, matched, t),
                        ListItem::new(index).text_color(t.text),
                    )
                }
                Some(Node::Role { .. } | Node::RoleGroup { .. }) => (
                    highlighted(label, matched, t),
                    ListItem::new(index).text_color(t.text),
                ),
                Some(
                    Node::Group
                    | Node::Connection { .. }
                    | Node::Database { .. }
                    | Node::Users { .. },
                ) => (
                    highlighted(label, matched, t),
                    ListItem::new(index)
                        .text_color(t.text)
                        .font_weight(FontWeight::MEDIUM),
                ),
                _ if schema_row => (
                    highlighted(label, matched, t),
                    ListItem::new(index)
                        .text_color(t.text)
                        .font_weight(FontWeight::MEDIUM),
                ),
                // A category only labels the run of objects under it.
                _ => (
                    StyledText::new(label.to_uppercase()),
                    ListItem::new(index)
                        .text_color(t.text_muted)
                        .font_weight(FontWeight::MEDIUM),
                ),
            };
            // A folder shows which way it is facing; an object shows what kind
            // of object it is. Both occupy the same slot, so the labels line up.
            let lead = match (node, leaf, shortcut) {
                (Some(Node::Notice), ..) => None,
                (Some(Node::Role { login: true, .. }), ..) => Some(icon::USER),
                (Some(Node::Role { login: false, .. }), ..) => Some(icon::LOCK),
                (_, Some(leaf), _) => Some(object_icon(leaf.kind)),
                (
                    _,
                    None,
                    Some(Shortcut::Member {
                        member: Member::Object(object),
                        ..
                    }),
                ) => Some(object_icon(object.kind)),
                _ if query.is_some() || file.is_some() || missing => {
                    target.map(|look| saved_query_icon(look.syntax))
                }
                _ if entry.is_expanded() => Some(icon::CHEVRON_DOWN),
                _ => Some(icon::CHEVRON_RIGHT),
            };
            let heading = match node {
                Some(Node::Group) => Some(icon::PROJECT),
                Some(Node::Connection { .. }) => target.map(|look| look.logo),
                Some(Node::Database { .. }) => Some(icon::DATABASE),
                Some(Node::Users { .. }) => Some(icon::USERS),
                Some(Node::RoleGroup { logins: true, .. }) => Some(icon::USER),
                Some(Node::RoleGroup { logins: false, .. }) => Some(icon::USERS),
                _ if inner == Some(FILES_GROUP) => {
                    target.map(|look| queries_group_icon(look.syntax))
                }
                _ if pinned_group => Some(icon::PIN),
                // A shape that lists databases as schemas, or whose one
                // schema is its database, draws that row as a database.
                _ if schema_row => Some(
                    match target.is_some_and(|look| schema_row_is_a_database(look.levels)) {
                        true => icon::DATABASE,
                        false => icon::SCHEMA,
                    },
                ),
                _ if folder_shortcut => Some(icon::FOLDER),
                _ => None,
            };
            let connection = match node {
                Some(Node::Connection { profile }) => target.map(|look| (profile.as_str(), look)),
                _ => None,
            };
            let host = connection
                .map(|(_, look)| look.host.as_str())
                .filter(|host| !host.is_empty());
            let note = if connection.is_some_and(|(_, look)| look.cached) {
                Some(crate::i18n::t("sidebar.cached").to_string())
            } else {
                counts
                    .get(id)
                    .filter(|_| show_counts)
                    .map(|count| model::count_label(*count, totals.get(id).copied()))
            };
            // The fill sits under the row's own content; `ListItem` draws the
            // selection and the hover over it, so a selected row still reads
            // as selected.
            let row = row
                .mx(px(layout::SPACE_XS))
                .rounded(px(layout::RADIUS_CONTROL))
                .when_some(connection.and_then(|(_, look)| look.color), |row, color| {
                    row.bg(color.fill())
                })
                .when(gathered.contains(id), |row| {
                    // What the tree draws its own selected row with.
                    row.bg(match cx.theme().list.active_highlight {
                        true => cx.theme().list_active,
                        false => cx.theme().accent,
                    })
                })
                // `ListItem` sizes its text in `rems`, which tracks the
                // library's 16 rather than dbdelve's body size.
                .text_size(px(layout::chrome(layout::TEXT_MD)))
                // The tree gives every row the height of its first, so each
                // is told its density's. A coloured connection's fill is
                // inset by a margin that keeps that height, so two of them
                // one under the other read as two rows, not one band.
                .map(|row| match connection.and_then(|(_, look)| look.color) {
                    Some(_) => row
                        .h(px(layout::chrome(
                            density.row_height() - 2.0 * FILLED_ROW_INSET,
                        )))
                        .my(px(layout::chrome(FILLED_ROW_INSET))),
                    None => row.h(px(layout::chrome(density.row_height()))),
                })
                .pl(px(
                    layout::SPACE_SM + entry.depth() as f32 * density.indent()
                ))
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .min_w_0()
                        .flex_1()
                        .children(tree_marker(
                            t,
                            selected || gathered.contains(id),
                            entry.depth(),
                            density.indent(),
                        ))
                        .when_some(lead, |row, path| {
                            row.child(match missing || file_missing {
                                true => row_icon_tinted(t, path, None).into_any_element(),
                                false => row_icon(t, path).into_any_element(),
                            })
                        })
                        .when_some(heading, |row, path| {
                            row.child(match connection {
                                Some((profile, look)) => {
                                    let profile = profile.to_string();
                                    div()
                                        .flex_none()
                                        .debug_selector(move || {
                                            format!("connections-logo-{profile}")
                                        })
                                        .child(row_icon_tinted(t, path, look.color))
                                        .into_any_element()
                                }
                                // Users and roles wears the accent the
                                // design draws it in.
                                None if matches!(node, Some(Node::Users { .. })) => {
                                    row_icon_tinted(t, path, Some(ConnectionColor::Purple))
                                        .into_any_element()
                                }
                                None => row_icon(t, path).into_any_element(),
                            })
                        })
                        // The count sits right after the name as a note on
                        // it, and never shortens; the name does, once the
                        // host after them both has given up its room.
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(layout::SPACE_XS))
                                .min_w_0()
                                .when(connection.zip(host).is_none(), |named| named.flex_1())
                                .map(|named| {
                                    let name = div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(label);
                                    named.child(match connection {
                                        Some((profile, _)) => {
                                            let profile = profile.to_string();
                                            name.debug_selector(move || {
                                                format!("connections-name-{profile}")
                                            })
                                        }
                                        None => name,
                                    })
                                })
                                .when_some(note, |named, note| {
                                    let tag = connection.map(|(profile, _)| profile.to_string());
                                    named.child(
                                        div()
                                            .flex_none()
                                            .whitespace_nowrap()
                                            .text_color(t.text_faint)
                                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                                            .when_some(tag, |count, profile| {
                                                count.debug_selector(move || {
                                                    format!("connections-count-{profile}")
                                                })
                                            })
                                            .child(note),
                                    )
                                }),
                        )
                        // The host takes only the room the name leaves. A row
                        // without one gives that room to the name, which keeps
                        // the size and the dot at the right edge and adds no
                        // gap of its own.
                        .when_some(connection.zip(host), |row, ((profile, _), host)| {
                            let profile = profile.to_string();
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_color(t.text_faint)
                                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                                    .debug_selector(move || format!("connections-host-{profile}"))
                                    .child(host.to_string()),
                            )
                        })
                        .when_some(
                            shown_size(
                                leaf.and_then(|leaf| leaf.size)
                                    .or_else(|| category_sizes.get(id).copied()),
                                show_sizes,
                            ),
                            |row, size| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .whitespace_nowrap()
                                        .text_color(t.text_faint)
                                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                                        .child(human_bytes(size)),
                                )
                            },
                        )
                        // The user's own connection, in a slot as wide as the
                        // icon column.
                        .when_some(connection, |row, (profile, look)| {
                            let (slot, dot) = (profile.to_string(), profile.to_string());
                            let status = look.status;
                            row.child(
                                div()
                                    .flex_none()
                                    .size(px(layout::chrome(layout::ICON_SIZE)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .debug_selector(move || format!("connections-status-{slot}"))
                                    .child(status_dot(t, status).debug_selector(move || {
                                        format!("connections-dot-{dot}-{}", status_name(status))
                                    })),
                            )
                        })
                        .when_some(
                            connection.and_then(|(profile, look)| look.color.map(|_| profile)),
                            |row, profile| {
                                let profile = profile.to_string();
                                row.debug_selector(move || format!("connections-fill-{profile}"))
                            },
                        ),
                )
                .debug_selector(move || format!("connections-row-{index}"))
                .when_some(leaf.filter(|_| !hidden), |row, leaf| {
                    let (id, workspace) = (entry.item().id.clone(), workspace.clone());
                    leaf_tip(row, entry.item(), leaf, move |cx| {
                        let scoped = model::unscoped(&id)?;
                        let workspace = workspace.upgrade()?;
                        let comment = workspace.read(cx).relation_comment(
                            scoped.profile,
                            scoped.database,
                            leaf.target,
                        )?;
                        Some(comment.to_string())
                    })
                })
                .when_some(file.clone(), |row, path| {
                    row.tooltip(move |window, cx| {
                        Tooltip::new(path.display().to_string()).build(window, cx)
                    })
                })
                .when(hidden, |row| {
                    row.tooltip(|window, cx| Tooltip::new(hidden_by_filter()).build(window, cx))
                });
            if matches!(node, Some(Node::Notice)) {
                return row;
            }
            let opens = !missing
                && (leaf.is_some()
                    || hidden_relation
                    || query.is_some()
                    || file.is_some()
                    || matches!(node, Some(Node::Users { .. } | Node::Role { .. })));
            let workspace = workspace.clone();
            let id = id.to_string();
            row.on_click(move |event, window, cx| {
                let modifiers = event.modifiers();
                let gathered = workspace.update(cx, |workspace, cx| {
                    workspace.click_connections_row(&id, opens, modifiers, window, cx)
                });
                if gathered.unwrap_or(false) {
                    cx.stop_propagation();
                }
            })
        })
        .context_menu(move |_, entry, menu, window, cx| {
            let id = entry.item().id.as_str();
            let Some(entity) = menu_workspace.upgrade() else {
                return menu;
            };
            let state = entity.read(cx);
            // A row of several selected is the menu of all of them.
            // As of the last frame: the tree is being updated while its menu
            // is built, so it cannot be read for its row.
            let rows = &menu_selected;
            if rows.len() > 1 && rows.iter().any(|row| row == id) {
                let nodes = state.nodes_of(rows);
                if nodes.len() == rows.len() {
                    let kinds: Vec<_> = nodes.iter().map(|node| node.kind).collect();
                    return selection_menu(
                        menu,
                        model::selection_header(&kinds),
                        state.selection_offers(&nodes),
                        &menu_workspace,
                    );
                }
            }
            let shortcut = menu_shortcuts.get(id).cloned();
            if model::unscoped(id).is_some_and(|scoped| scoped.inner == FILES_GROUP) {
                return files_group_menu(menu, state.settings.files_order, &menu_workspace);
            }
            if let Some(scoped) = model::unscoped(id)
                && let Some(profile) = state.profiles.iter().find(|p| p.id == scoped.profile)
                && let Some(path) = ListedFiles::of(profile).paths.get(scoped.inner)
            {
                return file_row_menu(menu, path, &profile.id, &menu_workspace);
            }
            // A Users and roles row: the tab's own actions, for the role.
            if let Some((profile, name, actions)) = state.role_menu(id) {
                return super::users::role_items(
                    menu,
                    &profile,
                    name.as_deref(),
                    actions,
                    &menu_workspace,
                    cx,
                );
            }
            let Some(node) = state.connections_node(id) else {
                // A saved query, a folder, the Pinned group or a pin whose
                // object is gone: the menu simple mode draws for it, but for
                // a Rename…, whose field only simple mode's tree draws.
                let Some(scoped) = model::unscoped(id) else {
                    return menu;
                };
                let Some(profile) = state.profiles.iter().find(|p| p.id == scoped.profile) else {
                    return menu;
                };
                if !is_shortcut_row(scoped.inner, shortcut.as_ref()) {
                    return menu;
                }
                let (profile, shortcuts) = (profile.id.clone(), profile.shortcuts.clone());
                let row = SharedString::from(scoped.inner.to_string());
                return shortcut_row_menu(
                    menu,
                    row,
                    shortcut.as_ref(),
                    &shortcuts,
                    &profile,
                    &menu_workspace,
                    false,
                    window,
                    cx,
                );
            };
            let inner = model::unscoped(id).map(|scoped| scoped.inner.to_string());
            match node.kind {
                NodeKind::Connection | NodeKind::Database => {
                    let Some(profile) =
                        state.profiles.iter().find(|found| found.id == node.profile)
                    else {
                        return menu;
                    };
                    let target = profile.config.target();
                    let filterable = profile.offers_filter();
                    let mut actions = node_actions(node.kind, &node.name, target);
                    actions.retain(|action| match action {
                        NodeAction::FilterDatabases => filterable,
                        NodeAction::ServerReport(_) => profile.connection().is_some(),
                        NodeAction::FilterTables => state.table_scope_of(&node).is_some(),
                        _ => true,
                    });
                    let menu = node_items(menu, &node, actions, &menu_workspace);
                    super::database_tools::tools_menu(menu, &node, &menu_workspace, window, cx)
                }
                // A row of one connection's own rows: the menu simple mode
                // draws for it.
                _ => explorer_menu(
                    menu,
                    MenuRow {
                        id: inner.unwrap_or_default().into(),
                        label: entry.item().label.clone(),
                        profile: node.profile.clone(),
                        database: node.database.clone(),
                        listed: node.database.clone(),
                        leaf: node.leaf,
                        shortcut,
                    },
                    &menu_workspace,
                    window,
                    cx,
                ),
            }
        });
        let t = *theme(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(ui::sidebar_filter(
                &self.connections.filter,
                crate::i18n::t("sidebar.filter_loaded_objects"),
                t,
            ))
            .children(empty_filter(state, &self.connections.filter, t, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .key_context("Explorer")
                    .track_focus(&self.explorer_focus)
                    .on_action(cx.listener(Self::open_sidebar_item))
                    // Before the tree moves its row.
                    .capture_action(cx.listener(|workspace, _: &SelectUp, window, cx| {
                        workspace.let_go_of_gathered(window, cx)
                    }))
                    .capture_action(cx.listener(|workspace, _: &SelectDown, window, cx| {
                        workspace.let_go_of_gathered(window, cx)
                    }))
                    .child(tree),
            )
            .children(unsearched_line(self.connections.unsearched).map(|line| {
                div()
                    .debug_selector(|| "connections-unsearched".into())
                    .flex_shrink_0()
                    .flex()
                    .items_start()
                    .gap(px(layout::SPACE_XS))
                    .px(px(layout::SPACE_SM))
                    .py(px(layout::SPACE_XS))
                    .border_t_1()
                    .border_color(t.border)
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(div().flex_none().child(row_icon(t, icon::SEARCH)))
                    // Wrapped, not clipped: the sidebar is narrow, and a
                    // sentence cut off mid-word says nothing.
                    .child(div().flex_1().min_w_0().child(line))
            }))
    }
}

/// Preserve the full name of a clipped row, over its relation's comment. Wait
/// until hover to read the comment and format the label, since most rows of a
/// large schema are only scrolled past.
pub(super) fn leaf_tip(
    row: ListItem,
    item: &TreeItem,
    leaf: ExplorerLeaf,
    comment: impl Fn(&App) -> Option<String> + 'static,
) -> ListItem {
    let name = item.label.clone();
    row.tooltip(move |window, cx| {
        let kind = crate::palette::kind_label(leaf.kind);
        let title = SharedString::from(format!("{name}  ·  {kind}"));
        let comment = comment(cx)
            .map(|text| SharedString::from(clipped_line(&text, TOOLTIP_COMMENT_CHARS)))
            .filter(|text| !text.is_empty());
        // Bounded in here because the tooltip's own `max_w` cuts its text off
        // rather than wrapping it.
        Tooltip::element(move |_, _| {
            div()
                .debug_selector(|| "leaf-tooltip".into())
                .max_w(px(layout::chrome(TOOLTIP_MAX_WIDTH)))
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_XS))
                .child(title.clone())
                .children(comment.clone())
        })
        .build(window, cx)
    })
}

/// Anchor the selection at the same left edge at every depth. The guide
/// sits under the parent's chevron, outside the icon and label layout.
pub(super) fn tree_marker(t: Theme, selected: bool, depth: usize, step: f32) -> Option<gpui::Div> {
    if !selected && depth == 0 {
        return None;
    }
    let marker = div().absolute().rounded(px(2.));
    Some(if selected {
        marker
            .left(px(3. - layout::SPACE_SM - depth as f32 * step))
            .w(px(3.))
            .h(px(layout::chrome(layout::ICON_SIZE)))
            .bg(t.accent)
    } else {
        marker
            .left(px(layout::chrome(layout::ICON_SIZE) / 2. - step))
            .w(px(1.))
            .top_0()
            .bottom_0()
            .bg(t.border)
    })
}

/// Keep the empty tree mounted so its keyboard context survives filtering.
pub(super) fn empty_filter(
    tree: &Entity<TreeState>,
    filter: &Entity<InputState>,
    t: Theme,
    cx: &App,
) -> Option<gpui::Div> {
    if tree.read(cx).entry(0).is_some() || filter.read(cx).value().trim().is_empty() {
        return None;
    }
    let filter = filter.clone();
    Some(
        div()
            .debug_selector(|| "sidebar-no-matches".into())
            .flex()
            .flex_col()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .mt(px(layout::SPACE_LG))
            .text_size(px(layout::chrome(layout::TEXT_MD)))
            .text_color(t.text_muted)
            .child(row_icon(t, icon::SEARCH))
            .child(crate::i18n::t("palette.crumb.no_matches"))
            .child(
                button(
                    "sidebar-clear-filter",
                    crate::i18n::t("palette.clear_filter"),
                    Tone::Primary,
                    Control::Compact,
                    t,
                )
                .debug_selector(|| "sidebar-clear-filter".into())
                .on_click(move |_, window, cx| {
                    filter.update(cx, |input, cx| {
                        input.clean(window, cx);
                        input.focus(window, cx);
                    });
                }),
            ),
    )
}

/// What the foot of the filtered tree says about the connections the filter
/// could not look inside, or nothing when it looked inside them all.
fn unsearched_line(unsearched: usize) -> Option<String> {
    match unsearched {
        0 => None,
        1 => Some(crate::i18n::t("sidebar.1_connection_is_not_loaded_and_was").into()),
        n => Some(crate::i18n::tf(
            "sidebar.connections_are_not_loaded_and_were_not",
            &[("n", &n)],
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Engine;

    fn node(kind: NodeKind, database: Option<&str>, name: &str) -> SelectedNode {
        SelectedNode {
            profile: "p".into(),
            database: database.map(str::to_string),
            kind,
            name: name.into(),
            schema: None,
            arguments: None,
            leaf: None,
        }
    }

    fn offered(
        engine: Engine,
        database: Option<&str>,
        row: &str,
    ) -> (Option<String>, Option<String>) {
        new_query_binding(
            &node(NodeKind::Schema, database, row),
            Target::built_in(engine),
        )
    }

    #[test]
    fn a_connection_row_opens_an_ordinary_tab_and_a_database_row_a_bound_one() {
        let target = Target::built_in(Engine::Postgres);
        assert_eq!(
            new_query_binding(&node(NodeKind::Connection, None, "Prod"), target),
            (None, None),
            "a connection row names no database"
        );
        assert_eq!(
            new_query_binding(&node(NodeKind::Database, Some("app"), "app"), target),
            (Some("app".into()), None)
        );
    }

    #[test]
    fn a_schema_row_binds_by_the_levels_of_its_connection_and_by_its_id_not_its_label() {
        assert_eq!(
            offered(Engine::Postgres, Some("app"), "we ird/name"),
            (Some("app".into()), Some("we ird/name".into())),
            "a schema under the database it sits in, spelled as the server listed it"
        );
        assert_eq!(
            offered(Engine::MySql, None, "shop"),
            (Some("shop".into()), None),
            "MySQL lists a database as a schema"
        );
        assert_eq!(
            offered(Engine::Sqlite, None, "main"),
            (None, None),
            "a target with no database to switch opens an ordinary tab"
        );
        assert_eq!(
            offered(Engine::Postgres, None, "public"),
            (None, None),
            "so does a schema whose database is not known"
        );
    }
}
