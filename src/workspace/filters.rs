//! The filter bars as the user edits them, above the rows they narrow.
//!
//! These were methods on `Workspace` in main.rs. Rust lets one inherent
//! impl live in as many modules as it has concerns; they moved out whole.

use std::rc::Rc;

use gpui::EntityId;
use gpui_component::input::{CompletionProvider, EditorState};

use super::*;
use crate::completion::offers_on_pick;
use crate::filter::refusal;
use crate::session::AfterEdits;

impl Workspace {
    /// Run a relation's statement again. The rows are a snapshot, and this is
    /// the only way to ask for a newer one.
    ///
    /// The structure is a snapshot too, and was loaded once when the tab
    /// opened: a column added or a key declared since then stayed invisible
    /// until the tab was closed and reopened. It is what decides which cells
    /// can be edited and which can be followed, so rows read fresh against a
    /// stale one are not a fresh answer. A structure tab holds nothing else,
    /// so the structure is all it refreshes.
    pub(crate) fn refresh_relation(&mut self, id: u64, cx: &mut Context<Self>) {
        // First, before the notice, the structure load, the count and `stale`
        // change: a refresh asked of a tab holding edits and then cancelled
        // would leave the next visit re-reading it.
        if self.held_for_edits(Tab::Object(id), AfterEdits::Refresh, cx) {
            return;
        }
        self.clear_notice();
        // Users and roles has no relation behind it: its refresh reads the
        // roles again.
        if self.profile().is_some_and(|profile| {
            (profile.session.objects.iter())
                .any(|tab| tab.id == id && matches!(tab.body, ObjectBody::Users { .. }))
        }) {
            self.refresh_roles(cx);
            return;
        }
        if self
            .profile()
            .and_then(|profile| profile.session.objects.iter().find(|tab| tab.id == id))
            // Neither a routine nor a dashboard has a structure to ask for.
            .is_some_and(|tab| !matches!(tab.body, ObjectBody::Routine(_) | ObjectBody::Board(_)))
        {
            self.load_structure(id, cx);
        }
        if let Some(ObjectBody::Relation { count, stale, .. }) = self
            .profile_mut()
            .and_then(|profile| profile.session.objects.iter_mut().find(|tab| tab.id == id))
            .map(|tab| &mut tab.body)
        {
            // A count from before the refresh describes rows that may be
            // gone; one still running is left to answer.
            if let RowCount::Counted(..) = count {
                *count = RowCount::Unasked;
            }
            // What tells `requery_relation` to keep these rows on screen until
            // the new ones land.
            *stale = true;
        }
        self.requery_relation(id, |_, _, _, _| true, cx);
    }

    pub(crate) fn refresh_active_relation(
        &mut self,
        _: &RefreshRelation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.board().is_some() {
            self.review_board_refresh(window, cx);
        } else if let Some(Tab::Object(id)) = self.profile().map(|profile| profile.session.active) {
            self.refresh_relation(id, cx);
        }
    }

    /// Ask a relation's preview for a different number of rows, or for all of
    /// them.
    pub(crate) fn set_row_limit(
        &mut self,
        action: &SetRowLimit,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = action.rows;
        self.clear_notice();
        let Some(Tab::Object(id)) = self.profile().map(|profile| profile.session.active) else {
            return;
        };
        self.requery_relation(
            id,
            move |_, _, limit, offset| {
                let moved = *limit != rows;
                *limit = rows;
                if moved {
                    // A new page size redraws every page boundary, so the only
                    // page that still means anything is the first.
                    *offset = 0;
                }
                moved
            },
            cx,
        );
    }

