//! The tab strip, the theme, and what a tab asks before it closes.
//!
//! These were methods on `Workspace` in main.rs. Rust lets one inherent
//! impl live in as many modules as it has concerns; they moved out whole.

use super::sidebar::front_row_id;
use super::*;
use crate::actions::{
    FocusSidebar, HidePane, OpenSidebarItem, SplitDown, SplitLeft, SplitRight, SplitUp,
    ToggleResults, ToggleResultsFocus, ToggleSplit,
};
use crate::date_card::{DateCard, holds_keyboard};
use crate::explorer::Shortcut;
use crate::map::{self, Crs, Layer};
use crate::map_view::{MapView, Mount};
use crate::session::{AfterEdits, Pane, PaneTab, PendingDiscard, ResultView, TabSplit};
use crate::sidebar::{ViewMode, connection_row};
use crate::tab_drag::{self, Drag, DragTab, Side, Slot};

impl CloseRelative {
    fn targets(self, tabs: &[Tab], at: usize) -> Vec<Tab> {
        match self {
            Self::Others => tabs.iter().copied().filter(|t| *t != tabs[at]).collect(),
            Self::Left => tabs[..at].to_vec(),
            Self::Right => tabs[at + 1..].to_vec(),
        }
    }
}

/// How tall an Edit mode input grows before it scrolls instead.
pub(super) const ROW_INPUT_MAX_LINES: usize = 8;

/// Where the sidebar's selection goes for the tab in front, whose row is
/// `front`. A selected shortcut to that row keeps it, so opening a pin from
/// the keyboard does not send the selection off to the schema tree's copy.
pub(super) fn front_index(
    tree: &gpui_component::tree::TreeState,
    front: Option<&str>,
    shortcuts: &HashMap<String, Shortcut>,
) -> Option<usize> {
    let front = front?;
    tree.selected_index()
        .filter(|&ix| {
            tree.entry(ix).is_some_and(|entry| {
                crate::explorer::stands_for(&entry.item().id, front, shortcuts)
            })
        })
        .or_else(|| tree.index_of(&front.to_string().into()))
}

impl Workspace {
    pub(crate) fn toggle_sidebar(
        &mut self,
        _: &ToggleSidebar,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_sidebar_hidden(!self.sidebar_hidden, cx);
        cx.notify();
    }

    /// The sidebar's tree takes the keyboard, the sidebar shown if it was put
    /// away, on the row of the tab in front -- or the row last selected, or
    /// the first.
    pub(crate) fn focus_sidebar(
        &mut self,
        _: &FocusSidebar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Over a modal the stroke is the modal's: taking the keyboard out from
        // under one would leave it on screen with no way to answer it.
        if self.palette.is_some() || self.dialog_in_front.get().is_some() || self.form.is_some() {
            return;
        }
        self.set_sidebar_hidden(false, cx);
        cx.notify();
        let Some(profile) = self.profile() else {
            return;
        };
        // The connections tree is always drawn, so it always has a handle a
        // window can be focused on.
        let complex = self.view_mode() == ViewMode::Complex;
        // A handle no element tracks is a window with no dispatch path.
        if !complex && !super::forms::explorer_drawn(profile) {
            return;
        }
        let (front, tree) = match complex {
            // With no object open, the connection in front is the row.
            true => (
                Some(front_row_id(profile).unwrap_or_else(|| connection_row(&profile.id))),
                self.connections.tree.clone(),
            ),
            false => (profile.front_row(), profile.session.explorer_tree.clone()),
        };
        // Rows left out of a folded subtree are built for it first.
        if complex && let Some(front) = front.as_deref() {
            self.reveal_connections_row(front, cx);
        }
        tree.update(cx, |tree, cx| {
            let front = front.map(gpui::SharedString::from).and_then(|id| {
                tree.reveal_item(&id, gpui::ScrollStrategy::Center, cx);
                tree.index_of(&id)
            });
            let row = front.or(tree.selected_index()).or(tree.entry(0).map(|_| 0));
            tree.set_selected_index(row, cx);
            if let Some(row) = row {
                tree.scroll_to_item(row, gpui::ScrollStrategy::Center);
            }
            tree.focus(window, cx);
        });
        // A hand-back asked for earlier, as the palette asks on closing, would
        // take the keyboard straight back.
        if let Some(profile) = self.profile_mut() {
            profile.session.editor_needs_focus = false;
        }
    }

    /// The sidebar's selection moved onto the row of the tab in front, or
    /// off every row when that tab has none listed. Never unfolds a group to
    /// reach it: that is for `focus_sidebar`, which the user asked for.
    pub(crate) fn select_front_row(&self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        if self.split.is_some() && self.view_mode() == ViewMode::Complex {
            self.select_pane_connection(cx);
        }
        let front = profile.front_row();
        let shortcuts = profile.session.explorer_shortcuts.clone();
        profile.session.explorer_tree.update(cx, |tree, cx| {
            let row = front_index(tree, front.as_deref(), &shortcuts);
            tree.set_selected_index(row, cx);
        });
    }

    /// Follow the pane without expanding folded groups, stealing keyboard
    /// focus from the editor, or replacing a deliberate multi-selection.
    pub(super) fn select_pane_connection(&self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        if self.connections.selection.rows.len() > 1 {
            return;
        }
        let front = front_row_id(profile);
        let owner = connection_row(&profile.id);
        self.connections.tree.update(cx, |tree, cx| {
            let row = front
                .and_then(|id| tree.index_of(&id.into()))
                .or_else(|| tree.index_of(&owner.into()));
            tree.set_selected_index(row, cx);
            if let Some(row) = row {
                tree.scroll_to_item(row, gpui::ScrollStrategy::Center);
            }
        });
    }

    /// `enter` on the sidebar's selected row: what a click on it does.
    pub(crate) fn open_sidebar_item(
        &mut self,
        _: &OpenSidebarItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view_mode() == ViewMode::Complex {
            let selected = self
                .connections
                .tree
                .read(cx)
                .selected_entry()
                .map(|entry| (entry.item().id.clone(), entry.is_folder()));
            if let Some((id, folder)) = selected
                && !self.open_connection_row(&id, window, cx)
                && folder
            {
                // Folding is the tree's own, behind its `Confirm`.
                window.dispatch_action(
                    Box::new(gpui_base::actions::Confirm { secondary: false }),
                    cx,
                );
            }
            return;
        }
        let Some(profile) = self.profile() else {
            return;
        };
        let Some((id, folder)) = profile
            .session
            .explorer_tree
            .read(cx)
            .selected_entry()
            .map(|entry| (entry.item().id.clone(), entry.is_folder()))
        else {
            return;
        };
        let leaf = profile.session.explorer_leaves.get(id.as_ref()).copied();
        let query = crate::explorer::saved_query(&id).or_else(|| {
            profile
                .session
                .explorer_shortcuts
                .get(id.as_ref())
                .and_then(|shortcut| shortcut.query())
        });
        let file = profile
            .listed_files()
            .into_iter()
            .find(|path| crate::explorer::file_row(path) == id.as_ref());
        if let Some(path) = file {
            self.open_listed_file(path, window, cx);
        } else if let Some(name) = query {
            self.open_saved_query(name.to_string(), window, cx);
        } else if let Some(leaf) = leaf {
            self.open_explorer_target(leaf.target, window, cx);
        } else if folder {
            // Folding is the tree's own, behind its `Confirm`.
            window.dispatch_action(
                Box::new(gpui_base::actions::Confirm { secondary: false }),
                cx,
            );
        }
    }

    /// Hide the query tab's results pane, giving the editor the whole height,
    /// or bring it back. Only a query tab has one to hide: an opened relation's
    /// rows are what the tab is for.
    pub(crate) fn toggle_results(
        &mut self,
        _: &ToggleResults,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.profile_mut().map(|profile| &mut profile.session) else {
            return;
        };
        let Tab::Query(id) = session.active else {
            return;
        };
        let Some(tab) = session.query_tab_mut(id) else {
            return;
        };
        tab.results_hidden = !tab.results_hidden;
        // The grid and the new-row form beside it are about to be unmounted,
        // and a window focused on either has no path left for the chord that
        // would bring them back.
        if tab.results_hidden {
            self.refocus_front();
        }
        cx.notify();
    }

    /// Table ↔ JSON on the result in front, from the keyboard. Said rather
    /// than ignored when JSON cannot show, as the disabled switch's tooltip says.
    pub(crate) fn toggle_json_results(
        &mut self,
        _: &crate::actions::ToggleJsonResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_result_view(ResultView::Json, window, cx);
    }

    /// Table ↔ Map, as Table ↔ JSON.
    pub(crate) fn toggle_map_results(
        &mut self,
        _: &crate::actions::ToggleMapResults,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_result_view(ResultView::Map, window, cx);
    }

    fn toggle_result_view(
        &mut self,
        view: ResultView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self
            .profile()
            .map_or(ResultView::Table, |profile| profile.session.shown_view(cx));
        let next = if shown == view {
            ResultView::Table
        } else {
            view
        };
        self.set_result_view(next, window, cx);
    }

    /// Show the result in front as `view`, from the switch, a chord or the
    /// palette, or say why not. The palette's row names the view it shows,
    /// so a chord that flipped it while the palette was up does not turn the
    /// row into its opposite.
    pub(crate) fn set_result_view(
        &mut self,
        view: ResultView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.profile().map(|profile| &profile.session) else {
            return;
        };
        if !session.offers_result_views(cx) {
            let phrase = view.phrase();
            // Tree mode is a view of the same rows, not a result without
            // JSON: the switch is there the moment Flat shows again.
            self.note(
                match session.shows_key_tree(session.active) {
                    true => crate::i18n::tf(
                        "tabs.switch_to_flat_to_show_the_result",
                        &[("phrase", &phrase)],
                    ),
                    false => {
                        crate::i18n::tf("tabs.there_is_no_result_to_show", &[("phrase", &phrase)])
                    }
                },
                cx,
            );
            return;
        }
        if !session.offers(view, cx) {
            self.note(
                if view == ResultView::Compare {
                    crate::i18n::t("tabs.comparison_is_available_on_query_tabs")
                } else {
                    crate::i18n::t("tabs.the_result_has_no_geometry_or_geography")
                }
                .into(),
                cx,
            );
            return;
        }
        // The map and JSON show the rows as fetched, so what the row panel's
        // Edit holds is staged first, which blocks them below as any staged
        // edit does, and the Edit is left: off the table it has no row to edit.
        let refused = view != ResultView::Table && self.stage_row_inputs(cx).1;
        let Some(session) = self.profile_mut().map(|profile| &mut profile.session) else {
            return;
        };
        if let Some(why) = session
            .view_blocked(view, cx)
            .or_else(|| refused.then(|| view.after_editing()))
        {
            self.note(why, cx);
            return;
        }
        let Some(results) = session.active_results().cloned() else {
            return;
        };
        let view_focus = session.view_focus.clone();
        let Some(result_views) = session.result_views_mut(session.active) else {
            return;
        };
        result_views.shown = view;
        // The keyboard goes to what shows the result: the grid, the JSON
        // editor, or for the map, which takes no keys, the switch over it.
        match view {
            ResultView::Table => results.focus_handle(cx).focus(window, cx),
            ResultView::Json => result_views
                .json
                .get_or_insert_with(|| views::JsonResults::new(window, cx))
                .editor
                .focus_handle(cx)
                .focus(window, cx),
            ResultView::Chart => {
                result_views.chart.get_or_insert_default();
                view_focus.focus(window, cx);
            }
            ResultView::Map | ResultView::Compare => view_focus.focus(window, cx),
        }
        session.editor_needs_focus = false;
        if view != ResultView::Table
            && let Some((_, editing, _)) = self.active_row_panel()
        {
            *editing = false;
        }
        cx.notify();
    }

    pub(crate) fn toggle_row_panel(
        &mut self,
        _: &ToggleRowPanel,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // With no panel on screen, flipping the flag anyway would open the
        // next selection already folded.
        if !self.row_panel.on_screen.get() {
            return;
        }
        if let Some((folded, _, _)) = self.active_row_panel() {
            *folded = !*folded;
        }
        cx.notify();
    }

    /// Read ↔ Edit. Turning Edit on asks for the mode an edit needs, as a
    /// grid edit does, rather than showing inputs that would refuse every
    /// value typed into them. Turning it off takes the inputs away, and
    /// `sync_row_panel_inputs` stages what the one being typed in holds.
    pub(crate) fn toggle_row_panel_edit(&mut self, cx: &mut Context<Self>) {
        let editing = self
            .active_row_panel()
            .is_some_and(|(_, editing, _)| *editing);
        if !editing && !self.require(Mode::ReadWrite, cx) {
            return;
        }
        // The table can be in front for want of the view the tab chose, which
        // would take its place the moment a run brings it back: editing
        // chooses the table.
        if !editing
            && let Some(session) = self.profile_mut().map(|profile| &mut profile.session)
            && let Some(views) = session.result_views_mut(session.active)
        {
            views.shown = ResultView::Table;
        }
        if let Some((folded, editing, _)) = self.active_row_panel() {
            *editing = !*editing;
            if *editing {
                *folded = false;
            }
            self.row_panel.focus_input = *editing;
        }
        cx.notify();
    }

