//! The larger editor for one text or JSON value, opened over a grid cell, a
//! row panel field or a field of the New row form.
//!
//! A dialog of its own rather than a taller cell: the table's keys reach the
//! grid from anything focused inside it, and line breaks and Enter need an
//! input that is not a cell's. It holds the text until Save hands it to the
//! place it came from, which stages it as if it had been typed there.

use gpui::{EntityInputHandler, Focusable, SharedString, relative};
use gpui_base::input::{Diagnostic, DiagnosticSeverity};
use gpui_component::{
    input::{self, Editor, EditorState, InputEvent, Position, TextareaState},
    table::TableState,
};

use super::*;
use crate::actions::EditText;
use crate::db::TextKind;
use crate::session::StaleResume;
use crate::ui::button_inked;

/// ponytail: the editor lays out and highlights its text on the main thread,
/// and the JSON is parsed again on every keystroke, so a larger value is not
/// opened. Move both to the background before raising it.
pub(crate) const MAX_BYTES: usize = 1 << 20;

/// Wrapping lays out the whole text whenever the width changes, not only the
/// lines in view, so a larger one scrolls sideways instead.
const WRAP_BYTES: usize = 64 << 10;

/// The value being edited and where it goes back to.
pub(crate) struct TextEditor {
    /// The tab it was opened on. It waits there while another is in front.
    pub(crate) tab: Tab,
    place: Place,
    column: SharedString,
    json: bool,
    pub(crate) editor: Entity<EditorState>,
    /// What saves as no change: what the cell holds, or the form's field held.
    seed: SharedString,
    pub(crate) problem: Option<Problem>,
}

#[derive(Clone)]
enum Place {
    Cell {
        grid: Entity<TableState<ResultGrid>>,
        cell: (usize, usize),
        /// [`ResultGrid::rows_id`] as it opened: later the same index can
        /// be another record.
        rows_id: u64,
        /// The row panel's field it was opened from, if it was.
        panel: Option<Entity<TextareaState>>,
        /// Typed in the input it was opened from and not staged. It moves here
        /// while the editor is open, or closing or leaving that input would
        /// stage it behind the editor, and back when the editor is closed.
        typed: SharedString,
    },
    Field {
        index: usize,
        input: Entity<TextareaState>,
    },
}

impl TextEditor {
    /// The grid and the `rows_id` unsaved text was typed for: a cell's, and
    /// not a New row field's, which no read of the rows takes anything from.
    pub(crate) fn unsaved_rows(&self, cx: &App) -> Option<(Entity<TableState<ResultGrid>>, u64)> {
        match &self.place {
            Place::Cell { grid, rows_id, .. } if self.is_unsaved(cx) => {
                Some((grid.clone(), *rows_id))
            }
            _ => None,
        }
    }

    /// Whether closing it would lose text, what the input it was opened from
    /// handed over included.
    pub(crate) fn is_unsaved(&self, cx: &App) -> bool {
        self.editor.read(cx).value() != self.seed
            || matches!(&self.place, Place::Cell { typed, .. } if *typed != self.seed)
    }
}

/// Why text is not JSON, and the character the parser stopped at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Problem {
    /// Counted from zero, the column in characters.
    line: u32,
    column: u32,
    reason: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::i18n::tf(
            "text_editor.line_column",
            &[
                ("line", &(self.line + 1)),
                ("column", &(self.column + 1)),
                ("reason", &self.reason),
            ],
        ))
    }
}

/// Checked without building the document, so nothing in it is limited or lost.
fn parse(text: &str) -> Result<(), serde_json::Error> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).map(|_| ())
}

/// `None` for blank text too: an emptied field is not a mistake to point at.
fn problem(text: &str) -> Option<Problem> {
    if text.trim().is_empty() {
        return None;
    }
    let error = parse(text).err()?;
    let line = error.line().saturating_sub(1);
    let row = text.split('\n').nth(line).unwrap_or_default();
    // The parser counts bytes, and past the end where the text stops early.
    let row = row.strip_suffix('\r').unwrap_or(row);
    let upto = row.floor_char_boundary(error.column().saturating_sub(1));
    let characters = row.chars().count();
    let column = row[..upto]
        .chars()
        .count()
        .min(characters.saturating_sub(1));
    let reason = error.to_string();
    Some(Problem {
        line: line as u32,
        column: column as u32,
        reason: reason
            .rsplit_once(" at line ")
            .map_or(reason.as_str(), |(reason, _)| reason)
            .to_string(),
    })
}