    /// Run the filter the bars add up to (spec §2.4). The bars are the only
    /// state there is: the expression is derived here rather than kept beside
    /// them, so the controls on screen and the statement that ran cannot
    /// disagree.
    ///
    /// `before` is the bars as they were when the caller changed them: put
    /// back by Cancel if the tab's edits are what stops the filter running.
    /// `false` means the change was refused or waits on those edits.
    pub(crate) fn apply_filter(
        &mut self,
        id: u64,
        before: Option<Vec<FilterRow>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let engine = self.engine();
        let Some(derived) = self.profile().and_then(|profile| {
            let tab = profile.session.objects.iter().find(|tab| tab.id == id)?;
            match &tab.body {
                ObjectBody::Relation {
                    filters,
                    structure,
                    filter,
                    ..
                } => {
                    let columns = match structure {
                        StructureState::Loaded(structure) => structure.columns.as_slice(),
                        _ => &[],
                    };
                    let bars = filter_bars(filters);
                    Some(match refusal(engine, &bars) {
                        Some(sentence) => Err(sentence),
                        None => Ok((derived_filter(engine, &bars, columns), filter.clone())),
                    })
                }
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            }
        }) else {
            return false;
        };
        let (derived, current) = match derived {
            Ok(derived) => derived,
            Err(sentence) => {
                self.note(sentence.to_string(), cx);
                return false;
            }
        };
        // A filter the tab already has runs nothing, as `changed_filter` will
        // say, so it asks nothing either.
        if current.trim() != derived.trim() {
            let then = AfterEdits::Filter { before };
            if !self.stage_open_inputs(id, window, cx) {
                self.put_back(Tab::Object(id), then);
                return false;
            }
            if self.held_for_edits(Tab::Object(id), then, cx) {
                return false;
            }
        }
        self.clear_notice();
        self.requery_relation(
            id,
            move |filter, _, _, offset| changed_filter(filter, offset, &derived),
            cx,
        );
        true
    }

    /// Stage what is typed in tab `id`'s open cell and in the row panel, which
    /// new rows would drop without a word. `false` when either refused its
    /// text, which then stays where it was typed.
    fn stage_open_inputs(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(grid) = self
            .profile()
            .and_then(|profile| profile.session.results(Tab::Object(id)).cloned())
        else {
            return true;
        };
        // A bar's menu hands the keyboard back to what had it before, and an
        // open cell's input goes with the rows.
        let input = grid.read(cx).delegate().input_focus(cx);
        if input.is_some() && self.left_with_filter != window.focused(cx) {
            self.left_with_filter = input;
        }
        // Writes being sent take no edit. `held_for_edits` stops for staged
        // ones and not for text, nor for a Delete row, which stages nothing.
        if self
            .profile()
            .is_some_and(|profile| !profile.session.may_stage_into(Tab::Object(id)))
        {
            let typed = self.has_unstaged_text(Tab::Object(id), cx);
            if typed {
                self.note(
                    crate::i18n::t("tabs.this_tab_s_edits_are_still_being").into(),
                    cx,
                );
            }
            return !typed;
        }
        // Staging the panel closes the grid's input on the same cell, so two
        // texts for one cell are the user's to choose between.
        if self.cell_typed_twice(&grid, cx) {
            self.note(
                crate::i18n::t("filters.this_cell_holds_two_edits").into(),
                cx,
            );
            return false;
        }
        if self.stage_row_inputs(cx).1 {
            return false;
        }
        let cell = grid.read(cx).delegate();
        if cell.has_draft(cx)
            && let Some(reason) = cell.commit_refusal(cx)
        {
            self.note(reason.into(), cx);
            return false;
        }
        let staged = grid.update(cx, |table, cx| {
            cx.notify();
            let typing = table.focus_handle(cx).contains_focused(window, cx);
            let staged = table.delegate_mut().commit_edit(cx);
            // The input is gone, and a filter box may have the keyboard.
            if staged && typing {
                table.focus_handle(cx).focus(window, cx);
            }
            staged
        });
        if !staged {
            self.ask_mode_for_cell(cx);
            self.note(crate::i18n::t("filters.press_esc_in_the_cell").into(), cx);
        }
        staged
    }