    /// The keystroke for the pencil. It turns Edit on only where the pencil
    /// is drawn, a row with something in it to edit, but always turns it off,
    /// so a tab whose rows stopped being editable is not left stuck in it.
    pub(crate) fn toggle_row_edit(
        &mut self,
        _: &ToggleRowEdit,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .profile()
            .is_some_and(|profile| !profile.session.shows_table(cx))
        {
            self.note(
                crate::i18n::t("tabs.switch_to_table_to_edit_a_row").into(),
                cx,
            );
            return;
        }
        let editing = self
            .active_row_panel()
            .is_some_and(|(_, editing, _)| *editing);
        let editable = self
            .profile()
            .and_then(|profile| profile.session.active_results())
            .is_some_and(|results| {
                let grid = results.read(cx).delegate();
                grid.selected_row()
                    .is_some_and(|row| grid.row_editable(row))
            });
        if self.row_panel.on_screen.get() && (editing || editable) {
            self.toggle_row_panel_edit(cx);
        }
    }

    /// The tab in front's row-panel state: whether it is folded, whether it
    /// is editing, and what it is filtered by. `None` for a tab with no rows
    /// to inspect.
    pub(crate) fn active_row_panel(
        &mut self,
    ) -> Option<(&mut bool, &mut bool, &mut gpui::SharedString)> {
        let session = &mut self.profile_mut()?.session;
        match session.active {
            Tab::Query(id) => session.query_tab_mut(id).map(|tab| {
                (
                    &mut tab.row_panel_folded,
                    &mut tab.row_panel_editing,
                    &mut tab.row_panel_filter,
                )
            }),
            Tab::Object(id) => match &mut session.objects.iter_mut().find(|tab| tab.id == id)?.body
            {
                ObjectBody::Relation {
                    row_panel_folded,
                    row_panel_editing,
                    row_panel_filter,
                    ..
                } => Some((row_panel_folded, row_panel_editing, row_panel_filter)),
                _ => None,
            },
        }
    }

    /// Draw a map for every spatial field of the selected row, before the
    /// frame so render only reads them. Drawn again when the grid, the row or
    /// the cells in place change.
    pub(crate) fn sync_row_panel_maps(&mut self, cx: &mut Context<Self>) {
        let shown = self.active_row_panel().is_some_and(|(folded, ..)| !*folded);
        let target = shown
            .then(|| {
                let results = self.profile()?.session.active_results()?.clone();
                let row = results.read(cx).delegate().selected_row()?;
                Some((results, row))
            })
            .flatten();
        let Some((results, row)) = target else {
            self.row_panel.maps = None;
            return;
        };
        if self
            .row_panel
            .maps
            .as_ref()
            .is_some_and(|maps| maps.of(&results, row, cx))
        {
            return;
        }
        // ponytail: parsed on the frame thread, about 75 ms for a value of a
        // million vertices, once per row and revision rather than per frame.
        // Parsing in `spawn_blocking` and installing the views when it lands
        // is the upgrade, once a placeholder keeps the panel from jumping.
        let (revision, shapes) = {
            let grid = results.read(cx).delegate();
            let shapes: Vec<_> = grid
                .columns()
                .iter()
                .enumerate()
                .map(|(col, column)| {
                    let data_type = column
                        .data_type
                        .as_deref()
                        .filter(|data_type| db::is_spatial_type(data_type))?;
                    let geometry = map::parse(grid.cell(row, col)?)?;
                    let crs = Crs::detect(data_type, &geometry);
                    let layer = Layer::new(crs, [(row, geometry.shapes)]);
                    (!layer.features.is_empty()).then_some(layer)
                })
                .collect();
            (grid.fetched_revision(), shapes)
        };
        let views = shapes
            .into_iter()
            .map(|layer| {
                let layer = layer?;
                Some(cx.new(|cx| MapView::new(layer, Some(row), Mount::Field, cx)))
            })
            .collect();
        self.row_panel.maps = Some(views::RowMaps {
            grid: results,
            row,
            revision,
            views,
        });
    }