/// Whether `text` is a JSON object or array. A number or a word is valid JSON
/// too, and says nothing about what a text column holds.
fn is_document(text: &str) -> bool {
    text.trim_start().starts_with(['{', '[']) && parse(text).is_ok()
}

/// Valid JSON with its whitespace laid out again, and every other character
/// as it was: read into values and written back, a repeated key would go and a
/// long number change. `None` where that comes out larger than the editor opens.
fn format_json(text: &str) -> Option<String> {
    fn line(out: &mut String, depth: usize) {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    }
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut rest = text.trim_start();
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        match c {
            '"' => {
                let mut escaped = false;
                let end = rest[1..].find(|c| match (escaped, c) {
                    (true, _) => {
                        escaped = false;
                        false
                    }
                    (false, '\\') => {
                        escaped = true;
                        false
                    }
                    (false, c) => c == '"',
                });
                taken = end.map_or(rest.len(), |end| end + 2);
                out.push_str(&rest[..taken]);
            }
            '{' | '[' => {
                out.push(c);
                let inside = rest[1..].trim_start();
                if let Some(close) = inside.chars().next().filter(|c| matches!(c, '}' | ']')) {
                    out.push(close);
                    taken = rest.len() - inside.len() + 1;
                } else {
                    depth += 1;
                    line(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                line(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                line(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c => out.push(c),
        }
        if out.len() > MAX_BYTES {
            return None;
        }
        rest = rest[taken..].trim_start();
    }
    Some(out)
}

impl Workspace {
    /// Edit Text in Editor: on the field being typed in, else on the grid's
    /// active cell.
    pub(crate) fn edit_text(&mut self, _: &EditText, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_some() || self.dialog_in_front.get().is_some() || self.form.is_some() {
            return;
        }
        let Some(session) = self.profile().map(|profile| &profile.session) else {
            return;
        };
        let field = session
            .insert_form
            .as_ref()
            .filter(|form| form.tab == session.active)
            .and_then(|form| form.typing);
        if let Some(index) = field {
            self.edit_field_text(index, window, cx);
            return;
        }
        let typing = self.row_panel.typing;
        if let Some((row, col)) = self
            .row_panel
            .inputs
            .as_ref()
            .zip(typing)
            .map(|(inputs, col)| (inputs.row, col))
        {
            self.edit_cell_text((row, col), true, window, cx);
            return;
        }
        let cell = session
            .active_results()
            .filter(|results| results.focus_handle(cx).contains_focused(window, cx))
            .filter(|_| !session.shows_key_tree(session.active))
            .and_then(|results| results.read(cx).delegate().active());
        match cell {
            Some(cell) => self.edit_cell_text(cell, false, window, cx),
            None => cx.propagate(),
        }
    }

    /// Open the editor on a cell of the grid in front, from its own input or
    /// from the row panel's (`panel`), with what that holds so far.
    pub(crate) fn edit_cell_text(
        &mut self,
        cell: (usize, usize),
        panel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (row, col) = cell;
        let Some(profile) = self.profile() else {
            return;
        };
        let tab = profile.session.active;
        if !profile.session.may_stage_into(tab) {
            return;
        }
        let Some(grid) = profile.session.active_results().cloned() else {
            return;
        };
        if !grid.read(cx).delegate().editable(row, col) {
            // Which opens nothing here either, and says why.
            self.edit_cell(&EditCell, window, cx);
            return;
        }
        if !self.confirm_stale(StaleResume::Text { cell, panel }, cx) {
            return;
        }
        let field = panel
            .then(|| {
                let inputs = self.row_panel.inputs.as_ref()?;
                let inputs = inputs.name(&grid, row, cx).then_some(inputs)?;
                let field = inputs.fields.get(col)?.as_ref()?;
                let typed = field.input.read(cx).value();
                Some((field.input.clone(), typed, field.seed.clone()))
            })
            .flatten();
        let delegate = grid.read(cx).delegate();
        let (text, seed) = match &field {
            Some((_, typed, seed)) => (typed.clone(), seed.clone()),
            None => delegate.input_text(row, col, cx).unwrap_or_else(|| {
                let seed = SharedString::from(delegate.edit_seed(row, col).into_owned());
                (seed.clone(), seed)
            }),
        };
        let place = Place::Cell {
            grid: grid.clone(),
            cell,
            rows_id: delegate.rows_id(),
            panel: field.as_ref().map(|(input, ..)| input.clone()),
            typed: text.clone(),
        };
        let column = delegate.columns()[col].name.clone().into();
        let kind = delegate.text_kind(row, col);
        if self.open_text_editor(
            tab,
            place,
            column,
            kind,
            text.clone(),
            seed.clone(),
            window,
            cx,
        ) && text != seed
        {
            match field {
                Some((input, ..)) => {
                    input.update(cx, |input, cx| input.set_value(seed, window, cx))
                }
                None => grid.update(cx, |table, cx| {
                    table.delegate().refill_input(cell, seed, window, cx)
                }),
            }
        }
    }

    /// Open the editor on field `index` of the New row form.
    pub(crate) fn edit_field_text(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = self.engine();
        let Some(form) = self
            .profile()
            .and_then(|profile| profile.session.insert_form.as_ref())
        else {
            return;
        };
        let Some(field) = form.fields.get(index) else {
            return;
        };
        let text = field.input.read(cx).value();
        let (tab, column, kind) = (
            form.tab,
            field.column.clone().into(),
            field.text_kind(engine),
        );
        let place = Place::Field {
            index,
            input: field.input.clone(),
        };
        self.open_text_editor(tab, place, column, kind, text.clone(), text, window, cx);
    }

    /// `false` where the value is not one the editor takes, which is said.
    #[allow(clippy::too_many_arguments)]
    fn open_text_editor(
        &mut self,
        tab: Tab,
        place: Place,
        column: SharedString,
        kind: Option<TextKind>,
        text: SharedString,
        seed: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // A value of several lines is opened whatever its type: the cell's own
        // input cannot hold it.
        if kind.is_none() && !result_grid::spans_lines(&text) {
            self.note(
                crate::i18n::t("text_editor.takes_text_and_json_values").into(),
                cx,
            );
            return false;
        }
        if text.len() > MAX_BYTES {
            self.note(crate::i18n::t("text_editor.too_large_to_edit").into(), cx);
            return false;
        }
        // SQLite, MariaDB and SQL Server have text columns to keep JSON in and
        // report no type for it, so what the value is says it there.
        let json = kind == Some(TextKind::Json) || kind.is_some() && is_document(&text);
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(if json { "json" } else { "text" })
                .line_number(json)
                .folding(false)
                // Escape would close the editor over its search panel.
                .searchable(false)
                .soft_wrap(text.len() <= WRAP_BYTES);
            state.set_value(text, window, cx);
            state
        });
        cx.subscribe(&editor, |workspace, editor, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                workspace.check_text(&editor, cx);
            }
        })
        .detach();
        let Some(profile) = self.profile_mut() else {
            return false;
        };
        profile.session.close_text_editor(tab);
        profile.session.text_editors.push(TextEditor {
            tab,
            place,
            column,
            json,
            editor: editor.clone(),
            seed,
            problem: None,
        });
        self.check_text(&editor, cx);
        cx.notify();
        true
    }

    /// Mark where the JSON in the editor stops being JSON. Marked and not
    /// refused: the text is the value, and the server decides.
    fn check_text(&mut self, editor: &Entity<EditorState>, cx: &mut Context<Self>) {
        let Some(open) = self.profile_mut().and_then(|profile| {
            let mut open = profile.session.text_editors.iter_mut();
            open.find(|open| open.editor == *editor && open.json)
        }) else {
            return;
        };
        let found = problem(&editor.read(cx).value());
        editor.update(cx, |state, cx| {
            let text = state.text().clone();
            if let Some(marks) = state.diagnostics_mut() {
                marks.reset(&text);
                if let Some(found) = &found {
                    let at = |column| Position::new(found.line, column);
                    marks.push(
                        Diagnostic::new(
                            at(found.column)..at(found.column + 1),
                            found.reason.clone(),
                        )
                        .with_severity(DiagnosticSeverity::Error),
                    );
                }
            }
            cx.notify();
        });
        open.problem = found;
        cx.notify();
    }

    /// The editor, while the tab it was opened on is in front.
    pub(crate) fn text_editor_in_front(&self) -> Option<&TextEditor> {
        let session = &self.profile()?.session;
        session
            .text_editors
            .iter()
            .find(|open| open.tab == session.active)
    }

    /// Lay the JSON out over indented lines. Only when asked, and undone as
    /// typing is.
    pub(crate) fn format_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.text_editor_in_front() else {
            return;
        };
        let editor = open.editor.clone();
        let text = editor.read(cx).value();
        if !open.json || parse(&text).is_err() {
            return;
        }
        match format_json(&text) {
            Some(laid_out) if laid_out != *text => {
                editor.update(cx, |state, cx| state.replace_all(laid_out, window, cx));
                self.check_text(&editor, cx);
            }
            Some(_) => {}
            None => self.note(crate::i18n::t("text_editor.too_large_to_format").into(), cx),
        }
    }

    /// Hand the text to where it came from, which stages it, and close. It
    /// stays open where that is refused.
    pub(crate) fn save_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.text_editor_in_front() else {
            return;
        };
        let Place::Field { index, input } = open.place.clone() else {
            self.save_cell_text(cx);
            return;
        };
        let (text, seed) = (open.editor.read(cx).value(), open.seed.clone());
        if !self.still_has_field(index, &input) && text != seed {
            self.note(crate::i18n::t("text_editor.form_is_gone").into(), cx);
            return;
        }
        if text != seed {
            self.set_insert_input(index, text, window, cx);
            // Set from code, the input raises no change event to do this.
            self.touch_insert_field(index, window, cx);
        }
        self.leave_text_editor(input.focus_handle(cx), cx);
    }

    /// [`Self::save_text`] on a cell. Also what raising the mode carries on
    /// with, where the save asked for it.
    pub(super) fn save_cell_text(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.text_editor_in_front() else {
            return;
        };
        let Place::Cell {
            grid,
            cell: (row, col),
            rows_id,
            panel,
            ..
        } = open.place.clone()
        else {
            return;
        };
        let (text, seed) = (open.editor.read(cx).value(), open.seed.clone());
        if !self.still_holds(&grid, rows_id, cx) {
            self.note(crate::i18n::t("text_editor.row_was_read_again").into(), cx);
            return;
        }
        if text == seed {
            if panel.is_none() {
                grid.update(cx, |table, cx| {
                    table.delegate_mut().cancel_edit();
                    cx.notify();
                });
            }
        } else if !self.stage_cell(row, col, NewValue::Value(text), cx) {
            if let Some(profile) = self.profile_mut()
                && let Some(pending) = &mut profile.session.pending_run
            {
                pending.save_text = true;
            }
            return;
        }
        let back = match panel {
            Some(panel) => self
                .panel_input((row, col), rows_id, &panel, cx)
                .focus_handle(cx),
            None => grid.focus_handle(cx),
        };
        self.leave_text_editor(back, cx);
    }

    /// Whether `grid` is in front and still holds the rows `rows_id` named.
    fn still_holds(&self, grid: &Entity<TableState<ResultGrid>>, rows_id: u64, cx: &App) -> bool {
        self.profile()
            .and_then(|profile| profile.session.active_results())
            == Some(grid)
            && grid.read(cx).delegate().rows_id() == rows_id
    }

    /// Whether the New row form still has `input` as its field `index`.
    fn still_has_field(&self, index: usize, input: &Entity<TextareaState>) -> bool {
        self.profile()
            .and_then(|profile| profile.session.insert_form.as_ref()?.fields.get(index))
            .is_some_and(|field| field.input == *input)
    }

    /// Close an editor nothing was typed in once its row was read again or
    /// moved, or its form is gone: what is typed after that could not be saved.
    pub(super) fn drop_outdated_text_editor(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.text_editor_in_front() else {
            return;
        };
        let (still_there, place) = match &open.place {
            Place::Cell { grid, rows_id, .. } => {
                (self.still_holds(grid, *rows_id, cx), grid.focus_handle(cx))
            }
            Place::Field { index, input } => {
                (self.still_has_field(*index, input), input.focus_handle(cx))
            }
        };
        if still_there || open.is_unsaved(cx) {
            return;
        }
        let back = self
            .profile()
            .and_then(|profile| profile.session.active_results())
            .map_or(place, |grid| grid.focus_handle(cx));
        self.leave_text_editor(back, cx);
    }

    /// Close without saving, back to the input it was opened from as that was.
    /// `false` where no editor is in front.
    pub(crate) fn close_text_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(open) = self.text_editor_in_front() else {
            return false;
        };
        let seed = open.seed.clone();
        let back = match open.place.clone() {
            Place::Field { input, .. } => input.focus_handle(cx),
            Place::Cell {
                grid,
                cell,
                rows_id,
                panel,
                typed,
            } => {
                // Only what was typed: the rest the input holds already.
                let typed = (typed != seed).then_some(typed);
                if let Some(panel) = panel {
                    let input = self.panel_input(cell, rows_id, &panel, cx);
                    if let Some(typed) = typed {
                        input.update(cx, |input, cx| input.set_value(typed, window, cx));
                    }
                    input.focus_handle(cx)
                } else {
                    if let Some(typed) = typed
                        && grid.read(cx).delegate().rows_id() == rows_id
                    {
                        grid.update(cx, |table, cx| {
                            table.delegate().refill_input(cell, typed, window, cx)
                        });
                    }
                    let input = grid.read(cx).delegate().input_focus(cx);
                    input.unwrap_or_else(|| grid.focus_handle(cx))
                }
            }
        };
        self.leave_text_editor(back, cx);
        true
    }

    /// The row panel's field to go back to: the panel builds its inputs again
    /// as its tab comes back to the front.
    fn panel_input(
        &self,
        cell: (usize, usize),
        rows_id: u64,
        panel: &Entity<TextareaState>,
        cx: &App,
    ) -> Entity<TextareaState> {
        self.profile()
            .and_then(|profile| profile.session.active_results())
            .filter(|grid| grid.read(cx).delegate().rows_id() == rows_id)
            .and_then(|_| self.row_input(cell, cx))
            .unwrap_or_else(|| panel.clone())
    }

    fn leave_text_editor(&mut self, back: gpui::FocusHandle, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            let tab = profile.session.active;
            profile.session.close_text_editor(tab);
        }
        // Where the dialog layer puts the keyboard as the last dialog goes.
        self.focus_before_dialog.replace(Some(back));
        cx.notify();
    }

    pub(crate) fn render_text_editor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.text_editor_in_front()?;
        let t = popup_theme(cx);
        let hint = crate::ui::chord_hint("run_query", &self.settings.custom_keybindings);
        let formats = open.json && {
            let text = open.editor.read(cx).text();
            open.problem.is_none() && text.len() > 0
        };
        let action = |id: &'static str, label: &'static str, tone| {
            button(id, label, tone, Control::Standard, t).debug_selector(move || id.into())
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                // Save's chord is Run Query's. The rest of the covered tab's
                // actions are off while this is in front (`tab_exposed`).
                .on_action(cx.listener(|workspace, _: &RunQuery, window, cx| {
                    workspace.save_text(window, cx)
                }))
                .on_action(cx.listener(|workspace, _: &FormatQuery, window, cx| {
                    workspace.format_text(window, cx)
                }))
                .child(
                    dialog(t)
                        .debug_selector(|| "text-editor".into())
                        .w(px(layout::TEXT_EDITOR_WIDTH))
                        .h(px(layout::TEXT_EDITOR_HEIGHT))
                        .max_w(relative(0.95))
                        .max_h(relative(0.92))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text_muted)
                                .child(open.column.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .rounded(px(layout::RADIUS_CONTROL))
                                .border_1()
                                .border_color(t.border)
                                .font_family(fonts(cx).editor.clone())
                                // Handed up at either end of the text, where
                                // they would step to the dialog's buttons.
                                .on_action(|_: &input::MoveLeft, _, cx| cx.stop_propagation())
                                .on_action(|_: &input::MoveRight, _, cx| cx.stop_propagation())
                                // The editor carries a line's indent over to
                                // the next, which in plain text would store
                                // spaces nobody typed.
                                .when(!open.json, |area| {
                                    let editor = open.editor.clone();
                                    area.capture_action(move |_: &input::Enter, window, cx| {
                                        cx.stop_propagation();
                                        editor.update(cx, |state, cx| {
                                            state.replace_text_in_range(None, "\n", window, cx)
                                        });
                                    })
                                })
                                .child(
                                    Editor::new(&open.editor)
                                        .h_full()
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .context_menu(|menu, _, cx| {
                                            menu.menu(
                                                crate::i18n::t("views.cut"),
                                                Box::new(input::Cut),
                                            )
                                            .menu(
                                                crate::i18n::t("result_grid.copy"),
                                                Box::new(input::Copy),
                                            )
                                            .menu_with_disabled(
                                                crate::i18n::t("views.paste"),
                                                cx.read_from_clipboard().is_none(),
                                                Box::new(input::Paste),
                                            )
                                            .separator()
                                            .menu(
                                                crate::i18n::t("views.select_all"),
                                                Box::new(input::SelectAll),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .text_color(t.danger)
                                        .children(open.problem.as_ref().map(|problem| {
                                            div()
                                                .debug_selector(|| "text-editor-problem".into())
                                                .child(problem.to_string())
                                        })),
                                )
                                .when(open.json, |row| {
                                    row.child(
                                        button_inked(
                                            "text-editor-format",
                                            crate::i18n::t("text_editor.format"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            if formats {
                                                Tone::Quiet.ink(t)
                                            } else {
                                                t.text_faint
                                            },
                                        )
                                        .debug_selector(|| "text-editor-format".into())
                                        .disabled(!formats)
                                        .on_click(
                                            cx.listener(|workspace, _, window, cx| {
                                                workspace.format_text(window, cx)
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    action(
                                        "text-editor-cancel",
                                        crate::i18n::t("menu.cancel"),
                                        Tone::Quiet,
                                    )
                                    .on_click(cx.listener(
                                        |workspace, _, window, cx| {
                                            workspace.close_text_editor(window, cx);
                                        },
                                    )),
                                )
                                .child(
                                    action(
                                        "text-editor-save",
                                        crate::i18n::t("menu.save"),
                                        Tone::Primary,
                                    )
                                    .when(!hint.is_empty(), |save| save.tooltip(hint))
                                    .on_click(cx.listener(
                                        |workspace, _, window, cx| workspace.save_text(window, cx),
                                    )),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Option<(u32, u32)> {
        problem(text).map(|found| (found.line, found.column))
    }

    #[test]
    fn invalid_json_is_marked_at_the_character_it_stops_at() {
        assert_eq!(at("{\"a\": 1}"), None);
        assert_eq!(at(" 12.50 "), None, "any value, not only a document");
        assert_eq!(at(""), None);
        assert_eq!(at(" \n"), None);
        assert_eq!(at("{\"a\": x}"), Some((0, 6)));
        assert_eq!(at("{\r\n  \"a\": x\r\n}"), Some((1, 7)));
        assert_eq!(at("{\"é🌍\": x}"), Some((0, 7)), "in characters");
        // Cut short, it is the last character there is.
        assert_eq!(at("{\"a\": 1"), Some((0, 6)));
        assert_eq!(at("[1] 2"), Some((0, 4)));
        assert_eq!(
            problem("[1,]").unwrap().to_string(),
            "Line 1, column 4: expected value"
        );
    }

    #[test]
    fn only_an_object_or_an_array_is_read_as_json_in_a_text_column() {
        assert!(is_document(" {\"a\": 1}"));
        assert!(is_document("[]"));
        for text in ["", "12", "true", "\"a\"", "{a}", "[note] call back"] {
            assert!(!is_document(text), "{text}");
        }
    }

    /// Whatever a JSON reader would lose on the way is what formatting keeps.
    #[test]
    fn formatting_changes_whitespace_and_nothing_else() {
        let text = "{\"n\":123456789012345678901234567890.50,\"n\" : 1e5,\r\n\"s\":\"a, {b}: \\\" \\\\\",\"e\":[ ],\"o\":{\n},\"l\":[true,[null]],\"é\":\"\\u00e9\"}";
        let laid_out = format_json(text).unwrap();
        assert_eq!(
            laid_out,
            "{\n  \"n\": 123456789012345678901234567890.50,\n  \"n\": 1e5,\n  \"s\": \"a, {b}: \\\" \\\\\",\n  \"e\": [],\n  \"o\": {},\n  \"l\": [\n    true,\n    [\n      null\n    ]\n  ],\n  \"é\": \"\\u00e9\"\n}"
        );
        assert_eq!(format_json(&laid_out).unwrap(), laid_out);
        assert_eq!(format_json(" 1.50 ").unwrap(), "1.50");
    }

    #[test]
    fn nesting_that_indents_past_the_editors_limit_is_not_formatted() {
        let deep = "[".repeat(5_000) + &"]".repeat(5_000);
        assert!(is_document(&deep));
        assert_eq!(format_json(&deep), None);
    }
}