    /// Whether the row panel and `grid`'s open input hold different text, both
    /// typed and neither staged, for one cell.
    fn cell_typed_twice(
        &self,
        grid: &Entity<gpui_component::table::TableState<ResultGrid>>,
        cx: &App,
    ) -> bool {
        let Some(inputs) =
            (self.row_panel.inputs.as_ref()).filter(|inputs| inputs.name(grid, inputs.row, cx))
        else {
            return false;
        };
        let cell = grid.read(cx).delegate();
        inputs.fields.iter().enumerate().any(|(col, field)| {
            let Some(field) = field else { return false };
            let panel = date_card::taken(&field.date_card, field.input.read(cx).value(), cx);
            cell.input_text(inputs.row, col, cx)
                .is_some_and(|(text, seed)| panel != field.seed && text != seed && panel != text)
        })
    }

    /// [`Self::apply_filter`] after a change to the bars, or the bars put back
    /// as they were in `before` when the engine refuses the result. Left
    /// changed, the bars would not be the ones the tab's filter came from, and
    /// they are what the tab saves and restores from.
    fn apply_changed_filter(
        &mut self,
        id: u64,
        before: Option<Vec<FilterRow>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let engine = self.engine();
        let refused = self
            .filter_rows_mut(id)
            .and_then(|rows| refusal(engine, &filter_bars(rows)));
        match (refused, before) {
            (Some(sentence), Some(before)) => {
                let then = AfterEdits::Filter {
                    before: Some(before),
                };
                self.put_back(Tab::Object(id), then);
                self.note(sentence.to_string(), cx);
                false
            }
            (_, before) => self.apply_filter(id, before, window, cx),
        }
    }

    /// Finish what [`Session::put_back`] has no window for: each box says again
    /// what its bar's operator takes, and the tab gets the focus of a box that
    /// went with the change.
    pub(crate) fn settle_put_back_bars(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine();
        let Some(profile) = self.profile_mut() else {
            return;
        };
        for (id, gone) in std::mem::take(&mut profile.session.bars_put_back) {
            for bar in self.filter_rows_mut(id).into_iter().flatten() {
                let hint = value_placeholder(engine, bar.raw, bar.operator);
                bar.value
                    .update(cx, |input, cx| input.set_placeholder(hint, window, cx));
            }
            if (gone.iter()).any(|input| input.focus_handle(cx).is_focused(window)) {
                self.refocus_unless_asking();
            }
        }
    }