    /// Give Edit mode an input for every editable field of the selected row,
    /// from render for the window an input needs. Built for the grid and row
    /// in front, and built again when either changes; an input already there
    /// is refilled when its cell changed under it -- an edit in the grid, a
    /// discard, a refresh -- unless it is the one being typed in.
    pub(crate) fn sync_row_panel_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editing = self
            .active_row_panel()
            .is_some_and(|(folded, editing, _)| *editing && !*folded);
        let target = editing
            .then(|| {
                let profile = self.profile()?;
                let results = profile.session.active_results()?.clone();
                let row = results.read(cx).delegate().selected_row()?;
                Some((results, row, profile.id.clone(), profile.session.active))
            })
            .flatten();
        if self.row_panel.inputs.as_ref().is_some_and(|inputs| {
            !target
                .as_ref()
                .is_some_and(|(results, row, ..)| inputs.name(results, *row, cx))
        }) {
            self.drop_row_inputs(window, cx);
        }
        let was_typing = self.row_panel.typing.take();
        let Some((results, row, profile, tab)) = target else {
            return;
        };
        let rows = results.read(cx).delegate().rows_id();
        let inputs = self
            .row_panel
            .inputs
            .get_or_insert_with(|| views::RowInputs {
                grid: results.clone(),
                profile,
                tab,
                row,
                rows,
                fields: Vec::new(),
            });
        // Only the cells that need an input made or refilled are copied out,
        // since this runs every frame and a value can be a whole document.
        type Binary = Option<(Option<result_grid::BinaryForm>, Option<NewValue>, u64)>;
        let changed: Vec<(usize, Option<(gpui::SharedString, Binary)>)> = {
            let grid = results.read(cx).delegate();
            inputs.fields.resize_with(grid.columns().len(), || None);
            inputs
                .fields
                .iter()
                .enumerate()
                .filter_map(|(col, field)| {
                    if !grid.editable(row, col) {
                        return field.is_some().then_some((col, None));
                    }
                    let binary = grid.binary_seed_key(row, col);
                    // A binary seed decodes the whole value, so it is made
                    // again only when what it is made from changed.
                    if binary.is_some()
                        && field.as_ref().is_some_and(|field| {
                            field.binary.as_ref().map(|(form, pending, replaced)| {
                                (*form, pending.as_ref(), *replaced)
                            }) == binary
                        })
                    {
                        return None;
                    }
                    let seed = grid.edit_seed(row, col);
                    let binary =
                        binary.map(|(form, pending, replaced)| (form, pending.cloned(), replaced));
                    (field
                        .as_ref()
                        .map(|field| (field.seed.as_ref(), &field.binary))
                        != Some((seed.as_ref(), &binary)))
                    .then(|| {
                        let seed = gpui::SharedString::from(seed.into_owned());
                        (col, Some((seed, binary)))
                    })
                })
                .collect()
        };
        for (col, seed) in changed {
            let slot = &mut inputs.fields[col];
            let (seed, binary) = match seed {
                Some((seed, binary)) => (Some(seed), binary),
                None => (None, None),
            };
            match (slot.as_mut(), seed) {
                (_, None) => {
                    if slot.as_ref().is_some_and(|field| {
                        field.input.focus_handle(cx).is_focused(window)
                            || holds_keyboard(&field.date_card, window, cx)
                    }) {
                        refocus_front_later(window, cx);
                    }
                    *slot = None;
                }
                (Some(field), Some(seed)) => {
                    // Text typed and not staged yet is kept over a change made
                    // elsewhere; anything else follows the cell. Bytes typed
                    // in another form would be read in this one, so a new
                    // form refills the input whatever it holds.
                    let typed = field.input.read(cx).value();
                    let reformed = field
                        .binary
                        .as_ref()
                        .zip(binary.as_ref())
                        .is_some_and(|((was, _, _), (now, _, _))| was != now);
                    if typed != field.seed && typed != seed && !reformed {
                        continue;
                    }
                    if typed != seed {
                        field
                            .input
                            .update(cx, |input, cx| input.set_value(seed.clone(), window, cx));
                        // Refilled and not typed: narrowed to it, the list
                        // would be that one value.
                        if let Some(choices) = &mut field.choices {
                            choices.open(seed.clone());
                        }
                    }
                    if let Some(card) = &field.date_card {
                        card.update(cx, |card, cx| card.forget_time(window, cx));
                    }
                    field.seed = seed;
                    field.binary = binary;
                }
                (None, Some(seed)) => {
                    let input = cx.new(|cx| {
                        gpui_component::input::TextareaState::new(window, cx)
                            .auto_grow(1, ROW_INPUT_MAX_LINES)
                            .submit_on_enter(true)
                    });
                    input.update(cx, |input, cx| input.set_value(seed.clone(), window, cx));
                    cx.subscribe(&input, |workspace, input, event: &InputEvent, cx| {
                        // `shift-enter` is a newline in the value, not a commit.
                        if matches!(
                            event,
                            InputEvent::PressEnter { shift: false, .. } | InputEvent::Blur
                        ) {
                            workspace.commit_row_input(&input, cx);
                        }
                    })
                    .detach();
                    *slot = Some(views::RowInput {
                        input,
                        seed,
                        binary,
                        choices: None,
                        date_card: None,
                    });
                }
            }
        }
        self.row_panel.typing = inputs.fields.iter().position(|field| {
            field.as_ref().is_some_and(|field| {
                field.input.focus_handle(cx).is_focused(window)
                    || holds_keyboard(&field.date_card, window, cx)
            })
        });
        // The list under the field being typed in opens as the field is
        // entered and follows its text from there. Asked again while there is
        // none, since the structure that names the values can land late.
        if let Some(col) = self.row_panel.typing
            && let Some(field) = inputs.fields.get_mut(col).and_then(Option::as_mut)
        {
            let text = field.input.read(cx).value();
            match &mut field.choices {
                Some(choices) if was_typing == Some(col) => {
                    let grid = results.read(cx).delegate();
                    choices.offer(grid.offers_null(col), grid.offers_default(col));
                    choices.narrow(&text);
                }
                choices => {
                    // Landed late, under text already typed: opened on what
                    // the field held before that, and narrowed to the text.
                    let seed = if was_typing == Some(col) {
                        field.seed.clone()
                    } else {
                        text.clone()
                    };
                    *choices = results.read(cx).delegate().choices_for(col, seed);
                    if let Some(choices) = choices {
                        choices.narrow(&text);
                        field.date_card = None;
                    }
                }
            }
            if field.choices.is_none()
                && field.date_card.is_none()
                && let Some(kind) = results.read(cx).delegate().temporal(row, col)
            {
                let card = cx.new(|cx| DateCard::new(kind, text.clone(), window, cx));
                cx.observe(&card, |_, _, cx| cx.notify()).detach();
                cx.subscribe_in(&card, window, Self::on_row_date_card)
                    .detach();
                field.date_card = Some(card);
            }
            if let Some(card) = &field.date_card {
                card.update(cx, |card, cx| {
                    card.follow(&text, window, cx);
                    if was_typing != Some(col) {
                        card.open(window, cx);
                    }
                });
            }
        }
        if std::mem::take(&mut self.row_panel.focus_input) {
            let active = results
                .read(cx)
                .delegate()
                .active()
                .filter(|(at, _)| *at == row)
                .and_then(|(_, col)| inputs.fields.get(col)?.as_ref());
            if let Some(field) = active.or_else(|| inputs.fields.iter().flatten().next()) {
                field.input.update(cx, |input, cx| input.focus(window, cx));
            }
        }
        // A pick the mode refused is still in its field. Leaving the input
        // stages it by the input's blur; leaving the time field raises none.
        if self.row_panel.typing != was_typing
            && let Some(left) = was_typing.and_then(|col| inputs.fields.get(col)?.as_ref())
            && let Some(card) = &left.date_card
        {
            let input = left.input.clone();
            if self.dialog_in_front.get().is_some() {
                if self.focus_before_dialog.borrow().as_ref() == Some(&card.read(cx).time_focus(cx))
                {
                    self.focus_before_dialog
                        .replace(Some(input.focus_handle(cx)));
                    card.update(cx, |card, _| card.interrupt());
                }
            } else {
                self.commit_row_input(&input, cx);
            }
        }
    }

    /// `up` off a field's first line or `down` off its last: stage it and put
    /// the keyboard in the field beside, scrolled into view.
    pub(crate) fn step_row_input(
        &mut self,
        from: &Entity<gpui_component::input::TextareaState>,
        to: Option<(usize, Entity<gpui_component::input::TextareaState>)>,
        scope: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((ix, to)) = to else {
            return;
        };
        cx.stop_propagation();
        self.commit_row_input(from, cx);
        to.update(cx, |input, cx| input.focus(window, cx));
        crate::scroller::scroll_to("row-inspector", scope.to_string(), ix, cx);
    }

    /// Put Edit mode's inputs away, staging first whatever any of them holds
    /// that is not staged yet. No blur is coming to do it: what takes them away
    /// is a button -- Done, the fold, closing the panel -- which does not take
    /// focus, or a click on another row, whose blur gpui dispatches only after
    /// the frame this runs in. Focus goes back to the front for the reason
    /// `searched` gives.
    fn drop_row_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (inputs, _) = self.stage_row_inputs(cx);
        let on_a_card = self.row_panel.inputs.as_ref().is_some_and(|inputs| {
            inputs
                .fields
                .iter()
                .flatten()
                .any(|field| holds_keyboard(&field.date_card, window, cx))
        });
        if on_a_card
            || inputs
                .iter()
                .any(|input| input.focus_handle(cx).is_focused(window))
        {
            refocus_front_later(window, cx);
        }
        self.row_panel.inputs = None;
    }

    /// Stage whatever Edit mode's inputs hold that is not staged yet, and hand
    /// back the inputs, and whether any input's text was refused. A close needs
    /// this before it asks whether a tab is clean: the chip's button and the
    /// chords take no focus, so no blur comes to stage a draft before the tab
    /// is gone.
    pub(super) fn stage_row_inputs(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (Vec<Entity<gpui_component::input::TextareaState>>, bool) {
        let Some(inputs) = self.row_panel.inputs.as_ref() else {
            return (Vec::new(), false);
        };
        let inputs: Vec<_> = inputs
            .fields
            .iter()
            .flatten()
            .map(|field| field.input.clone())
            .collect();
        let mut refused = false;
        for input in &inputs {
            refused |= !self.commit_row_input(input, cx);
        }
        (inputs, refused)
    }

    /// Edit mode's input on a cell of the grid in front, if one is built.
    pub(crate) fn row_input(
        &self,
        (row, col): (usize, usize),
        cx: &App,
    ) -> Option<Entity<gpui_component::input::TextareaState>> {
        let results = self.profile()?.session.active_results()?;
        let inputs = self
            .row_panel
            .inputs
            .as_ref()
            .filter(|inputs| inputs.name(results, row, cx))?;
        Some(inputs.fields.get(col)?.as_ref()?.input.clone())
    }

    /// Whether one of Edit mode's inputs has the keyboard.
    pub(crate) fn row_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.row_panel.inputs.as_ref().is_some_and(|inputs| {
            inputs.fields.iter().flatten().any(|field| {
                field.input.focus_handle(cx).is_focused(window)
                    || holds_keyboard(&field.date_card, window, cx)
            })
        })
    }

    /// Show the tab in front's filter in the row panel's field, which every
    /// tab shares. From render, before the panel reads the field, for the
    /// reason `sync_page_input` gives: a tab comes to the front in more places
    /// than one.
    pub(crate) fn sync_row_panel_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.row_panel.search.clone();
        let Some((_, _, filter)) = self.active_row_panel() else {
            return;
        };
        let filter = filter.clone();
        if input.read(cx).value() != filter {
            input.update(cx, |state, cx| state.set_value(filter, window, cx));
        }
    }

    /// Every chip the strip draws, left to right: the connection's index and
    /// the tab behind the chip. In complex mode every connection's, in the
    /// order the profiles are kept; in simple mode the front one's.
    pub(crate) fn strip_chips(&self) -> Vec<(usize, Tab)> {
        let complex = self.view_mode() == ViewMode::Complex;
        self.profiles
            .iter()
            .enumerate()
            .filter(|(index, _)| complex || Some(*index) == self.active)
            .flat_map(|(index, profile)| {
                profile
                    .session
                    .strip_tabs()
                    .into_iter()
                    .map(move |tab| (index, tab))
            })
            .collect()
    }

    pub(crate) fn pane(&self) -> Option<&Pane> {
        self.split.as_ref()?.get(self.active_pane)
    }

    /// Close operations retain the connection boundary used by the complex strip.
    pub(crate) fn pane_tabs(&self, profile: &Profile) -> Vec<Tab> {
        self.pane().map_or_else(
            || profile.session.strip_tabs(),
            |pane| {
                pane.tabs
                    .iter()
                    .filter(|v| v.profile == profile.id)
                    .map(|v| v.tab)
                    .collect()
            },
        )
    }

    pub(crate) fn shared(&self, tab: Tab) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        let view = PaneTab::new(profile, tab);
        self.pane().is_some_and(|p| p.tabs.contains(&view))
            && self.split.as_ref().is_some_and(|tree| {
                tree.find(&|p| p.id != self.active_pane && p.tabs.contains(&view))
                    .is_some()
            })
    }

    pub(super) fn destination(&self, view: &PaneTab) -> usize {
        self.split
            .as_ref()
            .and_then(|tree| {
                self.pane()
                    .filter(|p| p.tabs.contains(view))
                    .or_else(|| tree.find(&|p| p.tabs.contains(view)))
            })
            .map_or(self.active_pane, |p| p.id)
    }

    /// Register before activation, which a row save can defer or refuse.
    pub(super) fn register_pane_tab(&mut self, tab: Tab) {
        let Some(index) = self.active else { return };
        if let Some(p) = self
            .split
            .as_mut()
            .and_then(|tree| tree.group_mut(self.active_pane))
        {
            let view = PaneTab::new(&self.profiles[index], tab);
            if !p.tabs.contains(&view) {
                p.tabs.push(view)
            }
        }
    }

    /// An explicit connection switch brings that connection's unplaced tabs
    /// into the focused group. A pane click never imports unrelated tabs.
    pub(super) fn show_connection(&mut self, index: usize) {
        let Some(tree) = &mut self.split else { return };
        let profile = &self.profiles[index];
        let selected = PaneTab::new(profile, profile.session.active);
        // A visible document already has a home. A hidden chip in a
        // different group can move here without displacing its neighbour.
        let id = tree
            .find(&|p| p.selected == selected)
            .map_or(self.active_pane, |p| p.id);
        if id == self.active_pane
            && !tree.get(id).is_some_and(|p| p.tabs.contains(&selected))
            && let Some(source) = tree.find(&|p| p.tabs.contains(&selected)).map(|p| p.id)
        {
            tree.detach(Some(source), &|v| v == &selected);
        }
        let missing: Vec<_> = profile
            .session
            .strip_tabs()
            .into_iter()
            .map(|t| PaneTab::new(profile, t))
            .filter(|v| tree.find(&|p| p.tabs.contains(v)).is_none())
            .collect();
        if let Some(group) = tree.group_mut(id) {
            self.active_pane = id;
            group.tabs.extend(missing);
            group.selected = selected;
        }
    }

    pub(super) fn pane_switch_blocked(&mut self, cx: &mut Context<Self>) -> bool {
        if self.stage_row_inputs(cx).1 {
            return true;
        }
        if self.profile().is_some_and(|p| {
            p.session.edit_mode(p.session.active) == EditMode::Row
                && self.has_unapplied_edits(p.session.active, cx)
        }) {
            self.note(
                crate::i18n::t("tabs.finish_editing_the_row_before_switching_connections").into(),
                cx,
            );
            return true;
        }
        false
    }

    pub(super) fn leave_connection(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.detach_views(None, |t| t.profile == id, cx)
            && let Some(index) = self.profiles.iter().position(|p| p.id == view.profile)
        {
            self.active = Some(index);
            self.profiles[index].session.active = view.tab;
            self.hydrate_tab(view.tab, window, cx);
            if let Tab::Object(object) = view.tab {
                self.load_relation(object, cx);
            }
            self.refocus_front();
            cx.notify();
        }
    }

    /// Remove a view, a retired document, or a whole connection. Return the
    /// surviving selection even when the last divider disappears.
    pub(super) fn detach_views(
        &mut self,
        from: Option<usize>,
        remove: impl Fn(&PaneTab) -> bool,
        cx: &mut Context<Self>,
    ) -> Option<PaneTab> {
        let mut tree = self.split.take()?;
        tree.detach(from, &remove);
        let adjacent = tree.sibling(self.active_pane).map(|p| p.id);
        let tree = tree.prune();
        let next = tree.as_ref().and_then(|t| {
            t.get(self.active_pane)
                .or_else(|| adjacent.and_then(|id| t.get(id)))
                .or_else(|| t.find(&|_| true))
        });
        let selected = next.map(|p| p.selected.clone());
        self.active_pane = next.map_or(0, |p| p.id);
        match tree {
            Some(TabSplit::Pane(p)) => {
                p.restore_grids(cx);
                self.active_pane = 0;
                for profile in &mut self.profiles {
                    let mut keys = profile.session.strip_order();
                    keys.sort_by_key(|k| {
                        p.tabs
                            .iter()
                            .position(|v| {
                                v.profile == profile.id && Some(v.tab) == profile.session.tab_of(k)
                            })
                            .unwrap_or(usize::MAX)
                    });
                    profile.session.tab_order = keys;
                }
            }
            other => self.split = other,
        }
        cx.notify();
        selected
    }

    pub(super) fn retire_tab(
        &mut self,
        tab: Tab,
        in_front: Option<Option<Tab>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let view = PaneTab::new(profile, tab);
        let next = self.detach_views(None, |t| t == &view, cx);
        if let Some(fallback) = in_front {
            if let Some(next) = next {
                if next.profile != view.profile
                    && let Some(other) = fallback
                    && let Some(profile) = self.profile_mut()
                {
                    profile.session.active = other;
                }
                self.switch_view(self.active_pane, next, false, window, cx);
            } else {
                self.front_after_close(fallback, window, cx)
            }
        }
    }

    pub(super) fn focus_direction(
        &mut self,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_in_front.get().is_some()
            || self.form.is_some()
            || self.palette.is_some()
            || self.profile().is_some_and(|p| p.has_pending_prompt())
        {
            return;
        }
        let Some(tree) = &self.split else { return };
        let Some(current) = self.pane() else { return };
        let Some(id) = tree.neighbour(current.bounds.get(), side) else {
            return;
        };
        self.focus_pane(id, window, cx);
        self.reveal_pane(id);
    }

    fn reveal_pane(&self, id: usize) {
        // Never scroll away from an edit that refused the focus change.
        if let Some(pane) = self.pane().filter(|p| p.id == id) {
            let bounds = pane.bounds.get();
            let scroll = &self.tab_strip.panes;
            let view = scroll.bounds();
            let reveal =
                |start: gpui::Pixels, end: gpui::Pixels, low: gpui::Pixels, high: gpui::Pixels| {
                    if start < low || end - start > high - low {
                        low - start
                    } else {
                        (high - end).min(gpui::px(0.))
                    }
                };
            scroll.set_offset(
                scroll.offset()
                    + gpui::point(
                        reveal(bounds.left(), bounds.right(), view.left(), view.right()),
                        reveal(bounds.top(), bounds.bottom(), view.top(), view.bottom()),
                    ),
            );
        }
    }

    pub(crate) fn focus_pane(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.split.as_ref().and_then(|tree| tree.get(id)) {
            self.switch_view(id, p.selected.clone(), false, window, cx);
        }
    }

    /// Where the tab in front sits in the strip as it is drawn: in complex
    /// mode that is after every chip of the connections listed before its
    /// own, which the strip's one scroller counts too.
    pub(crate) fn front_chip(&self) -> Option<(String, usize)> {
        let profile = self.profile()?;
        let session = &profile.session;
        if let Some(p) = self.pane() {
            let index = p.tabs.iter().position(|v| v == &p.selected)?;
            return Some((format!("pane-{}", p.id), index));
        }
        let front = (self.active?, session.active);
        self.strip_chips()
            .iter()
            .position(|chip| *chip == front)
            .map(|i| (String::new(), i))
    }

    /// The connection at `index` in front, if it is not already: what a
    /// chip's click, middle click and close button each start with, so that
    /// the gate, the mode and the engine of whatever runs next are that
    /// connection's, and so that a tab id, which two connections can share,
    /// means the tab on the connection in front.
    fn bring_forward(
        &mut self,
        index: usize,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active != Some(index) {
            if self.split.is_some() {
                if let Some(profile) = self.profiles.get(index) {
                    self.switch_view(
                        self.active_pane,
                        PaneTab::new(profile, tab),
                        false,
                        window,
                        cx,
                    );
                }
                return;
            }
            self.activate(index, cx);
        }
    }

    /// A chip was clicked: its connection comes to the front first, then its
    /// tab.
    pub(crate) fn activate_chip(
        &mut self,
        index: usize,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.split.is_some()
            && let Some(profile) = self.profiles.get(index)
        {
            let view = PaneTab::new(profile, tab);
            self.switch_view(self.destination(&view), view, false, window, cx);
            return;
        }
        self.bring_forward(index, tab, window, cx);
        // `activate` leaves the connection in front on its own tab; a click
        // on a chip of the one already in front lands here with nothing to
        // bring forward.
        if self.active == Some(index) {
            self.activate_tab(tab, window, cx);
        }
    }

    /// A chip's close: asked about on the connection that owns the tab, after
    /// bringing it forward, so `ask_before_close` looks at the right tab.
    pub(crate) fn close_chip(
        &mut self,
        index: usize,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bring_forward(index, tab, window, cx);
        if self.active == Some(index) {
            self.ask_before_close(tab, window, cx);
        }
    }

    pub(crate) fn toggle_split(
        &mut self,
        _: &ToggleSplit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tree) = self.split.take() {
            if let Some(pane) = tree.get(self.active_pane) {
                pane.restore_grids(cx);
            }
            self.active_pane = 0;
            self.refocus_front();
            cx.notify();
            return;
        }
        self.split_right(&SplitRight, window, cx);
    }

    pub(crate) fn split_right(
        &mut self,
        _: &SplitRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_pane(Side::Right, window, cx);
    }

    pub(crate) fn split_left(
        &mut self,
        _: &SplitLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_pane(Side::Left, window, cx);
    }

    pub(crate) fn split_up(&mut self, _: &SplitUp, window: &mut Window, cx: &mut Context<Self>) {
        self.split_pane(Side::Up, window, cx);
    }

    pub(crate) fn split_down(
        &mut self,
        _: &SplitDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_pane(Side::Down, window, cx);
    }

    pub(crate) fn hide_pane(&mut self, _: &HidePane, window: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self
            .split
            .as_ref()
            .and_then(|tree| tree.sibling(self.active_pane))
        else {
            return;
        };
        self.switch_view(next.id, next.selected.clone(), true, window, cx);
    }

    fn tab_pane(
        id: usize,
        tabs: Vec<PaneTab>,
        selected: PaneTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabSplit {
        let focus = cx.focus_handle();
        let handle = focus.clone();
        let subscription = cx.on_focus_in(&focus, window, move |workspace, window, cx| {
            if workspace.active_pane != id
                && handle.contains_focused(window, cx)
                && workspace
                    .split
                    .as_ref()
                    .and_then(|t| t.get(id))
                    .is_some_and(|p| p.focus == handle)
            {
                workspace.focus_pane(id, window, cx);
                let landed = workspace.active_pane == id;
                if let Some(profile) = workspace.profile_mut() {
                    let session = &mut profile.session;
                    session.editor_needs_focus = !(landed
                        && session.shows_table(cx)
                        && session
                            .active_results()
                            .is_some_and(|grid| grid.focus_handle(cx).is_focused(window)));
                }
                cx.notify();
            }
        });
        TabSplit::Pane(Pane {
            id,
            tabs,
            selected,
            bounds: Default::default(),
            viewports: Default::default(),
            focus,
            _subscription: subscription,
        })
    }

    fn split_pane(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let session = &profile.session;
        let active = session.active;
        if !session.is_open(active) {
            return;
        }
        let target = self.active_pane;
        // Scratch queries are comparisons. Copy only the SQL and routing,
        // never a running statement, transaction or staged grid edit.
        let other = if let Tab::Query(id) = active
            && let Some(query) = session.query_tab(id).filter(|q| q.file.is_none())
        {
            let text = query.editor.read(cx).value().to_string();
            let limit = query.row_limit;
            let Some(copy) = self.create_query_tab(query.binding.clone(), text, window, cx) else {
                return;
            };
            if let Tab::Query(id) = copy
                && let Some(tab) = self.profile_mut().and_then(|p| p.session.query_tab_mut(id))
            {
                tab.row_limit = limit;
            }
            copy
        } else {
            active
        };
        let Some(profile) = self.profile() else {
            return;
        };
        let view = PaneTab::new(profile, other);
        if let Some(id) = self.place_beside(target, view.clone(), side, window, cx) {
            if other != active {
                self.detach_views(Some(target), |t| t == &view, cx);
            }
            self.switch_view(id, view, false, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn drop_pane(
        &mut self,
        drag: &DragTab,
        target: usize,
        side: Option<Side>,
        before: Option<PaneTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(front) = self.profile() else { return };
        let Some(profile) = self.profiles.iter().find(|p| p.id == drag.profile) else {
            return;
        };
        if drag.workspace != cx.entity_id() || !profile.session.is_open(drag.tab) {
            return;
        }
        let view = PaneTab::new(profile, drag.tab);
        let len = if let Some(tree) = &self.split {
            let Some(source) = tree.get(drag.pane).filter(|p| p.tabs.contains(&view)) else {
                return;
            };
            if tree.get(target).is_none() {
                return;
            }
            source.tabs.len()
        } else if target == 0 && drag.pane == 0 {
            self.strip_chips().len()
        } else {
            return;
        };
        if target == drag.pane
            && (side.is_some() && len == 1
                || side.is_none() && (before.as_ref() == Some(&view) || self.split.is_none()))
        {
            return;
        }
        let row_mode = front.session.edit_mode(front.session.active) == EditMode::Row;
        if self.stage_row_inputs(cx).1
            || (row_mode
                && self
                    .profile()
                    .is_some_and(|p| self.has_unapplied_edits(p.session.active, cx)))
        {
            self.note(
                crate::i18n::t("tabs.finish_editing_the_row_before_moving_tabs").into(),
                cx,
            );
            return;
        }
        let dest = if let Some(side) = side {
            let Some(id) = self.place_beside(target, view.clone(), side, window, cx) else {
                return;
            };
            id
        } else {
            target
        };
        if let Some(p) = self.split.as_mut().and_then(|t| t.group_mut(dest)) {
            p.tabs.retain(|t| t != &view);
            let at = p
                .tabs
                .iter()
                .position(|t| Some(t) == before.as_ref())
                .unwrap_or(p.tabs.len());
            p.tabs.insert(at, view.clone());
        }
        if dest != drag.pane {
            self.detach_views(Some(drag.pane), |t| t == &view, cx);
        }
        self.switch_view(
            if self.split.is_some() { dest } else { 0 },
            view,
            false,
            window,
            cx,
        );
    }

    fn place_beside(
        &mut self,
        target: usize,
        other: PaneTab,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let id = self.next_pane;
        self.next_pane += 1;
        let axis = match side {
            Side::Left | Side::Right => gpui::Axis::Horizontal,
            Side::Up | Side::Down => gpui::Axis::Vertical,
        };
        if self.split.is_none() {
            let profile = self.profile()?;
            let selected = PaneTab::new(profile, profile.session.active);
            let tabs = self
                .strip_chips()
                .into_iter()
                .map(|(index, t)| PaneTab::new(&self.profiles[index], t))
                .collect();
            self.split = Some(Self::tab_pane(target, tabs, selected, window, cx));
        }
        let tree = self.split.take()?;
        self.split = Some(tree.split_at(target, |old| {
            let new = Self::tab_pane(id, vec![other.clone()], other, window, cx);
            let mut children = Box::new([old, new]);
            if matches!(side, Side::Left | Side::Up) {
                children.swap(0, 1)
            }
            TabSplit::Pair {
                axis,
                size: cx.new(|_| gpui_component::resizable::ResizableState::default()),
                children,
            }
        }));
        Some(id)
    }

    pub(crate) fn cycle_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(front) = self.active else {
            return;
        };
        // Cycling walks the strip left to right, wherever the chips were
        // dragged to, and in complex mode across connections: stepping onto
        // another connection's chip brings that connection forward.
        if let Some(p) = self.pane() {
            if let Some(at) = p.tabs.iter().position(|t| t == &p.selected) {
                let next = (at as isize + step).rem_euclid(p.tabs.len() as isize) as usize;
                self.switch_view(p.id, p.tabs[next].clone(), false, window, cx);
            }
            return;
        }
        let chips = self.strip_chips();
        if chips.len() < 2 {
            return;
        }
        let Some(current) = self
            .profile()
            .map(|profile| (front, profile.session.active))
        else {
            return;
        };
        let Some(at) = chips.iter().position(|chip| *chip == current) else {
            return;
        };
        let (index, tab) = chips[(at as isize + step).rem_euclid(chips.len() as isize) as usize];
        self.activate_chip(index, tab, window, cx);
    }

    pub(crate) fn drag_label(
        &mut self,
        source: &DragTab,
        grab: gpui::Point<gpui::Pixels>,
        label: gpui::SharedString,
        cx: &mut Context<Self>,
    ) -> Entity<DragLabel> {
        // Within the strip, the chip itself already follows the pointer.
        let strip = self.tab_strip.drag.as_ref().and_then(|drag| {
            self.tab_strip
                .bounds
                .borrow()
                .iter()
                .find(|(key, _)| key == &drag.key)
                .map(|(_, bounds)| bounds.top()..bounds.bottom())
        });
        let label = cx.new(|_| DragLabel { label, grab, strip });
        self.tab_strip.source = Some((source.clone(), label.downgrade()));
        cx.notify();
        label
    }

    /// A chip has been picked up. The chips are what the strip last drew, so
    /// their bounds are where the drag measures from and not where it draws.
    pub(crate) fn begin_tab_drag(&mut self, key: TabKey, pointer_x: f32, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let order = profile.session.strip_order();
        let bounds = self.tab_strip.bounds.borrow();
        let mut slots: Vec<Slot> = bounds
            .iter()
            .filter(|(key, _)| order.contains(key))
            .map(|(key, bounds)| Slot {
                key: key.clone(),
                left: f32::from(bounds.left()),
                width: f32::from(bounds.size.width),
            })
            .collect();
        drop(bounds);
        slots.sort_by(|a, b| a.left.total_cmp(&b.left));
        let Some(index) = slots.iter().position(|slot| slot.key == key) else {
            return;
        };
        self.tab_strip.drag = Some(Drag {
            grab: pointer_x - slots[index].left,
            key,
            slots,
            index,
            pointer_x,
        });
        cx.notify();
    }

    pub(crate) fn move_tab_drag(&mut self, pointer_x: Option<f32>, cx: &mut Context<Self>) {
        if let Some(drag) = &mut self.tab_strip.drag {
            drag.pointer_x = pointer_x.unwrap_or_else(|| drag.slots[drag.index].left + drag.grab);
            cx.notify();
        }
    }

    pub(crate) fn cancel_tab_drag(&mut self, cx: &mut Context<Self>) {
        if self.tab_strip.drag.take().is_some() {
            cx.notify();
        }
    }

    /// Dropped: the strip keeps the order the drag had made room for.
    pub(crate) fn end_tab_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.tab_strip.drag.take() else {
            return;
        };
        let keys: Vec<TabKey> = drag.slots.iter().map(|slot| slot.key.clone()).collect();
        let layout = drag.layout();
        // The strip is about to be laid out in the new order, so each chip is
        // drawn where it was and glides the rest of the way.
        for (slot, moved) in drag.slots.iter().zip(&layout.landing) {
            self.tab_strip.shift.settle_into(&slot.key, *moved);
        }
        let order = tab_drag::reordered(&keys, &drag.key, layout.target);
        if let Some(profile) = self.profile_mut() {
            profile.session.tab_order = order;
        }
        cx.notify();
    }

    pub(crate) fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_tab(1, window, cx);
    }

    pub(crate) fn previous_tab(
        &mut self,
        _: &PreviousTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_tab(-1, window, cx);
    }

    pub(crate) fn move_tab_left(
        &mut self,
        _: &MoveTabLeft,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_tab(-1, cx);
    }

    pub(crate) fn move_tab_right(
        &mut self,
        _: &MoveTabRight,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_tab(1, cx);
    }

    /// The keyboard's drag: the chip in front trades places with its
    /// neighbour, and the strip keeps the order as a drop does.
    pub(crate) fn move_tab(&mut self, step: isize, cx: &mut Context<Self>) {
        if let Some(p) = self
            .split
            .as_mut()
            .and_then(|t| t.group_mut(self.active_pane))
        {
            let Some(i) = p.tabs.iter().position(|t| t == &p.selected) else {
                return;
            };
            let Some(j) = i.checked_add_signed(step).filter(|j| *j < p.tabs.len()) else {
                return;
            };
            p.tabs.swap(i, j);
        } else if !self
            .profile_mut()
            .is_some_and(|p| p.session.move_active_tab(step))
        {
            return;
        }
        if let Some((scope, index)) = self.front_chip() {
            crate::scroller::scroll_to("tab-strip", scope, index, cx);
        }
        cx.notify();
    }

    pub(crate) fn select_theme(
        &mut self,
        _: &SelectTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // While the theme matches the system, the list is the side the system
        // is on, so a light theme is never filed as the dark one.
        let side = self
            .settings
            .list_side(None, theme::Appearance::of_system(window.appearance()));
        self.open_palette(PaletteMode::Theme(side), window, cx);
    }

    /// Put back the theme the picker opened over. Every way out of the palette
    /// comes through here, confirming included: the row's theme is then
    /// installed again by `set_theme`, which is the one path that saves it.
    pub(crate) fn end_theme_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The snapshot predates any opacity change made while previewing, and
        // the system may have swapped it for the other side's theme since.
        if let Some(theme) = self.theme_before_preview.take() {
            self.switch_theme(theme, window, cx);
            cx.refresh_windows();
        }
    }

    /// Written through to disk, so the palette a person picked is the one the
    /// next launch paints. `side` is set when the light or dark theme is being
    /// picked, and a side the system is not on waits until it is.
    pub(crate) fn set_theme(
        &mut self,
        side: Option<theme::Appearance>,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // `set_font_size` and `set_default_row_limit` both skip the write-through
        // when nothing changed; picking the theme already installed should not
        // rewrite `profiles.toml` or re-post the notice either.
        let system = theme::Appearance::of_system(window.appearance());
        let (slot, shows) = self.settings.pick_target(side, system);
        let unchanged = slot.is_none_or(|slot| self.settings.theme_for(slot) == theme.name)
            && (!shows
                || !self.matches_system_colors()
                    && self.theme_before_preview.unwrap_or(*theme::theme(cx)).name == theme.name);
        if unchanged {
            self.retry_theme_choice(cx);
            return;
        }
        if let Some(slot) = slot {
            self.settings.set_theme_for(slot, theme.name);
        }
        if shows {
            self.system_color_base = None;
            self.refresh_system_color_watch(window, cx);
            self.switch_theme(theme, window, cx);
        }
        // The titlebar deliberately no longer names the theme -- permanent
        // chrome should not narrate a setting -- so the switch itself says
        // where it landed.
        if self.profile().is_some() {
            let label = side.map_or(
                crate::i18n::t("welcome.theme"),
                theme::Appearance::theme_label,
            );
            self.note(format!("{label}: {}", theme.name), cx);
        }
        self.remember_theme_choice(cx);
        cx.refresh_windows();
    }

    /// A choice the write failed for stays pending, so confirming it again or
    /// quitting writes it.
    fn remember_theme_choice(&mut self, cx: &mut Context<Self>) {
        if !self.remember_profiles(cx) {
            self.profiles_unsaved = true;
        }
    }

    fn retry_theme_choice(&mut self, cx: &mut Context<Self>) {
        if self.profiles_unsaved {
            self.remember_theme_choice(cx);
        }
    }

    fn switch_theme(&mut self, theme: Theme, window: &mut Window, cx: &mut Context<Self>) {
        let theme = theme.with_opacity(self.settings.opacity_for(&theme));
        if self.update_theme_previews(theme, window, cx) {
            return;
        }
        install_theme(theme, window, cx);
        let percent = opacity_percent(theme.opacity).to_string();
        self.opacity_input
            .update(cx, |input, cx| input.set_value(percent, window, cx));
    }

    pub(crate) fn matches_system_colors(&self) -> bool {
        self.system_color_base.is_some()
    }

    pub(crate) fn system_colors_preview(&self, base: Theme) -> Theme {
        let base = self.system_color_base.unwrap_or(base);
        self.system_accent
            .map_or(base, |accent| theme::system::apply(accent, base))
    }

    pub(crate) fn match_system_colors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.matches_system_colors() {
            self.retry_theme_choice(cx);
            return;
        }
        let base = *theme::theme(cx);
        self.system_color_base = Some(base);
        self.install_refreshed_theme(self.system_colors_preview(base), window, cx);
        self.refresh_system_color_watch(window, cx);
        self.remember_theme_choice(cx);
        cx.notify();
    }

    /// The accent is followed while it is worn or a theme list can preview
    /// it, and forgotten with the watch, so it never comes back stale.
    pub(crate) fn refresh_system_color_watch(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picking = self
            .palette
            .as_ref()
            .is_some_and(|palette| matches!(palette.read(cx).mode(), PaletteMode::Theme(_)));
        if !self.matches_system_colors() && !picking {
            self.system_color_watch = None;
            self.system_accent = None;
        } else if self.system_color_watch.is_none() && !cx.background_executor().is_test() {
            self.system_color_watch = Some(cx.spawn_in(window, async move |workspace, cx| {
                let executor = cx.background_executor().clone();
                theme::system::watch(&executor, |accent| {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.wear_system_accent(accent, window, cx);
                        })
                        .is_ok()
                })
                .await;
                // A desktop that could not be watched is tried again the next
                // time a list opens.
                workspace
                    .update(cx, |workspace, _| workspace.system_color_watch = None)
                    .ok();
            }));
        }
    }

    /// `None` when the desktop has no accent, which puts the chosen theme back.
    pub(crate) fn wear_system_accent(
        &mut self,
        accent: Option<theme::color::Srgb>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if accent == self.system_accent {
            return;
        }
        self.system_accent = accent;
        let shown = self.theme_before_preview.unwrap_or(*theme::theme(cx));
        let fresh = if self.matches_system_colors() {
            self.system_colors_preview(shown)
                .with_opacity(shown.opacity)
        } else {
            shown
        };
        self.install_refreshed_theme(fresh, window, cx);
    }

    /// Turned on, the theme on screen becomes the one for its own side, so
    /// nothing changes unless the system is on the other. Turned off, the
    /// theme on screen stays.
    pub(crate) fn set_match_system_appearance(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.match_system_appearance = on;
        if on {
            let current = self.theme_before_preview.unwrap_or(*theme::theme(cx));
            self.settings
                .set_theme_for(current.appearance, current.name);
            self.follow_system_appearance(window, cx);
        }
        self.remember_profiles(cx);
        cx.notify();
    }

    /// Put on the theme for the side the system is on now. Behind an open
    /// theme list it is what the list hands back to, and the preview stays.
    pub(crate) fn follow_system_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let system = theme::Appearance::of_system(window.appearance());
        let Some(mut theme) = self.settings.system_theme(system) else {
            return;
        };
        let shown = self.theme_before_preview.unwrap_or(*theme::theme(cx));
        if theme.name == shown.name {
            return;
        }
        if self.matches_system_colors() {
            self.system_color_base = Some(theme);
            theme = self.system_colors_preview(theme);
        }
        if !self.update_theme_previews(theme, window, cx) {
            // A percent half-typed into Settings for the theme going away is
            // dropped: committing it could save the `5` of a `50` onto that
            // theme, and leaving it would let the next blur save it onto this.
            self.switch_theme(theme, window, cx);
            cx.refresh_windows();
        }
    }

    /// The theme on screen, or the one a preview will put back, worn again as
    /// [`theme::user::reload`] last read it. A theme whose file went away stays
    /// on, and nothing is saved: the pick is still the same name. Behind an
    /// open theme list the row being previewed is read again too, since it may
    /// be the theme that changed.
    pub(crate) fn reinstall_user_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.theme_before_preview.unwrap_or(*theme::theme(cx));
        let fresh = if let Some(base) = self.system_color_base {
            self.system_color_base = Some(theme::user::current(base));
            self.system_colors_preview(base)
        } else {
            theme::user::current(shown)
        };
        self.install_refreshed_theme(fresh.with_opacity(shown.opacity), window, cx);
    }

    fn update_theme_previews(
        &mut self,
        fresh: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.theme_before_preview.is_none() {
            return false;
        }
        let system_preview = self.system_colors_preview(fresh);
        self.theme_before_preview = Some(fresh);
        if let Some(palette) = self.palette.clone() {
            palette.update(cx, |palette, cx| {
                palette.set_theme_previews(fresh, system_preview, window, cx);
            });
        }
        true
    }

    fn install_refreshed_theme(
        &mut self,
        fresh: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.update_theme_previews(fresh, window, cx) && fresh != *theme::theme(cx) {
            // Installed rather than switched to, as a re-import is: switching
            // would drop an opacity percent half-typed into Settings.
            install_theme(fresh, window, cx);
            cx.refresh_windows();
        }
    }

    fn can_change_theme_files(&mut self, cx: &mut Context<Self>) -> bool {
        if self.store_unreadable {
            self.note(
                crate::i18n::t("tabs.cannot_change_theme_files_while_settings_are").into(),
                cx,
            );
            return false;
        }
        true
    }

    fn remember_theme_file_change(&mut self, cx: &mut Context<Self>) {
        if self.store_unreadable {
            self.note(
                crate::i18n::t("tabs.the_theme_file_changed_but_settings_are").into(),
                cx,
            );
        } else if let Err(error) = self.remember_profiles_or_fail(cx) {
            self.remember_profiles_soon(cx);
            self.note(
                crate::i18n::tf(
                    "tabs.the_theme_file_changed_but_settings_could",
                    &[("error", &error)],
                ),
                cx,
            );
        }
    }

    pub(super) fn add_theme(
        &mut self,
        how: theme::user::Add,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_change_theme_files(cx) {
            return;
        }
        let action = if matches!(how, theme::user::Add::Import) {
            crate::i18n::t("settings.button.import")
        } else {
            crate::i18n::t("tabs.link")
        };
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(action.into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = match picked.await {
                Ok(Ok(Some(paths))) => {
                    let Some(path) = paths.into_iter().next() else {
                        return;
                    };
                    spawn_blocking(cx.background_executor(), move || {
                        theme::user::add(&path, how)
                    })
                    .await
                }
                Ok(Err(error)) => Err(error.to_string()),
                _ => return,
            };
            _ = workspace.update_in(cx, |workspace, window, cx| match result {
                Ok(theme) => {
                    let side = workspace
                        .settings
                        .match_system_appearance
                        .then_some(theme.appearance);
                    workspace.set_theme(side, theme, window, cx);
                }
                Err(message) => workspace.note(message, cx),
            });
        })
        .detach();
    }

    pub(super) fn rename_theme(
        &mut self,
        file: theme::user::ThemeFile,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_change_theme_files(cx) {
            return;
        }
        let old = file.name;
        cx.spawn_in(window, async move |workspace, cx| {
            let result = spawn_blocking(cx.background_executor(), move || file.rename(&name)).await;
            _ = workspace.update_in(cx, |workspace, window, cx| match result {
                Ok(theme) => workspace.keep_renamed_theme(old, theme, window, cx),
                Err(message) => workspace.note(message, cx),
            });
        })
        .detach();
    }

    fn keep_renamed_theme(
        &mut self,
        old: &str,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for side in [theme::Appearance::Light, theme::Appearance::Dark] {
            if self.settings.theme_for(side).eq_ignore_ascii_case(old) {
                self.settings.set_theme_for(side, theme.name);
            }
        }
        let mut opacity = None;
        self.settings.theme_opacity.retain(|key, value| {
            if key.eq_ignore_ascii_case(old) {
                opacity = Some(*value);
                return false;
            }
            true
        });
        if let Some(opacity) = opacity {
            self.settings.set_opacity_for(&theme, opacity);
        }
        if self
            .theme_before_preview
            .unwrap_or(*theme::theme(cx))
            .name
            .eq_ignore_ascii_case(old)
        {
            let mut renamed = theme;
            if self.matches_system_colors() {
                self.system_color_base = Some(theme);
                renamed = self.system_colors_preview(theme);
            }
            self.switch_theme(renamed, window, cx);
            cx.refresh_windows();
        }
        self.remember_theme_file_change(cx);
    }

    pub(super) fn remove_theme(
        &mut self,
        file: theme::user::ThemeFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui::PromptButton;
        let filename = file.path.file_name().unwrap_or_default().to_string_lossy();
        let (action, message) = if file.linked() {
            (
                crate::i18n::t("tabs.unlink"),
                crate::i18n::tf(
                    "tabs.unlink_the_original_file_will_stay_in",
                    &[("filename", &filename)],
                ),
            )
        } else {
            (
                crate::i18n::t("palette.verb.remove"),
                crate::i18n::tf(
                    "tabs.permanently_delete_from_the_themes_folder",
                    &[("filename", &filename)],
                ),
            )
        };
        self.ask(
            &message,
            &[
                PromptButton::ok(action),
                PromptButton::cancel(crate::i18n::t("menu.cancel")),
            ],
            window,
            cx,
            move |workspace, answer, window, cx| {
                if answer != 0 || !workspace.can_change_theme_files(cx) {
                    return;
                }
                let name = file.name;
                cx.spawn_in(window, async move |workspace, cx| {
                    let removed =
                        spawn_blocking(cx.background_executor(), move || file.remove()).await;
                    _ = workspace.update_in(cx, |workspace, window, cx| match removed {
                        Ok(()) => workspace.forget_theme(name, window, cx),
                        Err(message) => workspace.note(message, cx),
                    });
                })
                .detach();
            },
        );
    }

    fn forget_theme(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if Theme::all()
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case(name))
        {
            return;
        }
        for side in [theme::Appearance::Light, theme::Appearance::Dark] {
            if self.settings.theme_for(side).eq_ignore_ascii_case(name) {
                self.settings
                    .set_theme_for(side, theme::starting_theme(side).name);
            }
        }
        let shown = self.theme_before_preview.unwrap_or(*theme::theme(cx));
        if shown.name.eq_ignore_ascii_case(name) {
            let mut base = theme::starting_theme(shown.appearance);
            if self.matches_system_colors() {
                self.system_color_base = Some(base);
                base = self.system_colors_preview(base);
            }
            self.switch_theme(base, window, cx);
            cx.refresh_windows();
        }
        self.remember_theme_file_change(cx);
    }

    /// The theme is written into dbdelve's own directory first, so picking it
    /// is the same pick a theme already listed would be.
    pub(crate) fn import_theme(
        &mut self,
        source: theme::user::Source,
        index: usize,
        side: Option<theme::Appearance>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match theme::user::import(source, index) {
            Ok(theme) => {
                tracing::info!(source = source.name(), theme = theme.name, "theme imported");
                // `set_theme` skips a theme already picked by name, and a
                // re-import may have brought the one on screen new colours.
                if theme.name == theme::theme(cx).name {
                    install_theme(
                        theme.with_opacity(self.settings.opacity_for(&theme)),
                        window,
                        cx,
                    );
                    cx.refresh_windows();
                }
                self.set_theme(side, theme, window, cx);
            }
            Err(message) => {
                // The message can carry a path through the user's home.
                tracing::warn!(source = source.name(), "theme import failed");
                tracing::debug!("theme import failed: {message}");
                self.note(message, cx);
            }
        }
    }

    /// Written through to disk like the zoom, and reinstalled rather than
    /// merely notified: `install_theme` snapshots the derived colours into
    /// gpui-component's globals, so a repaint alone would leave the library's
    /// half of the window on the old alpha.
    pub(crate) fn set_opacity(
        &mut self,
        opacity: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The field is rewritten before the early return, not after it: typing
        // 120 against a window already at the ceiling changes nothing, and the
        // number we refused would otherwise stay on screen as if it had taken.
        //
        // Both sides are compared in whole percents: a stepped 0.77000004
        // against a typed 0.77 would rewrite `profiles.toml` for nothing.
        let theme = *theme::theme(cx);
        let percent = opacity_percent(opacity.clamp(theme::OPACITY_MIN, theme::OPACITY_MAX));
        self.opacity_input.update(cx, |input, cx| {
            input.set_value(percent.to_string(), window, cx)
        });
        if percent == opacity_percent(self.settings.opacity_for(&theme)) {
            return;
        }
        self.settings.set_opacity_for(&theme, opacity);
        let opacity = self.settings.opacity_for(&theme);
        install_theme(theme.with_opacity(opacity), window, cx);
        self.remember_profiles(cx);
        cx.refresh_windows();
    }

    /// What the typed percentage means, once the user is done typing it. Both
    /// the way out of the field -- enter and blur -- come through here.
    pub(crate) fn commit_opacity_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.opacity_input.read(cx).value();
        let theme = theme::theme(cx);
        let current = self.settings.opacity_for(theme);
        let opacity = opacity_from_percent_input(&typed, current);
        self.set_opacity(opacity, window, cx);
    }

    /// A step is a step from what the field says, not from whatever was last
    /// committed. The click on + does blur the field, but a blur is reported
    /// only once the next frame is drawn and the click can arrive first:
    /// stepping the committed 72 would then land on 77 and drop the 79 typed
    /// on the way.
    pub(crate) fn step_opacity(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_opacity_input(window, cx);
        let theme = theme::theme(cx);
        let stepped = adjusted_opacity(theme.opacity, delta);
        self.set_opacity(stepped, window, cx);
    }

    /// Back out of whatever dbdelve has in front of the tab, one layer at a time.
    pub(crate) fn show_editor(
        &mut self,
        _: &ShowEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.board_leave.is_some() {
            self.cancel_board_leave(cx);
            return;
        }
        // A menu open from a dropdown or a cell closes on its own `escape`,
        // which this unscoped binding would otherwise beat to it and take
        // the dialog or form under the menu down instead.
        if window
            .context_stack()
            .iter()
            .any(|context| context.contains("PopupMenu"))
        {
            cx.propagate();
            return;
        }
        if self.crumb_picker.take().is_some() {
            self.refocus_front();
            cx.notify();
            return;
        }
        if self.back_from_picker(window, cx) || self.close_palette(window, cx) {
            return;
        }
        if self.close_agent_popover(cx) {
            return;
        }
        if self.reference_popup.take().is_some() {
            cx.notify();
            return;
        }
        // Settings covers the workspace, including unfinished edits underneath.
        if self.dialog_in_front.get() == Some("settings") {
            // The default row limit's Custom… field is put away alone, as a
            // click elsewhere would.
            if matches!(self.custom_limit, Some((LimitTarget::Default, _))) {
                self.custom_limit = None;
                self.settings_focus.focus(window, cx);
                cx.notify();
            } else if !self.clear_settings_search(window, cx) {
                self.close_settings(window, cx);
            }
            return;
        }
        // Ahead of the client import's report, which it is drawn over. Only
        // the question backs out. Once the copy has started the dialog
        // stays, and once it is done it is there to restart.
        if self.stable_import.is_some() {
            self.cancel_stable_import(cx);
            return;
        }
        if self.pending_import.take().is_some() {
            cx.notify();
            return;
        }
        // Only while in front: the quit question and the run prompts go up
        // over it, and are backed out of first.
        if self.dialog_in_front.get() == Some("about") && self.close_about(cx) {
            return;
        }
        // Only while in front, as with About: the CSV options go up over the
        // welcome surface's name field, which is not put away under them.
        if self.dialog_in_front.get() == Some("csv-options") && self.close_csv_options(cx) {
            return;
        }
        if self.project_name.is_some() {
            self.drop_project_name();
            cx.notify();
            return;
        }
        // Drawn over the form too, and backed out of before the form is.
        if self.form.is_some() && self.render_quit(cx).is_some() {
            self.cancel_quit(cx);
            return;
        }
        // The agent's dialogs are drawn over the connection form, so each is
        // answered before the form, or the project naming drawn in it, is
        // closed: in the order they are stacked, the top one first.
        if self.form.is_some()
            && (self.cancel_agent_writes_auto(cx)
                || self.close_agent_audit(cx)
                || self.deny_front_approval(cx))
        {
            return;
        }
        // Backs out of naming a new project to the list, as its × does,
        // rather than out of everything typed into the form.
        if let Some(form) = &mut self.form
            && form.naming_project
        {
            form.naming_project = false;
            form.needs_focus = Some(form.name.clone());
            cx.notify();
            return;
        }
        if self.form.is_some() {
            self.close_form(cx);
            return;
        }
        // Whatever is in front, in the order it is stacked: the palette paints
        // over the stale-edit prompt, the stopped-run prompt and the run
        // prompt, which paint over the export question, which paints over the
        // auto-commit prompt, which paints over the schema export, which
        // paints over the discard-close confirmation, which paints over the
        // delete confirmation, which paints over the import dialog, which
        // paints over the apply review, which paints over Settings and the
        // workspace -- so `escape` backs out of them in that
        // order, one at a time. The palette stays first so that picking a
        // font from inside settings closes the font list and leaves the panel
        // it was opened from standing. An agent's approval is drawn behind every
        // dialog, so it backs out last, and only denies; the activity dialog is
        // drawn over it, so it goes first of the two.
        if self.cancel_stale_edit(cx) {
            return;
        }
        // Gated on what is drawn, not on the state alone: `queue_failure`
        // outlives the queue it was about when a new run replaces it, and an
        // `escape` meant for something else must not stop that new queue.
        if self.render_queue_failure(cx).is_some() {
            self.stop_queue(cx);
            return;
        }
        if self.render_pending_run(cx).is_some() {
            self.cancel_pending_run(cx);
            return;
        }
        // The extension warning first: it is asked after the export question,
        // so it is the one on top.
        if self.cancel_extension_warning(cx) {
            return;
        }
        if self.cancel_pending_export(cx) {
            return;
        }
        // Gated on what is drawn, as the queue failure is: a prompt left over
        // from a transaction that ended draws nothing, and must not eat an
        // `escape` meant for something else.
        if self.render_end_transaction(cx).is_some() {
            self.cancel_auto_commit_prompt(cx);
            return;
        }
        if self.render_quit(cx).is_some() {
            self.cancel_quit(cx);
            return;
        }
        // The agent's confirmations are drawn over the CSV options, the
        // Writes-Auto one on top.
        if self.cancel_agent_writes_auto(cx) {
            return;
        }
        if self.cancel_agent_visibility(cx) {
            return;
        }
        // Drawn over the schema export and the missing-file question.
        if self.close_csv_options(cx) {
            return;
        }
        if self.cancel_forget_file(cx) {
            return;
        }
        if self.cancel_overwrite(cx) {
            return;
        }
        if self.cancel_schema_export(cx) {
            return;
        }
        if self.cancel_discard_close(cx) {
            return;
        }
        if self.cancel_delete_query(cx) {
            return;
        }
        if self.cancel_query_rename(cx) {
            return;
        }
        if self.close_import(cx) {
            return;
        }
        if self.close_apply_review(cx) {
            return;
        }
        if self.close_text_editor(window, cx) {
            return;
        }
        // Ahead of the row and the form the list's field is part of, either of
        // which would go with everything typed into it.
        if self.close_field_choices(window, cx) {
            return;
        }
        // A Row view's dirty row is put back before the key is handed on.
        if self.revert_active_row(window, cx) {
            return;
        }
        if self.close_role_form(cx) {
            return;
        }
        if self.close_grants_view(cx) {
            return;
        }
        if self.close_ddl_view(cx) {
            return;
        }
        if self.close_filter_picker(cx) {
            return;
        }
        if self.close_agent_audit(cx) {
            return;
        }
        if self.deny_front_approval(cx) {
            return;
        }
        // Confirming a row clears the form in the same step that opens the
        // review, so the two are never both open on one tab. `close_new_row`
        // is scoped to the active tab's own form, so one left open elsewhere
        // falls through to the steps below instead of eating this keystroke.
        if self.close_new_row(cx) {
            return;
        }
        // The tree has nothing to back out of, so `escape` there leaves it for
        // the surface in front, as leaving any field does.
        if self.explorer_focus.contains_focused(window, cx) {
            self.refocus_front();
            cx.notify();
            return;
        }
        if self.board().is_some_and(Studio::can_go_back) && !self.chat_input_focused(window, cx) {
            self.close_board(window, cx);
            return;
        }
        // From the rows back to the statement above them. The grid itself, not
        // a cell's open input, which is a descendant of it and whose `escape`
        // cancels the edit.
        if let Some(session) = self.profile().map(|profile| &profile.session)
            && let Some(editor) = session.editor(session.active)
            && session
                .active_results()
                .is_some_and(|grid| grid.focus_handle(cx).is_focused(window))
        {
            editor.focus_handle(cx).focus(window, cx);
            cx.notify();
            return;
        }
        // The find field first, then the focus: each `escape` puts one away.
        if let Some(ObjectBody::Diagram { view, .. }) = self
            .profile()
            .and_then(|profile| profile.session.active_object())
            .map(|tab| &tab.body)
        {
            let (finding, focused) = (view.read(cx).finding(), view.read(cx).has_focus());
            if finding || focused {
                let view = view.clone();
                view.update(cx, |view, cx| match finding {
                    true => view.close_find(window, cx),
                    false => view.clear_focus(cx),
                });
                return;
            }
        }
        // Nothing of dbdelve's is stacked over the tab, so the keystroke is not
        // ours. Handing it on is what lets the completion popup close and a
        // grid cell's input cancel its edit; this binding is unscoped and would
        // otherwise win it at every depth. Never a tab switch, on any tab: that
        // is what used to take the `escape` meant for a cell edit.
        cx.propagate();
    }

    /// Between the buffer and the rows it ran: to whichever the keyboard is
    /// not in. On an object tab, which has no buffer, to its grid or canvas.
    pub(crate) fn toggle_results_focus(
        &mut self,
        _: &ToggleResultsFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() || self.dialog_in_front.get().is_some() || self.form.is_some() {
            return;
        }
        let Some(session) = self.profile().map(|profile| &profile.session) else {
            return;
        };
        let editor = session.editor(session.active);
        let in_rows = session
            .active_results()
            .is_some_and(|grid| grid.focus_handle(cx).contains_focused(window, cx))
            || session.view_focus.contains_focused(window, cx)
            || session.comparison_focus.contains_focused(window, cx)
            || session.active_object().is_some_and(|tab| match &tab.body {
                ObjectBody::Relation {
                    key_tree,
                    key_tree_focus,
                    ..
                } => key_tree.enabled && key_tree_focus.contains_focused(window, cx),
                _ => false,
            });
        let target = match (in_rows, editor) {
            (true, Some(editor)) => Focus::Buffer(editor),
            (_, editor) => match (self.front_grid(cx), editor) {
                (Some(grid), _) => grid,
                (None, Some(editor)) => Focus::Buffer(editor),
                (None, None) => return,
            },
        };
        match target {
            Focus::Grid(grid) => grid.update(cx, |table, cx| {
                crate::result_grid::take_keyboard(table, window, cx)
            }),
            Focus::Structure(grid) => grid.focus_handle(cx).focus(window, cx),
            Focus::KeyTree(handle)
            | Focus::Diagram(handle)
            | Focus::BoardEditor(handle)
            | Focus::Users(handle)
            | Focus::ViewSwitch(handle) => handle.focus(window, cx),
            Focus::Buffer(editor) | Focus::Json(editor) => {
                editor.focus_handle(cx).focus(window, cx)
            }
            Focus::Window => return,
        }
        // A hand-back asked for earlier would take the keyboard straight back.
        if let Some(profile) = self.profile_mut() {
            profile.session.editor_needs_focus = false;
        }
        cx.notify();
    }

    pub(crate) fn focus_shown_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.front_grid(cx) {
            Some(Focus::Json(editor)) => editor.focus_handle(cx).focus(window, cx),
            Some(Focus::Grid(grid)) => grid.update(cx, |table, cx| {
                result_grid::take_keyboard(table, window, cx)
            }),
            Some(Focus::KeyTree(handle) | Focus::ViewSwitch(handle)) => handle.focus(window, cx),
            _ => {
                self.refocus_front();
                return;
            }
        }
        if let Some(profile) = self.profile_mut() {
            profile.session.editor_needs_focus = false;
        }
        cx.notify();
    }

    /// The result in front that can take the keyboard. A table needs a row
    /// for the ring to sit on, while the JSON editor can also show an empty array.
    pub(super) fn front_grid(&self, cx: &App) -> Option<Focus> {
        let groups_keys = self.engine().groups_keys_as_tree();
        let session = &self.profile()?.session;
        if let Some(focus) = session.view_focus_target(cx) {
            return Some(focus);
        }
        let has_rows = |grid: &Entity<gpui_component::table::TableState<ResultGrid>>| {
            !grid.read(cx).delegate().result().rows.is_empty()
        };
        let Some(tab) = session.active_object() else {
            let tab = session.active_query_tab()?;
            let (state, grid) = tab.shown();
            let drawn = !tab.results_hidden
                && tab.plan_shown().is_none()
                && !tab.messages_shown()
                && matches!(
                    state,
                    QueryState::Running { .. } | QueryState::Complete { .. }
                );
            return (drawn && has_rows(grid)).then(|| Focus::Grid(grid.clone()));
        };
        match &tab.body {
            // The list is the rows' whole surface in Tree mode; a grid that
            // is not drawn cannot hold the keyboard for it.
            ObjectBody::Relation {
                key_tree,
                key_tree_focus,
                ..
            } if groups_keys && key_tree.enabled => Some(Focus::KeyTree(key_tree_focus.clone())),
            ObjectBody::Relation { query, results, .. } => {
                (!matches!(query, QueryState::Failed(_)) && has_rows(results))
                    .then(|| Focus::Grid(results.clone()))
            }
            ObjectBody::Structure { grid, .. } => Some(Focus::Structure(grid.clone())),
            ObjectBody::Diagram { view, .. } => {
                Some(Focus::Diagram(view.read(cx).focus_handle().clone()))
            }
            ObjectBody::Board(_) | ObjectBody::Routine(_) | ObjectBody::Users { .. } => None,
        }
    }

    /// `cmd+w` on whatever surface is in front. Closing never deletes a saved
    /// query: the sidebar still lists it, and only its own Delete removes it.
    pub(crate) fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        // The palette is over the tab and holds the keyboard: a stroke that
        // reached here through it would close a tab nobody was looking at.
        if self.palette.is_some() {
            return;
        }
        let Some(profile) = self.profile() else {
            return;
        };
        let session = &profile.session;
        if session.active_query_tab().is_none() && session.active_object().is_none() {
            return;
        }
        let tab = session.active;
        self.ask_before_close(tab, window, cx);
    }

    pub(crate) fn close_relative(
        &mut self,
        action: &CloseRelative,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let tabs = self.pane_tabs(profile);
        if let Some(at) = tabs.iter().position(|t| *t == profile.session.active) {
            let group = action.targets(&tabs, at);
            if !group.is_empty() {
                self.close_tabs(group, window, cx);
            }
        }
    }

    /// Opening the menu leaves the active tab alone. Even in complex mode a
    /// close only affects the clicked connection, in its own dragged order.
    pub(crate) fn tab_menu(
        workspace: &gpui::WeakEntity<Self>,
        owner: &str,
        tab: Tab,
        menu: PopupMenu,
        cx: &gpui::App,
    ) -> PopupMenu {
        let Some(entity) = workspace.upgrade() else {
            return menu;
        };
        let current = entity.read(cx);
        let Some(profile) = current.profiles.iter().find(|p| p.id == owner) else {
            return menu;
        };
        let pane = current.active_pane;
        let tabs = current.pane_tabs(profile);
        let Some(at) = tabs.iter().position(|t| *t == tab) else {
            return menu;
        };
        let tabs = Rc::new(tabs);
        let item = |label: &'static str, id: &'static str, group: Option<Vec<Tab>>| {
            let owner = owner.to_owned();
            let tabs = tabs.clone();
            let workspace = workspace.clone();
            // Render every stroke, including the second key of Close All.
            // A click still targets the clicked chip, even in the background.
            let hint = ui::chord_hint(id, &current.settings.custom_keybindings);
            PopupMenuItem::element(move |_, cx| {
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_between()
                    .gap(px(layout::SPACE_MD))
                    .child(label)
                    .when(!hint.is_empty(), |row| {
                        row.child(
                            div()
                                .text_color(theme(cx).text_muted)
                                .debug_selector(move || format!("tab-hint-{id}"))
                                .child(hint.clone()),
                        )
                    })
            })
            .element_label(label)
            .disabled(group.as_ref().is_some_and(Vec::is_empty))
            .on_click(move |_, window, cx| {
                _ = workspace.update(cx, |workspace, cx| {
                    // Tab ids can coincide across connections. Ignore a
                    // stale menu if its owner or strip has changed.
                    let Some(index) = workspace.profiles.iter().position(|p| {
                        p.id == owner
                            && workspace.active_pane == pane
                            && workspace.pane_tabs(p) == *tabs
                    }) else {
                        return;
                    };
                    // Activation resumes a parked batch. A close must never
                    // send the next statement, even on an unrelated tab.
                    let profile = &workspace.profiles[index];
                    if workspace.active != Some(index)
                        && profile
                            .session
                            .parked
                            .iter()
                            .any(|(_, generation)| *generation == profile.generation)
                    {
                        workspace.note(
                            crate::i18n::t("tabs.switch_to_that_connection_before_closing_tabs")
                                .into(),
                            cx,
                        );
                        return;
                    }
                    let Some(group) = &group else {
                        workspace.close_chip(index, tab, window, cx);
                        return;
                    };
                    if !group.is_empty() {
                        workspace.bring_forward(index, tab, window, cx);
                        if workspace.active == Some(index) {
                            workspace.close_tabs(group.clone(), window, cx);
                        }
                    }
                });
            })
        };
        let relative =
            |label, id, action: CloseRelative| item(label, id, Some(action.targets(&tabs, at)));
        menu.min_w(px(layout::chrome(210.)))
            .item(item(crate::i18n::t("palette.close"), "close_tab", None))
            .item(relative(
                crate::i18n::t("tabs.close_others"),
                "close_other_tabs",
                CloseRelative::Others,
            ))
            .separator()
            .item(relative(
                crate::i18n::t("tabs.close_left"),
                "close_tabs_left",
                CloseRelative::Left,
            ))
            .item(relative(
                crate::i18n::t("tabs.close_right"),
                "close_tabs_right",
                CloseRelative::Right,
            ))
            .separator()
            .item(item(
                crate::i18n::t("tabs.close_all"),
                "close_all_tabs",
                Some(tabs.to_vec()),
            ))
    }

    /// Close every tab in the strip. The ones holding unapplied cell edits are
    /// left for a single question once the rest have gone, and file tabs with
    /// unsaved changes for one Save question after it.
    pub(crate) fn close_all_tabs(
        &mut self,
        _: &CloseAllTabs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(profile) = self.profile() {
            self.close_tabs(self.pane_tabs(profile), window, cx);
        }
    }

    /// The whole close waits together. Otherwise another tab's discard
    /// question can overwrite the refused row's prompt.
    fn held_for_shared_close(&mut self, targets: &[Tab], cx: &mut Context<Self>) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        let session = &profile.session;
        let tab = session.active;
        if !targets.contains(&tab) || session.edit_mode(tab) != EditMode::Row || !self.shared(tab) {
            return false;
        }
        let Some(group) = self.pane() else {
            return false;
        };
        self.held_for_edits(
            tab,
            AfterEdits::CloseViews {
                focus: group.focus.clone(),
                targets: targets.to_vec(),
            },
            cx,
        )
    }

    /// Only the final view goes through the document close and save prompts.
    fn close_shared_view(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(profile) = self.profile().filter(|_| self.shared(tab)) else {
            return false;
        };
        let view = PaneTab::new(profile, tab);
        let active = profile.session.active == tab;
        let next = self.detach_views(Some(self.active_pane), |t| t == &view, cx);
        if active && let Some(next) = next {
            self.switch_view(self.active_pane, next, false, window, cx);
        }
        cx.notify();
        true
    }

    pub(super) fn close_tabs(
        &mut self,
        mut tabs: Vec<Tab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() {
            return;
        }
        // Text the row panel could not stage stays with its row: closing now
        // would either lose it or send the row without it.
        if self.stage_row_inputs(cx).1 {
            return;
        }
        let Some(profile) = self.profile() else {
            return;
        };
        let active = profile.session.active;
        // The tab in front goes last: closing it earlier would bring each
        // neighbour forward in turn, and a tab coming forward reads its
        // snapshot and refreshes its rows only to be closed straight after.
        tabs.sort_by_key(|tab| *tab == active);
        // Keep the outcome of running SQL visible even when the tab has
        // no grid edits. A running object preview can still be dismissed.
        let before = tabs.len();
        tabs.retain(|tab| {
            !profile.session.running(*tab)
                || (!matches!(tab, Tab::Query(_)) && !self.would_lose_on_close(*tab, cx))
        });
        if tabs.len() != before {
            self.note(
                crate::i18n::t("tabs.tabs_with_running_queries_or_pending_writes").into(),
                cx,
            );
        }
        if self.held_for_shared_close(&tabs, cx) {
            return;
        }
        tabs.retain(|tab| !self.close_shared_view(*tab, window, cx));
        if tabs.is_empty() || self.hold_tab_boards(&tabs, cx) {
            return;
        }
        let (mut dirty, clean): (Vec<Tab>, Vec<Tab>) = tabs
            .into_iter()
            .partition(|tab| self.would_lose_on_close(*tab, cx));
        if dirty.is_empty() {
            self.close_or_ask_to_save(clean, window, cx);
            return;
        }
        self.look_before_closing(&clean, cx);
        let (unsaved, clean): (Vec<Tab>, Vec<Tab>) = clean
            .into_iter()
            .partition(|tab| self.has_unsaved_file(*tab));
        for tab in clean {
            self.close_now(tab, window, cx);
        }
        if let Some(profile) = self.profile_mut() {
            // The tab in front, sorted last among those with edits, is the one
            // the prompt is over; the others go with it, and the unsaved file
            // tabs wait with them for the Save question.
            let tab = dirty.pop().expect("dirty is not empty");
            let mut also = dirty;
            also.extend(unsaved);
            profile.session.pending_discard = Some(PendingDiscard {
                tab,
                then: AfterEdits::Close { deleting: None },
                row: None,
                also,
                unsaved: false,
            });
        }
        cx.notify();
    }

    /// Close `tabs`, but leave the file tabs among them with unsaved changes
    /// for one Save / Don't Save question.
    fn close_or_ask_to_save(
        &mut self,
        tabs: Vec<Tab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.look_before_closing(&tabs, cx);
        let (unsaved, clean): (Vec<Tab>, Vec<Tab>) = tabs
            .into_iter()
            .partition(|tab| self.has_unsaved_file(*tab));
        for tab in clean {
            self.close_now(tab, window, cx);
        }
        if unsaved.is_empty() {
            return;
        }
        if let Some(profile) = self.profile_mut() {
            let mut also = unsaved;
            let tab = also.remove(0);
            profile.session.pending_discard = Some(PendingDiscard {
                tab,
                then: AfterEdits::Close { deleting: None },
                row: None,
                also,
                unsaved: true,
            });
        }
        self.ask_to_save(window, cx);
        cx.notify();
    }

    /// Mark each clean file tab among `tabs` whose file has gone since it was
    /// last looked at: a tab behind another is looked at only when it comes
    /// forward, and its buffer is now the only copy of the text. One stat
    /// each. A file changed rather than gone leaves nothing of the user's
    /// in a clean buffer, so it closes unasked.
    fn look_before_closing(&mut self, tabs: &[Tab], cx: &mut Context<Self>) {
        for tab in tabs {
            let Tab::Query(id) = *tab else {
                continue;
            };
            let gone = self
                .profile()
                .and_then(|profile| profile.session.query_tab(id)?.file.as_ref())
                .is_some_and(|file| {
                    file.saved.is_some() && matches!(crate::sql_file::stamp(&file.path), Ok(None))
                });
            if gone {
                self.mark_gone(id, cx);
            }
        }
    }

    /// A file tab holding text its file does not. An untitled tab is never
    /// asked about.
    pub(crate) fn has_unsaved_file(&self, tab: Tab) -> bool {
        let Tab::Query(id) = tab else {
            return false;
        };
        self.profile()
            .and_then(|profile| profile.session.query_tab(id))
            .is_some_and(|tab| tab.dirty)
    }

    /// Close a tab, asking first if it holds cell edits nobody has applied.
    ///
    /// Every gesture that takes a tab away comes through here -- `cmd+w`, the
    /// chip's own close button, the palette -- because the edits are lost the
    /// same way whichever one it was, and a guard on one path is a guard on
    /// none.
    pub(crate) fn ask_before_close(
        &mut self,
        tab: Tab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Refused text stops the close: the row is neither sent without it
        // nor discarded with it.
        if self.stage_row_inputs(cx).1 {
            return;
        }
        if self.held_for_shared_close(&[tab], cx) || self.close_shared_view(tab, window, cx) {
            return;
        }
        if self.hold_tab_boards(&[tab], cx) {
            return;
        }
        if !self.held_for_edits(tab, AfterEdits::Close { deleting: None }, cx) {
            self.close_or_ask_to_save(vec![tab], window, cx);
        }
    }

    /// Whether `then` is held back because `tab`'s grid holds edits nobody has
    /// applied; `true` means the caller stops, having changed nothing.
    ///
    /// Asked on every target and engine alike: what a send does differs
    /// between them, but an unapplied edit is replaced by a requery the same
    /// way on all of them. The action waits on `pending_discard` as data, to be
    /// carried out by [`Self::resume_after_edits`] if the user lets the edits
    /// go.
    ///
    /// A Row view's row is one Row mode can save, so `then` goes with the row's
    /// send (`save_row`) and is carried out, from render, only when that send
    /// lands ([`Self::resume_released`]). A send that fails, or is stopped by the
    /// mode, drops it and puts back what it had changed. The user repeats the
    /// action, and a row the server has refused (it stays marked until it is
    /// edited, reverted or sent) is not sent again: the prompt asks whether to
    /// drop that row, and Discard drops it alone and carries the action out.
    /// A Draft view is asked about every edit.
    pub(crate) fn held_for_edits(
        &mut self,
        tab: Tab,
        then: AfterEdits,
        cx: &mut Context<Self>,
    ) -> bool {
        // Text not yet staged is asked about only on a close. A filter stages
        // it before it asks here (`stage_open_inputs`).
        let held = match then {
            AfterEdits::Close { .. } => self.would_lose_on_close(tab, cx),
            _ => self.has_unapplied_edits(tab, cx),
        };
        if !held {
            return false;
        }
        if let Tab::Object(id) = tab
            && let Some(profile) = self.profile()
            && profile.session.edit_mode(tab) == EditMode::Row
            && let Some(row) = profile
                .session
                .results(tab)
                .and_then(|results| results.read(cx).delegate().row_to_send())
        {
            let refused = profile.session.results(tab).is_some_and(|results| {
                results
                    .read(cx)
                    .delegate()
                    .send_failure()
                    .is_some_and(|(marked, _)| marked == row)
            });
            if profile.session.running(tab) {
                self.note(
                    crate::i18n::t("editing.the_previous_row_is_still_being_saved").into(),
                    cx,
                );
                self.put_back(tab, then);
            } else if refused {
                // The server has already refused this row as it stands (an
                // edit clears the mark), so sending it again would only hear
                // the same answer. The user is asked whether to drop it.
                if let Some(profile) = self.profile_mut() {
                    profile.session.pending_discard = Some(PendingDiscard {
                        tab,
                        then,
                        row: Some(row),
                        also: Vec::new(),
                        unsaved: false,
                    });
                }
                cx.notify();
            } else if !self.save_row(id, row, None, Some(then.clone()), cx) {
                // `save_row` said why it sent nothing.
                self.put_back(tab, then);
            }
            return true;
        }
        // Edits in flight are neither the user's to discard nor ours to wait
        // on: the send decides what becomes of them, and a prompt over them
        // would answer before it has.
        if !matches!(then, AfterEdits::Close { .. })
            && self
                .profile()
                .is_some_and(|profile| profile.session.running(tab))
        {
            self.note(
                crate::i18n::t("tabs.this_tab_s_edits_are_still_being").into(),
                cx,
            );
            // What the action changed before it asked, a filter bar, goes back:
            // the action is not going ahead.
            self.put_back(tab, then);
            return true;
        }
        if let Some(profile) = self.profile_mut() {
            profile.session.pending_discard = Some(PendingDiscard {
                tab,
                then,
                row: None,
                also: Vec::new(),
                unsaved: false,
            });
        }
        cx.notify();
        true
    }

    /// Undoes what an action that is not going ahead changed before it asked:
    /// a filter bar the user edited goes back to what it was.
    pub(crate) fn put_back(&mut self, tab: Tab, then: AfterEdits) {
        if let Some(profile) = self.profile_mut() {
            profile.session.put_back(tab, then);
        }
    }

    /// Carries out the action a landed row send released, from render for the
    /// `Window` its handler needs (`restore_objects` is the precedent). Waits
    /// while the tab is still reading, since a requery over a read in flight
    /// would be dropped; drops the action when its tab has gone. With rows still
    /// edited, the handler meets [`Self::held_for_edits`] again and the next row
    /// is sent.
    pub(crate) fn resume_released(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let Some((tab, _)) = &profile.session.resume_after else {
            return;
        };
        if profile.session.running(*tab) {
            return;
        }
        let open = profile.session.results(*tab).is_some();
        let Some((tab, then)) = self
            .profile_mut()
            .and_then(|profile| profile.session.resume_after.take())
        else {
            return;
        };
        // Text typed since the send went out is not finished, and a filter
        // stages what it finds: resumed now, it would save a half-typed row.
        let typing = matches!(then, AfterEdits::Filter { .. }) && self.has_unstaged_text(tab, cx);
        if typing {
            self.note(
                crate::i18n::t("tabs.finish_editing_the_row_before_filtering").into(),
                cx,
            );
        }
        if open && !typing {
            self.resume_after_edits(tab, then, window, cx);
        } else {
            self.put_back(tab, then);
        }
    }

    /// Whether `tab`'s grids hold staged edits nobody has applied.
    pub(crate) fn has_unapplied_edits(&self, tab: Tab, cx: &App) -> bool {
        self.profile().is_some_and(|profile| {
            profile
                .session
                .tab_grids(tab)
                .iter()
                .any(|grid| grid.read(cx).delegate().has_pending())
        })
    }

    /// Whether the rows of `tab` are not to be read again unasked: over staged
    /// edits, or under a text editor, whose text could not be saved to the rows
    /// that replace them.
    pub(crate) fn keeps_rows(&self, tab: Tab, cx: &App) -> bool {
        self.has_unapplied_edits(tab, cx)
            || self
                .profile()
                .is_some_and(|profile| profile.session.has_unsaved_text(Some(tab), cx))
    }

    /// Staged edits, and drafts that never became one: an open cell input,
    /// a row panel field whose staging was refused, or the text editor. A
    /// close would lose any of them without a word.
    pub(crate) fn would_lose_on_close(&self, tab: Tab, cx: &App) -> bool {
        self.has_unapplied_edits(tab, cx) || self.has_unstaged_text(tab, cx)
    }

    /// The drafts of [`Self::would_lose_on_close`] alone.
    pub(super) fn has_unstaged_text(&self, tab: Tab, cx: &App) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        let drafts = profile
            .session
            .tab_grids(tab)
            .iter()
            .any(|grid| grid.read(cx).delegate().has_draft(cx));
        let row_draft = self.row_panel.inputs.as_ref().is_some_and(|inputs| {
            inputs.tab == tab
                && inputs.profile == profile.id
                && inputs
                    .fields
                    .iter()
                    .flatten()
                    .any(|field| field.input.read(cx).value().as_str() != field.seed.as_str())
        });
        drafts || row_draft || profile.session.has_unsaved_text(Some(tab), cx)
    }

    /// Carry out a close that has been decided on.
    pub(crate) fn close_now(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        match tab {
            Tab::Object(id) => self.close_object(id, window, cx),
            Tab::Query(id) => self.close_buffer(id, window, cx),
        }
    }

    /// Ask the server to stop what `tab` is running, if it is running something.
    ///
    /// For a tab on its way out: left running, its statement holds the
    /// connection while nothing is left to show it.
    pub(crate) fn stop_run(&mut self, tab: Tab, cx: &mut Context<Self>) {
        // The session the tab runs on, as `cancel_query` stops it: closing a
        // bound tab stops its statement where it is running.
        let Some(connection) = self
            .profile()
            .and_then(|profile| profile.connection_to_stop(tab))
        else {
            return;
        };
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let Some((QueryState::Running { cancel, .. }, _)) = profile.session.slot(tab) else {
            return;
        };
        let mut cancels = vec![cancel.clone()];
        // A queue's statements running at once are each stopped by their own.
        if let Tab::Query(id) = tab
            && let Some(queue) = profile
                .session
                .query_tab(id)
                .and_then(|query| query.queue.as_ref())
        {
            cancels.extend(
                queue
                    .done
                    .iter()
                    .filter_map(|finished| match &finished.state {
                        QueryState::Running { cancel, .. } => Some(cancel.clone()),
                        _ => None,
                    }),
            );
        }
        let cancel_task = spawn_cancel(cx.background_executor(), move || {
            cancels
                .iter()
                .map(|cancel| connection.cancel(cancel))
                .fold(Ok(()), Result::and)
        });
        // Said as `cancel_query` says it: the tab has gone, so a statement
        // still running behind it is all the more worth knowing about.
        cx.spawn(async move |workspace, cx| {
            if let Err(error) = cancel_task.await {
                _ = workspace.update(cx, |workspace, cx| workspace.note(error.message, cx));
            }
        })
        .detach();
    }

    /// Drop the edits of the tab the discard prompt was raised over, and do
    /// what it was raised for, or, over unsaved files, Don't Save. Discarded
    /// edits still leave a file tab's unsaved text to ask about.
    pub(crate) fn confirm_discard_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(discard) = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_discard.take())
        else {
            return;
        };
        if discard.unsaved {
            for tab in discard.tabs().collect::<Vec<_>>() {
                self.close_now(tab, window, cx);
            }
            self.refocus_unless_asking();
            cx.notify();
            return;
        }
        // The grids the question read, every one of them: a Discard that left
        // one holding edits would put the action back in front of the prompt.
        let grids = self
            .profile()
            .map(|profile| {
                std::iter::once(discard.tab)
                    .chain(discard.also.iter().copied())
                    .flat_map(|tab| profile.session.tab_grids(tab))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for grid in grids {
            grid.update(cx, |table, cx| {
                match discard.row {
                    // The one row the server refused: another row's edits are
                    // not the user's to lose here, and the action sends them.
                    Some(row) => table.delegate_mut().discard_row(row),
                    None => table.delegate_mut().discard_pending(),
                }
                table.refresh(cx);
            });
        }
        if let Some(profile) = self.profile_mut() {
            profile.session.drop_apply_review_of(discard.tab);
            for tab in &discard.also {
                profile.session.drop_apply_review_of(*tab);
            }
            // Asked about by a close alone; anything else leaves its text.
            if discard.row.is_none() && matches!(discard.then, AfterEdits::Close { .. }) {
                for tab in discard.tabs() {
                    profile.session.close_text_editor(tab);
                }
            }
        }
        // The row panel's text goes with the edits: left in its inputs, it
        // would raise the same question again when the action is carried out.
        let profile_id = self.profile().map(|profile| profile.id.clone());
        if self.row_panel.inputs.as_ref().is_some_and(|inputs| {
            Some(&inputs.profile) == profile_id.as_ref()
                && (inputs.tab == discard.tab || discard.also.contains(&inputs.tab))
        }) {
            self.row_panel.inputs = None;
        }
        if discard.also.is_empty() {
            self.resume_after_edits(discard.tab, discard.then, window, cx);
        } else {
            // Close All Tabs: the file tabs it held with the edits are asked
            // about in one Save question, with any whose edits just went.
            let mut tabs = discard.also;
            tabs.push(discard.tab);
            self.close_or_ask_to_save(tabs, window, cx);
        }
        self.refocus_unless_asking();
        cx.notify();
    }

    /// Save in the close question: each file written closes, and one that
    /// cannot be written stays open, saying why.
    pub(crate) fn save_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(discard) = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_discard.take())
        else {
            return;
        };
        let ids = discard
            .tabs()
            .filter_map(|tab| match tab {
                Tab::Query(id) => Some(id),
                Tab::Object(_) => None,
            })
            .collect();
        self.save_in_place(ids, true, window, cx);
        self.refocus_unless_asking();
    }

    /// Focus back on the tab in front, unless what was just answered raised
    /// another question, which holds the keyboard itself.
    pub(super) fn refocus_unless_asking(&mut self) {
        let asking = self.profile().is_some_and(|profile| {
            profile.session.pending_discard.is_some() || profile.session.pending_overwrite.is_some()
        });
        if !asking {
            self.refocus_front();
        }
    }

    /// Carry out what was held back for `tab`'s edits, which are gone. Each
    /// arm calls the handler the guard stands in, which passes it this time.
    /// Anything but a close does nothing when `tab` is not the tab in front: a
    /// prompt never acts on another tab.
    pub(crate) fn resume_after_edits(
        &mut self,
        tab: Tab,
        then: AfterEdits,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let in_front = self.profile().map(|profile| profile.session.active) == Some(tab);
        match then {
            AfterEdits::Close {
                deleting: Some((owner, name)),
            } => self.delete_saved_query_now(owner, name, window, cx),
            // Asked again rather than closed outright: the rows a Row view
            // still holds are sent first.
            AfterEdits::Close { deleting: None } => self.ask_before_close(tab, window, cx),
            _ if !in_front => self.put_back(tab, then),
            AfterEdits::Requery {
                filter,
                sort,
                limit,
                offset,
            } => {
                if let Tab::Object(id) = tab {
                    self.requery_relation(
                        id,
                        move |tab_filter, tab_sort, tab_limit, tab_offset| {
                            *tab_filter = filter;
                            *tab_sort = sort;
                            *tab_limit = limit;
                            *tab_offset = offset;
                            true
                        },
                        cx,
                    );
                }
            }
            AfterEdits::Refresh => {
                if let Tab::Object(id) = tab {
                    self.refresh_relation(id, cx);
                }
            }
            AfterEdits::Filter { before } => {
                if let Tab::Object(id) = tab {
                    self.apply_filter(id, before, window, cx);
                }
            }
            AfterEdits::ViewSorting(client) => self.set_view_sorting(client, window, cx),
            AfterEdits::Run => self.run_query(&RunQuery, window, cx),
            AfterEdits::Sort(column) => self.sort_column(&SortColumn { column }, window, cx),
            AfterEdits::Rerun { index, sql } => {
                self.rerun_queued(tab, index, sql, cx);
            }
            AfterEdits::Activate(next) => self.activate_tab(next, window, cx),
            AfterEdits::CloseViews { focus, mut targets } => {
                let Some(profile) = self.profile() else {
                    return;
                };
                let Some(group) = self
                    .pane()
                    .filter(|p| p.focus == focus && p.selected == PaneTab::new(profile, tab))
                else {
                    return;
                };
                targets.retain(|t| {
                    group.tabs.contains(&PaneTab::new(profile, *t))
                        && (*t != tab || self.shared(tab))
                });
                if !targets.is_empty() {
                    self.close_tabs(targets, window, cx);
                }
            }
            AfterEdits::FocusPane {
                pane,
                next,
                hide_current,
                handles,
            } => {
                if self.profile().is_some_and(|profile| {
                    profile.session.active == tab
                        && self
                            .split
                            .as_ref()
                            .and_then(|tree| tree.handles(self.active_pane, pane))
                            .as_ref()
                            == Some(&handles)
                }) {
                    self.switch_view(pane, next, hide_current, window, cx);
                    self.reveal_pane(pane);
                }
            }
            AfterEdits::EditMode(mode) => self.set_edit_mode(mode, cx),
        }
    }

    /// Put the prompt away. A changed filter bar goes back to what it was: the
    /// bars were changed before anything could ask, and are the state the tab
    /// saves and restores from.
    pub(crate) fn cancel_discard_close(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(discard) = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_discard.take())
        else {
            return false;
        };
        self.put_back(discard.tab, discard.then);
        self.refocus_front();
        cx.notify();
        true
    }

    pub(crate) fn cancel_delete_query(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_delete.take())
            .is_some();
        if cancelled {
            self.refocus_front();
            cx.notify();
        }
        cancelled
    }
}

/// Hand the keyboard back to the tab in front on the next frame, for an input
/// taken away while it had it: an unmounted input keeps the window's focus,
/// and with it every keybinding.
fn refocus_front_later(window: &mut Window, cx: &mut Context<Workspace>) {
    cx.defer_in(window, |workspace, _, cx| {
        workspace.refocus_front();
        cx.notify();
    });
}