    /// Open the values of the enum column the user just picked for a bar, or
    /// picked an operator over, while its box is empty: nobody can type the
    /// start of a value they do not know.
    ///
    /// Not over a box emptied since its last Enter, where the next Enter
    /// clears the filter rather than taking a value.
    fn show_filter_choices(
        &mut self,
        id: u64,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bar) = self.filter_row_mut(id, row) else {
            return;
        };
        let (input, applied) = (bar.value.clone(), !bar.applied.is_empty());
        let offers = self
            .filter_choices(id, input.entity_id())
            .is_some_and(|(operator, choices)| offers_on_pick(choices, operator));
        if !offers || applied || !input.read(cx).value().is_empty() {
            return;
        }
        // Deferred because the provider reads the workspace, which is being
        // updated here.
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| input.show_completions(window, cx));
        });
    }

    /// Enter in one bar: what it holds now becomes what it applies, and the
    /// filter runs. Only that bar -- text typed into another stays unsent
    /// until Enter there.
    pub(crate) fn submit_filter(
        &mut self,
        id: u64,
        input: &Entity<EditorState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = input.read(cx).value().to_string();
        let before = self.filter_rows_mut(id).map(|rows| rows.clone());
        if let Some(row) = self
            .filter_rows_mut(id)
            .and_then(|rows| rows.iter_mut().find(|row| &row.value == input))
        {
            row.applied = value;
        }
        self.apply_changed_filter(id, before, window, cx);
    }

    /// Add a bar to the active preview and put the cursor in it. Nothing runs
    /// yet: a bar with no value narrows nothing.
    pub(crate) fn add_filter(
        &mut self,
        _: &AddFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Over a modal the stroke is the modal's, as in `focus_sidebar`.
        if self.palette.is_some() || self.dialog_in_front.get().is_some() || self.form.is_some() {
            return;
        }
        let Some(Tab::Object(id)) = self.profile().map(|profile| profile.session.active) else {
            return;
        };
        self.push_filter_row(id, window, cx);
        self.focus_filter(window, cx);
    }

    /// Take a bar away and ask again without it.
    pub(crate) fn remove_filter(
        &mut self,
        action: &RemoveFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Tab::Object(id)) = self.profile().map(|profile| profile.session.active) else {
            return;
        };
        self.left_with_filter = window.focused(cx);
        let row = action.row;
        let before = self.filter_rows_mut(id).map(|rows| rows.clone());
        match self.filter_rows_mut(id) {
            Some(filters) if row < filters.len() => {
                // Buttons dispatch actions along the focused element's path.
                // Keep that path mounted when the focused editor goes away.
                if filters
                    .remove(row)
                    .value
                    .focus_handle(cx)
                    .is_focused(window)
                {
                    self.refocus_front();
                }
            }
            _ => return,
        }
        self.apply_changed_filter(id, before, window, cx);
        cx.notify();
    }

    /// Point a bar at a column and ask again. A value it held for another
    /// column stays; SQL it held as a raw bar goes, since as a value to
    /// compare against it would only be quoted into a predicate nobody meant.
    pub(crate) fn set_filter_column(
        &mut self,
        action: &SetFilterColumn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_object_id() else {
            return;
        };
        let engine = self.engine();
        let before = self.filter_rows_mut(id).map(|rows| rows.clone());
        let Some(filter) = self.filter_row_mut(id, action.row) else {
            return;
        };
        filter.column = Some(action.column.clone());
        // One the new column does not take would leave the bar narrowing
        // nothing under an operator the dropdown no longer lists.
        if !filter.operator.offered(engine, filter.column.as_deref()) {
            filter.operator = Operator::default();
        }
        let (operator, input) = (filter.operator, filter.value.clone());
        let was_raw = filter.raw;
        if was_raw {
            self.switch_filter_shape(id, action.row, false, String::new(), window, cx);
        } else {
            input.update(cx, |input, cx| {
                input.set_placeholder(value_placeholder(engine, false, operator), window, cx);
            });
        }
        let ran = self.apply_changed_filter(id, before, window, cx);
        if was_raw {
            self.leave_filter_box(id, action.row, input, ran, window, cx);
        }
        if ran {
            self.show_filter_choices(id, action.row, window, cx);
        }
        cx.notify();
    }

    /// Turn a bar into a raw one. The value it already holds stays in the box:
    /// it is the only thing the two shapes have in common, and dropping it
    /// would lose what was typed to a dropdown.
    pub(crate) fn set_filter_raw(
        &mut self,
        action: &SetFilterRaw,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_object_id() else {
            return;
        };
        let before = self.filter_rows_mut(id).map(|rows| rows.clone());
        let Some(filter) = self.filter_row_mut(id, action.row) else {
            return;
        };
        // Picked again: a new box would drop the filter the bar applies.
        if filter.raw {
            return;
        }
        let input = filter.value.clone();
        let text = input.read(cx).value().to_string();
        let caret = input.read(cx).selected_range();
        self.switch_filter_shape(id, action.row, true, text, window, cx);
        if let Some(filter) = self.filter_row_mut(id, action.row) {
            filter
                .value
                .clone()
                .update(cx, |input, cx| input.set_selected_range(caret, cx));
        }
        let ran = self.apply_changed_filter(id, before, window, cx);
        self.leave_filter_box(id, action.row, input, ran, window, cx);
        cx.notify();
    }

    /// Give a bar a new box, holding `text`, for the other of its two shapes.
    /// A new one because the bars a cancelled change puts back hold the old
    /// one, which has to come back with its own text and completions.
    ///
    /// Nothing is applied: a value to compare against would run as written
    /// once raw, and SQL would be quoted once it is a value.
    fn switch_filter_shape(
        &mut self,
        id: u64,
        row: usize,
        raw: bool,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(filter) = self.filter_row_mut(id, row) else {
            return;
        };
        let bar = FilterBar {
            column: filter.column.clone(),
            operator: filter.operator,
            conjunction: filter.conjunction,
            raw,
            value: text,
        };
        let completions = self.filter_completions(id);
        let mut switched = filter_row(self.engine(), id, bar, completions, window, cx);
        switched.applied.clear();
        if let Some(filter) = self.filter_row_mut(id, row) {
            switched.id = filter.id;
            *filter = switched;
        }
    }

    /// Move the focus out of `old`, the box a bar had before its shape
    /// changed: into the new one once the change `ran`, and to the tab while it
    /// waits, since the bar may yet go back to the old box, or where the bar
    /// draws no box.
    fn leave_filter_box(
        &mut self,
        id: u64,
        row: usize,
        old: Entity<EditorState>,
        ran: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Deferred because the menu the shape was picked from hands focus back
        // as it closes.
        cx.defer_in(window, move |workspace, window, cx| {
            let Some((input, shown)) = workspace
                .filter_row_mut(id, row)
                .map(|bar| (bar.value.clone(), bar.shows_value()))
            else {
                return;
            };
            if input == old || !old.focus_handle(cx).is_focused(window) {
                return;
            }
            if ran && shown {
                input.focus_handle(cx).focus(window, cx);
            } else {
                workspace.refocus_unless_asking();
                cx.notify();
            }
        });
    }

    pub(crate) fn set_filter_operator(
        &mut self,
        action: &SetFilterOperator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_object_id() else {
            return;
        };
        let before = self.filter_rows_mut(id).map(|rows| rows.clone());
        let Some(filter) = self.filter_row_mut(id, action.row) else {
            return;
        };
        filter.operator = action.operator;
        let input = filter.value.clone();
        input.update(cx, |input, cx| {
            input.set_placeholder(
                value_placeholder(self.engine(), false, action.operator),
                window,
                cx,
            );
        });
        if self.apply_changed_filter(id, before, window, cx) {
            self.show_filter_choices(id, action.row, window, cx);
        }
        // An operator that takes no value takes the box away, and the focus path
        // with it. Deferred for the reason `leave_filter_box` gives.
        let row = action.row;
        cx.defer_in(window, move |workspace, window, cx| {
            let undrawn = workspace
                .filter_row_mut(id, row)
                .is_some_and(|bar| bar.value == input && !bar.shows_value());
            if undrawn && input.focus_handle(cx).is_focused(window) {
                workspace.refocus_unless_asking();
                cx.notify();
            }
        });
        cx.notify();
    }

    pub(crate) fn toggle_filter_join(
        &mut self,
        action: &ToggleFilterJoin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_object_id() else {
            return;
        };
        let before = self.filter_rows_mut(id).map(|rows| rows.clone());
        match self.filter_row_mut(id, action.row) {
            Some(filter) => filter.conjunction = filter.conjunction.toggled(),
            None => return,
        }
        self.apply_changed_filter(id, before, window, cx);
        cx.notify();
    }

    /// Flip the joiner the next bar will carry. Shown on the "Add filter" row
    /// so the choice is made where the bar is added rather than after it lands.
    pub(crate) fn toggle_next_join(
        &mut self,
        _: &ToggleNextJoin,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.active_object_id() else {
            return;
        };
        if let Some(ObjectBody::Relation { next_join, .. }) = self.object_body_mut(id) {
            *next_join = next_join.toggled();
        }
        cx.notify();
    }

    /// Take every bar off the active preview and ask for the whole relation.
    pub(crate) fn clear_filter(
        &mut self,
        _: &ClearFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Over a modal the stroke is the modal's, as in `focus_sidebar`.
        if self.palette.is_some() || self.dialog_in_front.get().is_some() || self.form.is_some() {
            return;
        }
        let Some(Tab::Object(id)) = self.profile().map(|profile| profile.session.active) else {
            return;
        };
        let Some(filters) = self.filter_rows_mut(id) else {
            return;
        };
        let before = std::mem::take(filters);
        self.left_with_filter = window.focused(cx);
        if before
            .iter()
            .any(|row| row.value.focus_handle(cx).is_focused(window))
        {
            self.refocus_front();
        }
        self.apply_filter(id, Some(before), window, cx);
        cx.notify();
    }

    /// Put the cursor in the active preview's filter, adding the bar to type
    /// into when none has a box: the ask is to filter, and an empty stack, or
    /// one only asking whether values are there, has nowhere to do it.
    pub(crate) fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Tab::Object(id)) = self.profile().map(|profile| profile.session.active) else {
            return;
        };
        if self
            .filter_rows_mut(id)
            .is_some_and(|filters| !filters.iter().any(FilterRow::shows_value))
        {
            self.push_filter_row(id, window, cx);
        }
        // A bar asking only whether a value is there draws no box, and a
        // focused handle that is not on screen leaves no dispatch path.
        if let Some(input) = self
            .filter_rows_mut(id)
            .and_then(|filters| filters.iter().rev().find(|filter| filter.shows_value()))
            .map(|filter| filter.value.clone())
        {
            input.focus_handle(cx).focus(window, cx);
            // The tab's own focus, which closing the palette asked for, would
            // put the keyboard back on the grid on the next frame.
            if let Some(profile) = self.profile_mut() {
                profile.session.editor_needs_focus = false;
            }
        }
        cx.notify();
    }

    pub(crate) fn push_filter_row(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let conjunction = match self.object_body_mut(id) {
            Some(ObjectBody::Relation { next_join, .. }) => *next_join,
            _ => return,
        };
        // Raw, so what is typed first runs on Enter: a bar waiting on a column
        // ignores its value, and nothing on screen says why.
        let row = filter_row(
            self.engine(),
            id,
            FilterBar {
                conjunction,
                raw: true,
                ..FilterBar::default()
            },
            self.filter_completions(id),
            window,
            cx,
        );
        if let Some(filters) = self.filter_rows_mut(id) {
            filters.push(row);
        }
    }

    /// What a raw bar on object tab `id` of the active profile completes from.
    fn filter_completions(&self, id: u64) -> Option<Rc<dyn CompletionProvider>> {
        let session = &self.profile()?.session;
        let tab = session.objects.iter().find(|tab| tab.id == id)?;
        session.filter_completions(
            self.engine(),
            tab.database.as_deref(),
            &tab.schema,
            &tab.name,
        )
    }

    /// What `ValueCompletions` reads for the bar of object tab `id` whose
    /// value box is `input`: its operator, and its column's values. `None` on
    /// a raw bar, and until the structure loads.
    pub(crate) fn filter_choices(&self, id: u64, input: EntityId) -> Option<(Operator, &[String])> {
        let session = &self.profile()?.session;
        let tab = session.objects.iter().find(|tab| tab.id == id)?;
        let ObjectBody::Relation {
            structure: StructureState::Loaded(structure),
            filters,
            ..
        } = &tab.body
        else {
            return None;
        };
        let bar = filters
            .iter()
            .find(|bar| !bar.raw && bar.value.entity_id() == input)?;
        let name = bar.column.as_deref()?;
        let column = structure
            .columns
            .iter()
            .find(|column| column.name == name)?;
        Some((bar.operator, &column.choices))
    }

    pub(crate) fn active_object_id(&self) -> Option<u64> {
        match self.profile()?.session.active {
            Tab::Object(id) => Some(id),
            Tab::Query(_) => None,
        }
    }

    pub(crate) fn object_body_mut(&mut self, id: u64) -> Option<&mut ObjectBody> {
        let tab = self
            .profile_mut()?
            .session
            .objects
            .iter_mut()
            .find(|tab| tab.id == id)?;
        Some(&mut tab.body)
    }

    pub(crate) fn filter_rows_mut(&mut self, id: u64) -> Option<&mut Vec<FilterRow>> {
        match self.object_body_mut(id)? {
            ObjectBody::Relation { filters, .. } => Some(filters),
            ObjectBody::Routine(_)
            | ObjectBody::Structure { .. }
            | ObjectBody::Board(_)
            | ObjectBody::Diagram { .. }
            | ObjectBody::Users { .. } => None,
        }
    }

    pub(crate) fn filter_row_mut(&mut self, id: u64, row: usize) -> Option<&mut FilterRow> {
        self.filter_rows_mut(id)?.get_mut(row)
    }
}
