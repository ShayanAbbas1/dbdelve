//! The main pane: what the tab in front is showing.
//!
//! Every function here was a `Workspace` associated function that never touched
//! `self` — a pure function of the profile it draws and the theme it reads. They
//! moved out whole; nothing changed but the indentation.
//!
//! `render_main_content` is the only way in. Everything else is a part of the
//! surface it assembles, which is why the rest of the module is private.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use gpui::{
    Animation, AnimationExt, AnyElement, App, AppContext, ClickEvent, ClipboardItem, Context, Div,
    Entity, FocusHandle, Focusable, FontWeight, HighlightStyle, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement,
    RenderOnce, SharedString, Stateful, StatefulInteractiveElement, Styled, StyledText, Task,
    Window, div, prelude::FluentBuilder, px,
};
use gpui_base::{
    SelectableText,
    actions::{
        SelectDown, SelectNextColumn, SelectPageDown, SelectPageUp, SelectPrevColumn, SelectUp,
    },
};
use gpui_component::{
    ActiveTheme, Disableable, ElementExt, FocusableExt, RopeExt, Sizable, ThemeStyled,
    button::Button,
    highlighter::{HighlightTheme, SyntaxHighlighter},
    input::{
        self, Editor, EditorMode, EditorState, Input, InputModeKind, InputState, Rope, Textarea,
        TextareaState,
    },
    menu::{DropdownMenu, PopupMenuItem},
    resizable::{ResizableState, h_resizable, resizable_panel, v_resizable},
    scroll::Scrollbar,
    table::{DataTable, TableDelegate, TableState},
    tooltip::Tooltip,
};

use crate::{
    InsertForm, TabKey, Workspace,
    actions::{
        AcceptCompletion, AddFilter, CancelQuery, ColumnPickerNext, ColumnPickerPrev,
        CommitTransaction, CopyCell, CopySelection, CustomRowLimit, ExplainQuery, FormatQuery,
        HidePane, ImportRows, ImportRowsFromClipboard, LimitTarget, NewQuery, NewRow, NextPage,
        PreviousPage, QueryChoice, QueryMenu, RemoveFilter, RollbackTransaction, RunQuery,
        SaveQuery, SetDefaultRowLimit, SetEditMode, SetFilterColumn, SetFilterOperator,
        SetFilterRaw, SetRowLimit, SplitDown, SplitLeft, SplitRight, SplitUp, ToggleAutoCommit,
        ToggleComment, ToggleFilterJoin, ToggleNextJoin, ToggleResults, ToggleRowPanel,
        ToggleSplit,
    },
    db,
    db::{Engine, ExplainMode, RoutineKind, Target},
    explain::{
        self, LabelPart,
        analysis::{Basis, Direction, Misestimate, Tier, percent_text},
    },
    explorer::ROW_LIMITS,
    filter::{Conjunction, FilterRow, Operator},
    icons::{icon, saved_query_icon},
    map_view::MapView,
    palette::Command,
    result_grid,
    result_grid::{NewValue, ResultGrid},
    scroller::{SmoothScrollable, in_view, scroll_to, smooth_for, smooth_scoped},
    selectable::SelectableStyledText,
    session::{
        Conflict, EditMode, Explained, FileBinding, ObjectBody, ObjectTab, OpenRoutine, Profile,
        ProfileState, QueryState, QueryTab, ResultView, Said, Session, StructureState, Tab,
        insert_left_out, query_label, result_pane_is_expanded,
    },
    sidebar::ViewMode,
    sql::Mode,
    structure_grid::{Section, StructureGrid},
    tab_drag::{DragTab, TabStrip},
    theme::{ConnectionColor, Theme, fonts, layout, theme},
    ui::{
        Code, Control, Tone, button, choice_button, chord_for, chord_hint, code_highlights,
        compact_count, group_thousands, highlighted, icon_button, icon_label_button, keycap_text,
        keycaps, kind_color, object_icon, reconnect_button, row_icon, rows_label, section_label,
    },
    workspace::{DdlText, error_in_buffer},
};

/// What the row panel needs that is not part of any one tab: whether it is
/// on screen right now, and what was just copied. The fold and the split's
/// width live on the tab instead (`QueryTab`/`ObjectBody::Relation`), in
/// memory only, so a panel folded or resized away in one tab does not touch
/// another -- and neither survives a restart.
pub struct RowPanel {
    /// Whether the last frame drew the panel, folded or not. Cleared at the
    /// top of every frame and set only where the panel is built, so the toggle
    /// can ignore a fold aimed at a panel that is not there to take it.
    pub on_screen: std::cell::Cell<bool>,
    pub(crate) reveal: RowReveal,
    /// The (row, column) whose value was just copied, so its button can show
    /// a tick until the timer in `copy_row_field` clears it.
    pub copied: Option<(usize, usize)>,
    /// Narrows the fields to those whose column name or value contains it.
    /// One field for the window, showing the filter of the tab in front
    /// (`row_panel_filter`), so one tab's filter never hides another's
    /// columns. Kept across rows: a column found by name stays found while the
    /// selection moves; one found by value comes and goes with the rows that
    /// hold it.
    pub search: Entity<InputState>,
    /// Whether the last frame drew `search`, and with it Edit mode's inputs,
    /// cleared and set as `on_screen` is. A field unmounted while focused
    /// keeps the window's focus, and with it every keybinding; render hands
    /// focus back when this comes up false.
    pub searched: std::cell::Cell<bool>,
    /// Edit mode's inputs for the selected row, built before the frame by
    /// `sync_row_panel_inputs`, which has the window an input needs.
    pub inputs: Option<RowInputs>,
    /// Put the keyboard in an input once Edit mode has built them, so turning
    /// it on from the keyboard leaves the hands there.
    pub focus_input: bool,
    /// The column whose input has the keyboard, kept through the filter so a
    /// value typed out of the filter's reach does not take the focused input
    /// off screen with it.
    pub typing: Option<usize>,
    /// The tab and grid cell the panel last followed, so it scrolls at most
    /// once per click or arrow key and then leaves the panel to the wheel. It
    /// stays put on a move to another row once the user has scrolled the
    /// cell's field away. Cleared whenever the panel is folded or off screen,
    /// so reopening it scrolls again.
    pub revealed: std::cell::RefCell<Option<(String, usize, usize)>>,
    /// Where the last frame drew that cell's field among the panel's, `None`
    /// if the filter left it out. The filter matches values, so the next row
    /// may have it elsewhere.
    pub revealed_at: std::cell::Cell<Option<usize>>,
    /// The maps of the selected row's spatial fields, built before the frame
    /// by `sync_row_panel_maps`.
    pub maps: Option<RowMaps>,
}

/// Only the active grid may continue a transition. Keep an index for exit,
/// never a copy of the row or a reference to the old result.
#[derive(Default)]
pub(crate) struct RowReveal {
    available: Rc<Cell<gpui::Pixels>>,
    previous: Cell<Option<RowFrame>>,
    current: Cell<Option<RowFrame>>,
}

#[derive(Clone, Copy)]
struct RowFrame {
    rows: u64,
    row: Option<usize>,
    target: f32,
    slide: Option<crate::workspace::panel_slide::PanelSlide>,
}

impl RowReveal {
    pub(crate) fn begin_frame(&self) {
        self.previous.set(self.current.take());
    }

    fn sample(
        &self,
        table: &TableState<ResultGrid>,
        folded: bool,
        width: gpui::Pixels,
        editing: bool,
        window: &Window,
        cx: &App,
    ) -> (Option<usize>, Option<f32>, f32) {
        use crate::workspace::panel_slide::PanelSlide;
        let grid = table.delegate();
        let rows = grid.rows_id();
        let selected = grid.selected_row();
        let target = match selected {
            None => 0.,
            Some(_) if folded => (folded_width() / width).min(1.),
            Some(_) => 1.,
        };
        let now = cx.background_executor().now();
        let prior = self.previous.get().filter(|frame| frame.rows == rows);
        // A field opened by keyboard must be visible before it takes focus
        // and anchors its menu. Do not clip a newly focused editor.
        let slide = prior
            .filter(|_| cx.animations_enabled() && !(editing && target == 1.))
            .and_then(|frame| {
                if frame.target == target {
                    return frame.slide;
                }
                let from = frame
                    .slide
                    .and_then(|s| s.sample(now))
                    .unwrap_or(frame.target);
                Some(PanelSlide::between(from, target, now))
            });
        let fraction = slide.and_then(|s| s.sample(now));
        let row = if fraction.is_some() {
            window.request_animation_frame();
            selected.or_else(|| prior?.row)
        } else {
            selected
        };
        self.current.set(Some(RowFrame {
            rows,
            row,
            target,
            slide: fraction.and(slide),
        }));
        // Include the handoff frame and instant changes. With motion off
        // there may be no subsequent redraw to correct a hidden cell.
        let mut opacity = 1.;
        if fraction.is_some()
            || prior.is_some_and(|frame| frame.slide.is_some() || frame.target != target)
        {
            let shown = width * fraction.unwrap_or(target);
            let full = self.available.get() - Scrollbar::width();
            let slack = full - px(grid.content_width());
            grid.follow_panel(table, full - shown, (shown - slack).max(px(0.)));
            // Fade only a bar that appears because of this reveal. An
            // already scrollable result keeps its thumb throughout.
            // If even the folded strip needs it, finish fading by that stop.
            let end = if slack < folded_width() {
                folded_width()
            } else {
                width
            };
            if slack >= px(0.) && slack < end {
                opacity = ((shown - slack) / (end - slack)).clamp(0., 1.);
            }
        }
        (row, fraction, opacity)
    }
}

fn folded_width() -> gpui::Pixels {
    px(Control::Compact.height() + 2. * layout::SPACE_XS + 1.)
}

/// One map per spatial field of the selected row, drawn from the grid's whole
/// cell rather than the inspector's clipped copy of it.
pub struct RowMaps {
    pub grid: Entity<TableState<ResultGrid>>,
    pub row: usize,
    /// The grid's `fetched_revision` when these were drawn: an applied edit,
    /// or a value rendered after it arrived, changes a cell in place.
    pub revision: (u64, u64),
    /// One slot per column, empty where the field is not spatial or its text
    /// does not draw.
    pub views: Vec<Option<Entity<MapView>>>,
}

impl RowMaps {
    /// Whether these are still the maps of `row` of `results` as it holds its
    /// cells now.
    pub fn of(&self, results: &Entity<TableState<ResultGrid>>, row: usize, cx: &gpui::App) -> bool {
        self.grid == *results
            && self.row == row
            && self.revision == results.read(cx).delegate().fetched_revision()
    }
}

/// One row's inputs, rebuilt whenever the grid or the row they were made for
/// is no longer the one selected.
pub struct RowInputs {
    pub grid: Entity<TableState<ResultGrid>>,
    /// Whose grid `grid` is. A blur from switching tabs or profiles commits
    /// after the switch, when the one in front is no longer the owner.
    pub profile: String,
    pub tab: Tab,
    pub row: usize,
    /// The grid's `rows_id` when these were built: a refresh or a sort puts
    /// another record at `row`, and text typed against the old one must not
    /// land on it.
    pub rows: u64,
    /// One slot per column, empty where the cell cannot be edited.
    pub fields: Vec<Option<RowInput>>,
}

impl RowInputs {
    /// Whether these are still the inputs for `row` of `results` as it holds
    /// its rows now.
    pub fn name(
        &self,
        results: &Entity<TableState<ResultGrid>>,
        row: usize,
        cx: &gpui::App,
    ) -> bool {
        self.grid == *results
            && self.row == row
            && self.rows == results.read(cx).delegate().rows_id()
    }
}

pub struct RowInput {
    pub input: Entity<TextareaState>,
    /// What the input was last filled with, so only text the user changed is
    /// staged, and a cell changed elsewhere refills an input nobody is typing
    /// in.
    pub seed: SharedString,
    /// [`ResultGrid::binary_seed_key`] as `seed` was made: a binary cell's
    /// seed is decoded again only when it changes, and a draft typed in one
    /// form is never read in another.
    pub binary: Option<(Option<result_grid::BinaryForm>, Option<NewValue>, u64)>,
    /// The values offered under the input, where the column has any, from
    /// when the field is first entered.
    pub choices: Option<crate::choices::Choices>,
    /// The calendar and time field under it, where the column holds dates or
    /// times, from then too.
    pub date_card: Option<Entity<crate::date_card::DateCard>>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_main_content(
    profile: &Profile,
    profiles: &[Profile],
    live_available: bool,
    split: Option<&crate::session::TabSplit>,
    active_pane: usize,
    mode: ViewMode,
    color_titlebar: bool,
    editor_font_size: f32,
    zoom: (u32, u32, u32),
    row_panel: &RowPanel,
    plan_copied: bool,
    strip: &TabStrip,
    custom_limit: Option<&(LimitTarget, Entity<InputState>)>,
    keybindings: &HashMap<String, String>,
    bottom_corners: gpui::Corners<gpui::Pixels>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let session = &profile.session;
    let mut surface = |profile: &Profile,
                       tab: Tab,
                       group: Option<&crate::session::Pane>,
                       cx: &mut Context<Workspace>| {
        let pane = group.map_or(0, |p| p.id);
        // Only the focused tab owns the shared inspector inputs and
        // commands. Its neighbour can still paint its own buffer and rows.
        let session = &profile.session;
        let row_panel = (pane == active_pane).then_some(row_panel);
        let mirrored = split.is_some_and(|tree| {
            tree.find(&|p| {
                p.id != pane && p.selected.profile == profile.id && p.selected.tab == tab
            })
            .is_some()
        });
        let object = match tab {
            Tab::Object(id) => session.objects.iter().find(|object| object.id == id),
            Tab::Query(_) => None,
        };
        match object {
            Some(tab) => render_object(
                tab,
                group,
                mirrored,
                live_available && pane == active_pane,
                custom_limit,
                profile,
                // A diagram reads the connection's own database, so a tab of
                // another one offers none.
                profile.draws_diagrams() && tab.database.is_none(),
                matches!(profile.state, ProfileState::Failed(_)),
                row_panel,
                profile
                    .session
                    .insert_form
                    .as_ref()
                    .filter(|form| form.tab == Tab::Object(tab.id)),
                (tab.takes_imports(profile.config.target()) && profile.mode >= Mode::ReadWrite)
                    .then(|| chord_hint("import_rows_from_clipboard", keybindings)),
                bottom_corners,
                window,
                cx,
            ),
            None => render_query_surface(
                profile,
                group,
                mirrored,
                split.is_some(),
                match tab {
                    Tab::Query(id) => session.query_tab(id),
                    Tab::Object(_) => None,
                },
                editor_font_size,
                row_panel,
                plan_copied,
                custom_limit,
                keybindings,
                bottom_corners,
                window,
                cx,
            ),
        }
    };
    let body = if let Some(split) = split {
        let t = *theme(cx);
        let mut pane = |group: &crate::session::Pane| {
            let Some(profile) = profiles.iter().find(|p| p.id == group.selected.profile) else {
                return div().into_any_element();
            };
            let session = &profile.session;
            let tab = group.selected.tab;
            let id = group.id;
            let active = id == active_pane;
            let query = match tab {
                Tab::Query(id) => session.query_tab(id),
                Tab::Object(_) => None,
            };
            let header = render_tab_strip(
                profile,
                Some(group),
                active,
                profiles,
                mode,
                color_titlebar,
                zoom,
                strip,
                keybindings,
                cx,
            );
            let tools = query.map(|query| {
                control_row()
                    .justify_end()
                    .border_b_1()
                    .border_color(t.border)
                    .child(query_actions(
                        query,
                        profile.config.engine(),
                        custom_limit,
                        true,
                        cx,
                    ))
            });
            let body = surface(profile, tab, Some(group), cx);
            let body = if !active && query.is_none() {
                inactive_preview(body, id, cx)
            } else {
                body
            };
            let bounds = group.bounds.clone();
            let content = div()
                .on_prepaint(move |area, _, _| bounds.set(area))
                .id(SharedString::from(format!("pane-{}-{id}", profile.id)))
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .child(header)
                .children(tools)
                .child(div().flex_1().min_h_0().child(body))
                // The editor must receive the original press to place its
                // caret. Activate before dispatch, unless a Row save holds us.
                .when(!active, |pane| {
                    pane.track_focus(&group.focus)
                        .debug_selector(|| "focus-other-pane".into())
                        .capture_any_mouse_down(cx.listener(move |workspace, _, window, cx| {
                            workspace.focus_pane(id, window, cx);
                            if workspace.active_pane != id {
                                cx.stop_propagation();
                            }
                        }))
                });
            content
                .children(pane_target(true, id, tab, strip, cx))
                .into_any_element()
        };
        let (layout, width, height) = render_split(split, &mut pane);
        // Keep Run reachable even when the layout outgrows the window.
        div()
            .id("workspace-panes")
            .track_scroll(&strip.panes)
            .size_full()
            .overflow_scroll()
            .child(
                div()
                    .size_full()
                    .min_w(px(width))
                    .min_h(px(height))
                    .child(layout),
            )
            .into_any_element()
    } else {
        div()
            .relative()
            .size_full()
            .child(surface(profile, session.active, None, cx))
            .children(pane_target(false, 0, session.active, strip, cx))
            .into_any_element()
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        // Chrome, so the strip reads as the frame the surfaces sit in --
        // and chrome is the frost, which is already painted beneath it.
        .children(split.is_none().then(|| {
            render_tab_strip(
                profile,
                None,
                true,
                profiles,
                mode,
                color_titlebar,
                zoom,
                strip,
                keybindings,
                cx,
            )
        }))
        .child(div().flex_1().min_h_0().child(body))
        .into_any_element()
}

/// Only mounted while a tab is in hand. Cover grids as well as editors so
/// their own hitboxes cannot swallow the drop. Paint and drop use the same
/// measured bounds, including after resizing a nested group.
fn pane_target(
    split: bool,
    id: usize,
    tab: Tab,
    strip: &TabStrip,
    cx: &mut Context<Workspace>,
) -> Option<impl IntoElement + use<>> {
    let (_, label) = strip.source.as_ref()?;
    if !cx.has_active_drag() || label.upgrade().is_none() {
        return None;
    }
    let bounds = Rc::new(Cell::new(gpui::Bounds::default()));
    let measured = bounds.clone();
    let accent = theme(cx).accent;
    Some(
        div()
            .absolute()
            .inset_0()
            .when(split, |el| el.top(px(layout::chrome(layout::TAB_HEIGHT))))
            .occlude()
            .debug_selector(move || format!("pane-target-{tab:?}"))
            .child(
                gpui::canvas(
                    move |area, _, _| measured.set(area),
                    move |area, _, window, _| {
                        let pointer = window.mouse_position();
                        if area.contains(&pointer) {
                            let (_, preview) = crate::tab_drag::landing(area, pointer);
                            window.paint_quad(
                                gpui::fill(preview.inset(px(2.)), Hsla::from(accent.alpha(0.18)))
                                    .corner_radii(px(layout::RADIUS_CONTROL))
                                    .border_widths(px(1.))
                                    .border_color(accent.alpha(0.75)),
                            );
                        }
                    },
                )
                .size_full(),
            )
            .on_drop(cx.listener(move |w, drag: &DragTab, window, cx| {
                let (side, _) = crate::tab_drag::landing(bounds.get(), window.mouse_position());
                w.drop_pane(drag, id, side, None, window, cx);
            })),
    )
}

/// A divider must leave room for every pane below it on its own axis.
fn render_split(
    node: &crate::session::TabSplit,
    pane: &mut impl FnMut(&crate::session::Pane) -> AnyElement,
) -> (AnyElement, f32, f32) {
    use crate::session::TabSplit;
    match node {
        TabSplit::Pane(group) => (
            pane(group),
            180.,
            layout::EDITOR_MIN_HEIGHT
                + layout::RESULTS_MIN_HEIGHT
                + 2. * layout::chrome(layout::TAB_HEIGHT),
        ),
        TabSplit::Pair {
            axis,
            size,
            children,
        } => {
            let (a, aw, ah) = render_split(&children[0], pane);
            let (b, bw, bh) = render_split(&children[1], pane);
            let id = SharedString::from(format!("divider-{:?}", size.entity_id()));
            let (group, first, second, width, height) = match axis {
                gpui::Axis::Horizontal => (h_resizable(id), aw, bw, aw + bw, ah.max(bh)),
                gpui::Axis::Vertical => (v_resizable(id), ah, bh, aw.max(bw), ah + bh),
            };
            let element = group
                .with_state(size)
                .child(
                    resizable_panel()
                        .size_range(px(first)..gpui::Pixels::MAX)
                        .child(a),
                )
                .child(
                    resizable_panel()
                        .size_range(px(second)..gpui::Pixels::MAX)
                        .child(b),
                )
                .into_any_element();
            (element, width, height)
        }
    }
}

fn scratch_label(position: usize) -> String {
    match position {
        0 => crate::i18n::t("menu.new_query").to_string(),
        _ => crate::i18n::tf("views.new_query", &[("position_1", &(position + 1))]),
    }
}

/// Scrolling follows the pointer without taking focus. Grids can have a live
/// edit under the pointer, so the first press only selects the pane.
fn inactive_preview(body: AnyElement, pane: usize, cx: &mut Context<Workspace>) -> AnyElement {
    div()
        .relative()
        .size_full()
        .child(body)
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .block_mouse_except_scroll()
                .debug_selector(|| "split-preview".into())
                .cursor_pointer()
                // The overlay hides the parent hitbox from press capture too.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |workspace, _, window, cx| {
                        workspace.focus_pane(pane, window, cx);
                        cx.stop_propagation();
                    }),
                ),
        )
        .into_any_element()
}

fn object_glyph(object: &ObjectTab) -> &'static str {
    match object.body {
        ObjectBody::Structure { .. } => icon::STRUCTURE,
        ObjectBody::Board(_) => icon::CHART,
        ObjectBody::Diagram { .. } => icon::DIAGRAM,
        ObjectBody::Users { .. } => icon::USERS,
        _ => object.kind.map_or(icon::TABLE, object_icon),
    }
}

fn pane_label(profile: &Profile, tab: Tab) -> (&'static str, String) {
    let session = &profile.session;
    let (glyph, mut label) = match tab {
        Tab::Object(id) => session
            .objects
            .iter()
            .find(|object| object.id == id)
            .map(|object| (object_glyph(object), object.label().to_owned())),
        Tab::Query(id) => session.query_tab(id).map(|query| match &query.file {
            Some(file) => (
                saved_query_icon(profile.config.engine().syntax()),
                crate::explorer::file_label(
                    &file.path,
                    session
                        .queries
                        .iter()
                        .filter_map(|q| q.file.as_ref())
                        .map(|file| file.path.as_path()),
                ),
            ),
            None => (
                icon::SCRATCH_QUERY,
                scratch_label(
                    session
                        .queries
                        .iter()
                        .take_while(|q| q.id != id)
                        .filter(|q| q.file.is_none())
                        .count(),
                ),
            ),
        }),
    }
    .unwrap_or_default();
    if let Some(context) = chip_context(profile, tab, false) {
        label.push_str(" · ");
        label.push_str(&context);
    }
    (glyph, label)
}

fn completion_target(editor: &Entity<EditorState>) -> Div {
    let editor = editor.clone();
    div().on_action(move |_: &AcceptCompletion, window, cx| {
        // Use the focused surface's editor, not the tab's runnable query buffer.
        let accepted = editor.update(cx, |editor, cx| {
            EditorMode::handle_context_menu_action(
                editor,
                Box::new(input::Enter {
                    secondary: false,
                    shift: false,
                }),
                window,
                cx,
            )
        });
        if accepted {
            // The menu propagates its synthetic Enter, but the original
            // keystroke must not also reach the editor after acceptance.
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    })
}

/// The editor over the rows it produces. Every runnable surface is this:
/// the query buffer and an opened relation differ in where their SQL came
/// from, not in what they are. With no `bottom` -- results the user hid --
/// the editor and its toolbar take the whole height.
#[allow(clippy::too_many_arguments)]
fn render_editor_surface(
    split: gpui::ElementId,
    editor: &Entity<EditorState>,
    live: Option<Entity<EditorState>>,
    font_size: f32,
    query: &QueryState,
    banner: Option<AnyElement>,
    toolbar: AnyElement,
    bottom: Option<AnyElement>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let code = fonts(cx).editor.clone();

    // The editor is the prompt, one tone behind its results -- and one step
    // more transparent, since it is also one step further from the data.
    let buffer = completion_target(editor)
        .when_some(live, |buffer, live| {
            // Mouse dispatch places the caret in the preview. Copy it after
            // that press and before keyboard focus returns to the document.
            let preview = editor.clone();
            buffer.capture_any_mouse_down(cx.listener(
                move |_, event: &MouseDownEvent, window, cx| {
                    if event.button != MouseButton::Left {
                        return;
                    }
                    let (preview, live) = (preview.clone(), live.clone());
                    cx.defer_in(window, move |workspace, _, cx| {
                        if workspace.owns_query_editor(live.entity_id())
                            && preview.read(cx).value() == live.read(cx).value()
                        {
                            let range = preview.read(cx).selected_range();
                            live.update(cx, |state, cx| state.set_selected_range(range, cx));
                        }
                    });
                },
            ))
        })
        .capture_action(copy_editor_selection::<input::Copy>(editor))
        .capture_action(copy_editor_selection::<input::Cut>(editor))
        .key_context("Editor")
        .flex_1()
        .min_h_0()
        .bg(t.panel_glass())
        .p(px(layout::SPACE_LG))
        .font_family(code)
        .child(
            Editor::new(editor)
                .h_full()
                .appearance(false)
                .bordered(false)
                .text_size(px(font_size))
                .line_height(px(font_size * 1.55))
                // The builder replaces the built-in menu rather than extending
                // it, so the edit items are restated to keep them. Gone with the
                // default are Go to Definition, which answers only a relation's
                // name and is reached by Ctrl-click on one, and Show Code
                // Actions, which nothing provides.
                .context_menu(|menu, _, cx| {
                    menu.menu(crate::i18n::t("views.cut"), Box::new(input::Cut))
                        .menu(crate::i18n::t("result_grid.copy"), Box::new(input::Copy))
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
                        .separator()
                        .menu(crate::i18n::t("views.format_query"), Box::new(FormatQuery))
                        .menu(
                            crate::i18n::t("views.toggle_line_comment"),
                            Box::new(ToggleComment),
                        )
                }),
        );
    // Leave the full resize band clear of the toolbar and header buttons.
    let gutter = if t.is_glass && bottom.is_some() {
        layout::SPACE_XS
    } else {
        0.
    };
    let top = div()
        .size_full()
        .pb(px(gutter))
        .flex()
        .flex_col()
        .children(banner)
        .child(buffer)
        .child(toolbar);
    let Some(bottom) = bottom else {
        return top.into_any_element();
    };

    let expanded = result_pane_is_expanded(query);
    let (editor_height, results_height) = if expanded {
        (
            layout::EDITOR_DEFAULT_HEIGHT,
            layout::RESULTS_DEFAULT_HEIGHT,
        )
    } else {
        (layout::EDITOR_EMPTY_HEIGHT, layout::RESULTS_EMPTY_HEIGHT)
    };

    // The panel holds the toolbar as well, so its bounds grow by the bar and
    // the buffer keeps the room the constants were tuned for.
    let bar = layout::chrome(layout::TAB_HEIGHT) + gutter;
    let bottom = if t.is_glass {
        div()
            .size_full()
            .pt(px(gutter))
            .child(bottom)
            .into_any_element()
    } else {
        bottom
    };
    let mut panes = v_resizable((split, if expanded { "expanded" } else { "compact" }));
    if t.is_glass {
        panes = panes.with_handle_appearance(Rc::new(move |handle, _, _| {
            use gpui_base::ResizeHandleState::*;
            let (width, ink) = match handle.state() {
                Idle => (32., t.text.alpha(0.32)),
                Hovered => (40., t.accent.alpha(0.8)),
                Pressed | Dragging => (48., t.accent.alpha(1.)),
            };
            Some(
                div()
                    .debug_selector(|| "query-split-grip".into())
                    .flex_none()
                    .w_full()
                    .h(px(1.))
                    .flex()
                    .justify_center()
                    .items_start()
                    .child(
                        div()
                            .mt(px(-1.))
                            .w(px(width))
                            .h(px(3.))
                            .rounded_full()
                            .bg(ink),
                    )
                    .into_any_element(),
            )
        }));
    }
    panes
        .child(
            resizable_panel()
                .size(px(editor_height + bar))
                .size_range(
                    px(layout::EDITOR_MIN_HEIGHT + bar)..px(layout::EDITOR_MAX_HEIGHT + bar),
                )
                .child(top),
        )
        .child(
            resizable_panel()
                .size(px(results_height))
                .size_range(px(layout::RESULTS_MIN_HEIGHT + gutter)..gpui::Pixels::MAX)
                .child(bottom),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_query_surface(
    profile: &Profile,
    group: Option<&crate::session::Pane>,
    mirrored: bool,
    in_split: bool,
    tab: Option<&QueryTab>,
    editor_font_size: f32,
    row_panel: Option<&RowPanel>,
    plan_copied: bool,
    custom_limit: Option<&(LimitTarget, Entity<InputState>)>,
    keybindings: &HashMap<String, String>,
    bottom_corners: gpui::Corners<gpui::Pixels>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let Some(tab) = tab else {
        let t = *theme(cx);
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_faint)
            .child(crate::i18n::t("views.open_a_table_from_the_sidebar_or"))
            .into_any_element();
    };
    // Scopes this tab's scroll state (plan, grid, row panel) to its own id, so
    // another tab reusing the same bare id -- next_query_id and
    // next_object_id each count from zero per profile -- doesn't inherit it.
    let scope = Tab::Query(tab.id).scroll_scope(&profile.id);
    // The plan stands in for the rows rather than beside them: the pane is one
    // answer about the buffer above it, and two scrolling regions in a split
    // that is already a split leaves neither enough room to read.
    let (shown_state, shown_grid) = tab.shown();
    // Not built at all while hidden, so the row panel is off screen too and
    // its toggle has nothing to fold.
    let bottom = (!tab.results_hidden).then(|| match tab.plan_shown() {
        // Under the same switcher as the rows, or a typed `EXPLAIN`, which has
        // no Data to flip to, would hide what its statement raised.
        Some(explained) => {
            let plan = render_plan(explained, plan_copied, &scope, cx);
            match result_switcher(tab, cx) {
                None => plan,
                Some(switcher) => div()
                    .size_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(switcher)
                    .child(div().flex_1().min_h_0().child(plan))
                    .into_any_element(),
            }
        }
        None => render_results(
            group,
            mirrored,
            profile.config.engine(),
            matches!(profile.state, ProfileState::Failed(_)),
            shown_state,
            shown_grid,
            Some(tab),
            matches!(shown_state, QueryState::Idle).then(|| idle_results(keybindings, cx)),
            &profile.session,
            tab.row_panel_folded,
            tab.row_panel_editing,
            &tab.row_panel_split,
            row_panel,
            profile
                .session
                .insert_form
                .as_ref()
                .filter(|form| form.tab == Tab::Query(tab.id)),
            None,
            None,
            &scope,
            bottom_corners,
            window,
            cx,
        ),
    });
    let pane = group.map_or(0, |p| p.id);
    // GPUI stores the caret, focus handle and last measured bounds on the editor.
    // Mounting it twice sends clicks to the wrong coordinates. Only the focused
    // view edits the document. Other visible views mirror its text.
    let editor = if row_panel.is_none() && tab.file.is_some() && mirrored {
        let text = tab.editor.read(cx).value();
        let syntax = profile.config.engine().syntax();
        let mirror = window.use_keyed_state(
            format!("file-preview-{}-{pane}-{}", profile.id, tab.id),
            cx,
            |window, cx| {
                EditorState::new(window, cx)
                    .language(syntax.highlighter())
                    .soft_wrap(false)
                    .placeholder(syntax.placeholder())
                    .default_value(text.to_string())
            },
        );
        if mirror.read(cx).value() != text {
            mirror.update(cx, |state, cx| {
                state.set_value(text.to_string(), window, cx)
            });
        }
        mirror
    } else {
        tab.editor.clone()
    };
    render_editor_surface(
        // Keyed by the buffer rather than the profile: two query tabs are two
        // splits, and sharing one id would carry the first one's drag position
        // onto the second.
        gpui::ElementId::from((
            gpui::ElementId::from("query-result-split"),
            gpui::SharedString::from(format!("{}-{}", profile.id, tab.id)),
        )),
        &editor,
        (editor != tab.editor).then(|| tab.editor.clone()),
        editor_font_size,
        &tab.query,
        tab.file
            .as_ref()
            .and_then(|file| render_file_banner(tab.id, file, cx))
            .or_else(|| {
                profile
                    .config
                    .lives_with_its_connection()
                    .then(|| data_file_banner(profile, tab, cx))
                    .flatten()
            }),
        if row_panel.is_some() {
            render_query_toolbar(
                in_split,
                &profile.session,
                profile.config.target(),
                custom_limit,
                cx,
            )
        } else {
            let label = match shown_state {
                _ if tab.results_hidden => crate::i18n::t("views.results_hidden").to_string(),
                _ if tab.messages_shown() => crate::i18n::t("views.messages").to_string(),
                QueryState::Complete { rows, .. } => format!(
                    "{} {}",
                    group_thousands(*rows as u64),
                    if *rows == 1 {
                        crate::i18n::t("palette.row")
                    } else {
                        crate::i18n::t("palette.rows_2")
                    }
                ),
                QueryState::Running { .. } => crate::i18n::t("views.running").to_string(),
                QueryState::Failed(_) => crate::i18n::t("views.query_failed").to_string(),
                QueryState::Explained { .. } => crate::i18n::t("views.plan").to_string(),
                QueryState::Idle => crate::i18n::t("settings.group.results").to_string(),
            };
            let t = *theme(cx);
            control_row()
                .border_t_1()
                .border_color(t.border)
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(
                    icon(icon::RESULTS)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.text_muted),
                )
                .child(label)
                .into_any_element()
        },
        if row_panel.is_some() {
            bottom
        } else {
            bottom.map(|body| inactive_preview(body, pane, cx))
        },
        cx,
    )
}

fn data_file_banner(
    profile: &Profile,
    tab: &QueryTab,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    use crate::session::DataSource;
    let label = match &tab.source {
        DataSource::Reconnect(Some(path)) | DataSource::Unavailable(path, _) => crate::i18n::tf(
            "views.disconnected",
            &[(
                "value1",
                &(crate::ui::visible(&crate::sql_file::file_name(path)).display),
            )],
        ),
        // Older scratch tabs have no file identity. Keep the manual
        // picker in AI Features without labelling ordinary SQL disconnected.
        DataSource::Reconnect(None) => return None,
        DataSource::Checking(..) => crate::i18n::t("views.checking_data_file").into(),
        _ => return None,
    };
    let t = *theme(cx);
    let editor = tab.editor.entity_id();
    Some(
        control_row()
            .gap(px(layout::SPACE_SM))
            .border_b_1()
            .border_color(t.border)
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_muted)
            .child(div().flex_1().min_w_0().truncate().child(label))
            .when(
                tab.can_reconnect()
                    && tab.data_file_hint().is_some_and(|path| path.is_absolute())
                    && profile.reconnectable_files().nth(1).is_some(),
                |row| {
                    let owner = profile.session.explorer_filter.entity_id();
                    row.child(
                        button(
                            "reconnect-all",
                            crate::i18n::t("settings_panel.reconnect_all"),
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "reconnect-all".into())
                        .on_click(cx.listener(move |w, _, window, cx| {
                            w.reconnect_data_files(owner, window, cx)
                        })),
                    )
                },
            )
            .when(tab.can_reconnect(), |row| {
                row.child(
                    div().debug_selector(|| "reconnect-file".into()).child(
                        button(
                            "reconnect-file",
                            crate::i18n::t("settings_panel.reconnect_file"),
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .on_click(cx.listener(move |w, _, window, cx| {
                            w.reconnect_data_file(editor, window, cx)
                        })),
                    ),
                )
            })
            .into_any_element(),
    )
}

/// A file tab's file when the disk no longer has what the tab last read or
/// wrote: gone, which Save answers by writing it again, or changed under
/// unsaved text, which the tab must not lose without being told.
fn render_file_banner(
    id: u64,
    file: &FileBinding,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let t = *theme(cx);
    let asking = file.conflict == Some(Conflict::Asking);
    // Asking first: a file deleted and then written again is still `None`
    // in `saved`, but it is there to reload.
    let label = match () {
        _ if asking => crate::i18n::t("views.changed_on_disk"),
        _ if file.saved.is_none() => crate::i18n::t("views.deleted_on_disk"),
        _ => return None,
    };
    let reload = cx.entity().downgrade();
    let keep = reload.clone();
    Some(
        control_row()
            .debug_selector(move || format!("file-banner: {label}"))
            .gap(px(layout::SPACE_SM))
            .border_b_1()
            .border_color(t.border)
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_muted)
            .child(label)
            .child(div().flex_1())
            .when(asking, |row| {
                row.child(
                    button(
                        "reload-file",
                        crate::i18n::t("views.reload"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .on_click(move |_, window, cx| {
                        _ = reload.update(cx, |workspace, cx| {
                            workspace.answer_file_bar(id, true, window, cx);
                        });
                    }),
                )
                .child(
                    button(
                        "keep-mine",
                        crate::i18n::t("views.keep_mine"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .on_click(move |_, window, cx| {
                        _ = keep.update(cx, |workspace, cx| {
                            workspace.answer_file_bar(id, false, window, cx);
                        });
                    }),
                )
            })
            .into_any_element(),
    )
}

/// How much of a node's label the plan pane will draw before it clips. The
/// label is the operator and its target, and a long one is a long list of
/// output columns that would push the numbers off the right edge.
const PLAN_LABEL_LIMIT: usize = 160;

/// A query plan, as a tree of what the server said it would do.
///
/// Read in two directions at once: down the indentation to see the shape of the
/// plan, and across the bars to see where the time went. So the bar is the one
/// thing aligned in a column of its own -- a reader looking for the slow node
/// scans one edge rather than comparing numbers inside sentences.
///
/// Rows rather than the grid, because a plan is a tree and a tree in a grid is
/// a column of pre-indented strings: sortable-looking, movable, resizable, and
/// wrong in every one of those. `sql::clause_anchor` refuses to sort an
/// explained statement for the same reason.
fn render_plan(
    explained: &Explained,
    plan_copied: bool,
    scope: &str,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let code = fonts(cx).editor.clone();
    let syntax = cx.theme().highlight_theme.clone();
    let Explained {
        plan,
        analysis,
        mode,
        sql,
        ..
    } = explained;
    // What every bar is a share of. A plan with nothing to weigh its nodes by
    // has no total, so it draws none.
    let total = analysis.total;
    let metric = |label: &'static str, value: String, tone: gpui::Hsla| {
        div()
            .flex()
            .gap(px(layout::SPACE_XS))
            .child(div().text_color(t.text_faint).child(label))
            .child(div().text_color(tone).child(value))
    };

    let rows = plan.nodes.iter().enumerate().map(|(index, node)| {
        let drawn = &analysis.nodes[index];

        div()
            .flex()
            .items_start()
            .gap(px(layout::SPACE_MD))
            .px(px(layout::SPACE_SM))
            .py(px(layout::SPACE_XS))
            .rounded(px(layout::RADIUS_CONTROL))
            // The bar column is fixed and leads the row, so every bar starts at
            // the same x and the heaviest one is found by looking down an edge
            // rather than by reading. It is drawn only where the plan has
            // something to weigh its nodes by -- SQLite reports nothing, and an
            // empty track on every row of its plans is a column of nothing to
            // read past. The percentage is printed beside the bar because a
            // colour alone is not something every reader can tell apart.
            .children(total.map(|_| {
                let tone = drawn.tier.map(|tier| tier_colour(tier, &t));
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .flex_shrink_0()
                    .pt(px(1.))
                    .child(
                        div()
                            .w(px(64.))
                            .min_w(px(64.))
                            .h(px(6.))
                            .rounded(px(3.))
                            .bg(t.element_active)
                            .children(drawn.share.zip(tone).map(|(share, tone)| {
                                div()
                                    .h_full()
                                    .rounded(px(3.))
                                    .w(gpui::relative(share as f32))
                                    .bg(tone)
                            })),
                    )
                    .child(
                        div()
                            .w(px(46.))
                            .min_w(px(46.))
                            .flex()
                            .justify_end()
                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                            .text_color(t.text_muted)
                            .children(drawn.share.map(|share| div().child(percent_text(share)))),
                    )
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    // The tree's shape, paid for in indentation rather than in
                    // drawn rules: a rule per level is a lot of ink for a depth
                    // that is usually three.
                    .pl(px(node.depth as f32 * 14.))
                    // The `CTE big` / `SubPlan 2` line that opens this subtree,
                    // kept above the node it introduced.
                    .children(node.heading.as_ref().map(|heading| {
                        div()
                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                            .text_color(t.text_faint)
                            .child(heading.clone())
                    }))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text)
                            .child(plan_label(&node.label, &t)),
                    )
                    .children(node.detail.iter().map(|line| {
                        div()
                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                            .text_color(t.text_muted)
                            .child(plan_detail(line, node, &t, &syntax))
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(layout::SPACE_MD))
                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                            // The estimate and the measurement are deliberately
                            // side by side and differently coloured: the gap
                            // between what the planner expected and what it got
                            // is the thing a plan is usually read to find.
                            .children(node.actual.map(|actual| {
                                metric(
                                    crate::i18n::t("views.actual"),
                                    crate::i18n::tf(
                                        "views.ms_rows_loops",
                                        &[
                                            (
                                                "actual_total_ms",
                                                &(format_args!("{:.3}", actual.total_ms)),
                                            ),
                                            (
                                                "round_count_actual_rows",
                                                &(round_count(actual.rows)),
                                            ),
                                            (
                                                "round_count_actual_loops",
                                                &(round_count(actual.loops)),
                                            ),
                                        ],
                                    ),
                                    t.success.into(),
                                )
                            }))
                            .children(drawn.parallel.filter(|parallel| parallel.gathers).map(
                                |parallel| {
                                    plan_chip(
                                        plan_id("plan-parallel", scope, index),
                                        crate::i18n::tf(
                                            "views.parallel_workers",
                                            &[("parallel_workers", &parallel.workers)],
                                        ),
                                        t.text_muted.into(),
                                        parallel_tooltip(parallel.workers),
                                    )
                                },
                            ))
                            .children(drawn.misestimate.map(|miss| {
                                plan_chip(
                                    plan_id("plan-miss", scope, index),
                                    misestimate_text(&miss),
                                    tier_colour(miss.tier, &t),
                                    misestimate_tooltip(
                                        &miss,
                                        node.estimated.map(|estimated| estimated.rows),
                                        node.actual.map(|actual| actual.rows),
                                    ),
                                )
                            }))
                            .children(node.estimated.map(|estimated| {
                                metric(
                                    crate::i18n::t("views.est"),
                                    crate::i18n::tf(
                                        "views.cost_rows",
                                        &[
                                            (
                                                "estimated_total_cost",
                                                &(format_args!("{:.2}", estimated.total_cost)),
                                            ),
                                            (
                                                "round_count_estimated_rows",
                                                &(round_count(estimated.rows)),
                                            ),
                                        ],
                                    ),
                                    t.syntax_number.into(),
                                )
                            }))
                            .children(drawn.value.map(|value| match analysis.basis {
                                Basis::Measured => metric(
                                    crate::i18n::t("views.self"),
                                    format!("{value:.3} ms"),
                                    t.text_muted.into(),
                                ),
                                _ => metric(
                                    "self",
                                    crate::i18n::tf(
                                        "views.cost",
                                        &[("value", &(format_args!("{:.2}", value)))],
                                    ),
                                    t.text_muted.into(),
                                ),
                            })),
                    ),
            )
    });

    div()
        .id("plan")
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .font_family(code)
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        // The header says what was asked and of what, because a plan read an
        // hour later is otherwise a page of numbers about nothing in
        // particular -- and because `Analyze` means the statement was run.
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .px(px(layout::SPACE_LG))
                .h(px(layout::chrome(layout::TAB_HEIGHT)))
                .border_b_1()
                .border_color(t.border)
                .child(
                    icon(icon::PLAN)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.text_faint),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::MEDIUM)
                        .child(mode.label()),
                )
                // What the figures below are: which engine printed them, and
                // whether they are measurements, the planner's cost or neither.
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(t.text_muted)
                        .child(analysis.label.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(t.text_muted)
                        .child(one_line(sql)),
                )
                // Time the server measured that no node carries, so that bars
                // summing to less than the statement's own time are explained
                // rather than looking like a mistake. Both figures are set
                // together, and zipping them needs no unwrap.
                .children(analysis.outside_nodes_ms.zip(analysis.execution_ms).map(
                    |(outside, execution)| {
                        plan_chip(
                            plan_id("plan-outside", scope, 0),
                            crate::i18n::tf(
                                "views.not_in_any_node_ms",
                                &[("outside", &(format_args!("{:.1}", outside)))],
                            ),
                            t.text_muted.into(),
                            crate::i18n::tf(
                                "views.execution_time_was_ms_the_nodes_times",
                                &[
                                    ("execution", &(format_args!("{:.3}", execution))),
                                    (
                                        "execution_outside",
                                        &(format_args!("{:.3}", execution - outside)),
                                    ),
                                ],
                            ),
                        )
                        .flex_shrink_0()
                    },
                ))
                .children(
                    plan.summary
                        .iter()
                        .enumerate()
                        .map(|(index, (label, value))| {
                            // A `JIT` or `Planning` line can run to a paragraph, and the
                            // header is one line. The whole value is a hover away.
                            let clipped = clip_summary(value);
                            let shown = clipped.clone().unwrap_or_else(|| value.clone());
                            div()
                                .id(plan_id("plan-summary", scope, index))
                                .flex_shrink_0()
                                .flex()
                                .gap(px(layout::SPACE_XS))
                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                .child(div().text_color(t.text_faint).child(label.clone()))
                                .child(div().text_color(t.text).child(shown))
                                .when(clipped.is_some(), |entry| {
                                    let whole = format!("{label} {value}");
                                    entry.tooltip(move |window, cx| {
                                        Tooltip::new(whole.clone()).build(window, cx)
                                    })
                                })
                        }),
                )
                .child(match plan_copied {
                    true => div()
                        .flex_shrink_0()
                        .size(px(Control::Compact.height()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            icon(icon::CHECK)
                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                .text_color(t.success),
                        )
                        .with_animation(
                            "copied-plan",
                            Animation::new(std::time::Duration::from_millis(150)),
                            |tick, delta| tick.opacity(delta),
                        )
                        .into_any_element(),
                    false => icon_button("copy-plan", icon::COPY, Tone::Quiet, Control::Compact, t)
                        .tooltip(crate::i18n::t("palette.copy_plan"))
                        .on_click(cx.listener(|workspace, _, _, cx| workspace.copy_plan(cx)))
                        .into_any_element(),
                }),
        )
        .child(
            div()
                .id("plan-nodes")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .smooth_scroll(&smooth_scoped("plan-nodes", scope, cx))
                .p(px(layout::SPACE_SM))
                .flex()
                .flex_col()
                .gap(px(2.))
                // A server that answered with nothing a plan could be read out
                // of still said something, and its own words are better than
                // dbdelve's guess at what it meant.
                .when(plan.nodes.is_empty(), |body| {
                    body.child(
                        div()
                            .p(px(layout::SPACE_MD))
                            .text_color(t.text_muted)
                            .child(plan.text.clone()),
                    )
                })
                .children(rows),
        )
        .into_any_element()
}

/// The colour a tier is drawn in: one hue ramp from the quiet text colour up to
/// the danger colour, so that the order reads in every theme. The two middle
/// steps are the danger colour thinned over the plane the pane sits on.
fn tier_colour(tier: Tier, t: &Theme) -> Hsla {
    match tier {
        Tier::Quiet => t.text_faint.into(),
        Tier::Warm => t.danger.over(t.bg, 0.40).into(),
        Tier::Hot => t.danger.over(t.bg, 0.70).into(),
        Tier::Danger => t.danger.into(),
    }
}

/// What the parallel chip says about its workers. The count is read from the
/// server's plan text, so it can be as large as a `u32`, and the leader is
/// added without overflowing it.
fn parallel_tooltip(workers: u32) -> String {
    crate::i18n::tf(
        "views.times_below_are_per_worker_averages_over",
        &[
            ("u64_from_workers_1", &(u64::from(workers) + 1)),
            ("workers", &workers),
        ],
    )
}

/// An id for an element of the plan pane that carries a tooltip, from the tab
/// it is in and the node or entry it belongs to.
fn plan_id(kind: &'static str, scope: &str, index: usize) -> gpui::ElementId {
    gpui::ElementId::from((
        gpui::ElementId::from(kind),
        SharedString::from(format!("{scope}-{index}")),
    ))
}

/// A short tinted label with a sentence behind it. The sentence is a tooltip
/// because the label is the thing read at a glance and the explanation is what
/// is wanted once, the first time.
fn plan_chip(id: gpui::ElementId, text: String, tone: Hsla, tooltip: String) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(layout::SPACE_XS))
        .rounded(px(layout::RADIUS_CONTROL))
        .text_color(tone)
        .bg(tone.opacity(0.12))
        .child(text)
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
}

/// How much of a summary value the header draws before it clips.
const SUMMARY_LIMIT: usize = 40;

/// A summary value cut to [`SUMMARY_LIMIT`] characters and an ellipsis, or
/// `None` when it already fits and nothing is dropped.
fn clip_summary(value: &str) -> Option<String> {
    let (at, _) = value.char_indices().nth(SUMMARY_LIMIT)?;
    Some(format!("{}…", &value[..at]))
}

/// `↓ ×340` when the planner expected fewer rows than it got, `↑ ×12` when it
/// expected more. The factor is floored, because rounding would print a figure
/// the chip's colour disagrees with: 99.6 would read `×100`, which is Hot, on a
/// Warm chip. The one band flooring cannot fix is just above 1000, which is
/// Danger and would print `×1,000`, a Hot figure, so there the next whole
/// number is printed. The tier is read from the misestimate rather than derived
/// from the factor, so the text and the colour come from one field.
fn misestimate_text(miss: &Misestimate) -> String {
    let arrow = match miss.direction {
        Direction::Under => "↓",
        Direction::Over => "↑",
    };
    let mut whole = miss.factor.floor() as u64;
    if whole == 1000 && miss.tier == Tier::Danger {
        whole = 1001;
    }
    format!("{arrow} ×{}", group_thousands(whole))
}

/// What a misestimate chip says in words, since an arrow is a direction and not
/// a sentence.
fn misestimate_tooltip(miss: &Misestimate, estimated: Option<f64>, actual: Option<f64>) -> String {
    let which = match miss.direction {
        Direction::Under => crate::i18n::t("views.fewer"),
        Direction::Over => crate::i18n::t("views.more"),
    };
    match estimated.zip(actual) {
        Some((estimated, actual)) => crate::i18n::tf(
            "views.planner_expected_rows_estimated_got_per_loop",
            &[
                ("which", &which),
                ("round_count_estimated", &(round_count(estimated))),
                ("round_count_actual", &(round_count(actual))),
            ],
        ),
        None => crate::i18n::tf("views.planner_expected_rows", &[("which", &which)]),
    }
}

/// A plan line, bounded. The server will happily print every output column of a
/// wide projection onto one line, and a row that wide pushes the numbers beside
/// it off the pane.
fn clip_label(label: &str) -> String {
    match label.char_indices().nth(PLAN_LABEL_LIMIT) {
        Some((at, _)) => format!("{}…", &label[..at]),
        None => label.to_string(),
    }
}

fn tint(color: impl Into<Hsla>) -> HighlightStyle {
    HighlightStyle {
        color: Some(color.into()),
        ..HighlightStyle::default()
    }
}

/// A node's label with what it reads, and through which index, told apart
/// from the operator. The operator itself keeps the row's own colour, so the
/// slowest node's stays red.
fn plan_label(label: &str, t: &Theme) -> StyledText {
    let label = clip_label(label);
    let highlights = explain::label_parts(&label)
        .into_iter()
        .filter_map(|(range, part)| {
            let style = match part {
                LabelPart::Operator => return None,
                LabelPart::Relation => tint(t.syntax_type),
                LabelPart::Index => tint(t.syntax_function),
                LabelPart::Keyword => tint(t.text_faint),
                LabelPart::Aside => tint(t.text_muted),
            };
            Some((range, style))
        })
        .collect::<Vec<_>>();
    StyledText::new(label).with_highlights(highlights)
}

/// A qualifier line: its key quiet, a condition highlighted as SQL, numbers
/// picked out of anything else, and a filter that threw away far more than it
/// kept in the warning colour.
fn plan_detail(
    line: &str,
    node: &explain::PlanNode,
    t: &Theme,
    syntax: &HighlightTheme,
) -> StyledText {
    let wasteful = explain::wasteful(line, node.actual);
    let line = clip_label(line);
    let (key, value_start) = match line.split_once(": ") {
        Some((key, _)) => (key, key.len() + 2),
        None => ("", 0),
    };
    let value = &line[value_start..];
    let shifted =
        |range: std::ops::Range<usize>| range.start + value_start..range.end + value_start;

    let mut highlights = vec![(0..key.len(), tint(t.text_faint))];
    if wasteful {
        highlights.push((value_start..line.len(), tint(t.danger)));
    } else if explain::is_expression(key) {
        highlights.extend(
            code_highlights(value, db::Syntax::Sql, Code::Expression, syntax)
                .into_iter()
                .map(|(range, style)| (shifted(range), style)),
        );
    } else {
        highlights.extend(
            explain::numbers(value)
                .into_iter()
                .map(|range| (shifted(range), tint(t.syntax_number))),
        );
    }
    highlights.retain(|(range, _)| !range.is_empty());
    StyledText::new(line).with_highlights(highlights)
}

/// A statement on one line, for the header strip that says what was explained.
fn one_line(sql: &str) -> String {
    crate::ui::clipped_line(sql, PLAN_LABEL_LIMIT)
}

/// A count the server reported as a fraction, because it averaged it over the
/// loops. The fraction is real and is worth keeping when it is there.
fn round_count(value: f64) -> String {
    match value.fract() == 0.0 {
        true => group_thousands(value as u64),
        false => format!("{value:.2}"),
    }
}

/// An opened object. A relation's generated `SELECT` is an ordinary buffer
/// the user can edit and run; only a routine, which has nothing to run, is
/// read-only.
#[allow(clippy::too_many_arguments)]
fn render_object(
    tab: &ObjectTab,
    group: Option<&crate::session::Pane>,
    mirrored: bool,
    live_available: bool,
    custom_limit: Option<&(LimitTarget, Entity<InputState>)>,
    profile: &Profile,
    draws_diagrams: bool,
    disconnected: bool,
    row_panel: Option<&RowPanel>,
    form: Option<&InsertForm>,
    import_invite: Option<String>,
    bottom_corners: gpui::Corners<gpui::Pixels>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let target = profile.config.target();
    let engine = target.engine;
    // Scopes this tab's scroll state to its own id -- see the same line in
    // `render_query_surface`.
    let scope = Tab::Object(tab.id).scroll_scope(&profile.id);
    if let ObjectBody::Board(studio) = &tab.body {
        return div()
            .id(SharedString::from(scope))
            .size_full()
            .overflow_hidden()
            .children(studio.render_board(
                &profile.name,
                mirrored && row_panel.is_none(),
                live_available,
                custom_limit,
                window,
                cx,
            ))
            .into_any_element();
    }
    if let ObjectBody::Diagram { view, .. } = &tab.body {
        view.update(cx, |view, cx| {
            if view.set_window_corners(bottom_corners) {
                cx.notify();
            }
        });
        return view
            .clone()
            .cached(gpui::StyleRefinement::default().size_full())
            .into_any_element();
    }
    // Drawn again only when it changes, as the diagram is: not on every
    // frame of the window around it.
    if let ObjectBody::Users { view, .. } = &tab.body {
        view.update(cx, |view, cx| {
            if view.set_window_corners(bottom_corners) {
                cx.notify();
            }
        });
        return view
            .clone()
            .cached(gpui::StyleRefinement::default().size_full())
            .into_any_element();
    }
    if let ObjectBody::Structure {
        structure, grid, ..
    } = &tab.body
    {
        // No New row here: the form belongs to the rows, in the other tab.
        return div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                control_row()
                    .border_b_1()
                    .border_color(t.border)
                    .child(div().flex_1())
                    .children(crate::structure_editor::edit_button(
                        &profile.id,
                        tab,
                        target,
                        structure,
                        cx,
                    ))
                    .children(diagram_button(tab, draws_diagrams, cx))
                    .child(relation_controls(true, false, None, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .bg(t.data_glass())
                    .rounded_bl(bottom_corners.bottom_left)
                    .rounded_br(bottom_corners.bottom_right)
                    .child(render_structure(structure, grid, &scope, cx)),
            )
            .into_any_element();
    }
    let ObjectBody::Relation {
        results,
        query,
        filters,
        next_join,
        row_panel_folded,
        row_panel_editing,
        row_panel_split,
        key_tree,
        key_tree_focus,
        key_delimiter_input,
        ..
    } = &tab.body
    else {
        return render_routine(tab, &scope, bottom_corners, cx);
    };

    let tab_id = tab.id;
    let key_tree_enabled = engine.groups_keys_as_tree() && key_tree.enabled;
    // The tree draws only fetched keys, so a row added under it would be one
    // nobody can see.
    let takes_inserts =
        tab.takes_inserts(target) && !key_tree_enabled && profile.session.shows_table(cx);
    let key_tree_controls = engine
        .groups_keys_as_tree()
        .then_some((key_tree.enabled, key_delimiter_input.as_ref()));
    let controls = if row_panel.is_none() {
        div().into_any_element()
    } else {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .children(result_view_tabs(&profile.session, cx))
            .child(relation_controls(
                false,
                takes_inserts,
                key_tree_controls,
                cx,
            ))
            .into_any_element()
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(render_filter_bar(
            filters, results, engine, *next_join, controls, t,
        ))
        .child(div().flex_1().min_h_0().child(render_results(
            group,
            mirrored,
            engine,
            disconnected,
            query,
            results,
            None,
            None,
            &profile.session,
            *row_panel_folded,
            *row_panel_editing,
            row_panel_split,
            row_panel,
            form,
            import_invite,
            key_tree_enabled.then_some((tab_id, key_tree, key_tree_focus)),
            &scope,
            bottom_corners,
            window,
            cx,
        )))
        .into_any_element()
}

/// The filters over a preview's rows: one bar per filter, stacked above the
/// grid the pager sits over — gated on the same one state, because a structure
/// listing has no rows to narrow.
///
/// A bar is a column, an operator, a value and the joiner to the bar above it,
/// or the user's own SQL where the column dropdown says so (spec §2.4).
fn render_filter_bar(
    filters: &[FilterRow],
    results: &Entity<TableState<ResultGrid>>,
    engine: Engine,
    next_join: Conjunction,
    controls: AnyElement,
    t: Theme,
) -> AnyElement {
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        // Between the filters and the headers of the grid under them.
        .border_b_1()
        .border_color(t.border)
        .when(!filters.is_empty(), |bar| {
            bar.child(filter_conditions(filters, results, engine, t))
        })
        .child(
            control_row()
                .when(t.is_glass && !filters.is_empty(), |line| {
                    line.pl(px(2. * layout::SPACE_SM))
                })
                // The joiner the next bar will carry, so it is chosen where the
                // bar is added rather than after it lands.
                .children((!filters.is_empty()).then(|| {
                    join_button("next-join", next_join, t).on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(ToggleNextJoin), cx);
                    })
                }))
                .child(
                    icon_label_button(
                        "add-filter",
                        icon::PLUS,
                        crate::i18n::t("palette.add_filter"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(|| "add-filter".into())
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(AddFilter), cx);
                    }),
                )
                .child(div().flex_1())
                .child(controls),
        )
        .into_any_element()
}

// Keep the column pickers in place when a join switches between AND and OR.
const FILTER_JOIN_WIDTH: f32 = 44.;

fn filter_conditions(
    filters: &[FilterRow],
    results: &Entity<TableState<ResultGrid>>,
    engine: Engine,
    t: Theme,
) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .when(t.is_glass, |group| {
            group
                .mx(px(layout::SPACE_SM))
                .mt(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_PANEL))
                .border_1()
                .border_color(t.border)
                .bg(t.element_hover)
        })
        .children(filters.iter().enumerate().map(|(row, filter)| {
            control_row()
                .when(t.is_glass && row > 0, |line| {
                    line.border_t_1().border_color(t.border)
                })
                // The first bar joins to nothing above it.
                .when(row == 0 && filters.len() > 1, |line| {
                    line.child(
                        div()
                            .flex_shrink_0()
                            .w(px(layout::chrome(FILTER_JOIN_WIDTH))),
                    )
                })
                .children((row > 0).then(|| {
                    join_button(("filter-join", row), filter.conjunction, t).on_click(
                        move |_, window, cx| {
                            window.dispatch_action(Box::new(ToggleFilterJoin { row }), cx);
                        },
                    )
                }))
                .child(
                    button(
                        ("filter-column", row),
                        match filter.raw {
                            true => engine.raw_filter_label().to_string(),
                            false => filter
                                .column
                                .clone()
                                .unwrap_or_else(|| crate::i18n::t("views.column").to_string()),
                        },
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(move || format!("filter-column-{row}"))
                    // So it reads as a dropdown rather than as a button that
                    // does something. Its own colour, for the reason every
                    // button's content carries one.
                    .child(
                        icon(icon::CHEVRON_DOWN)
                            .size(px(layout::chrome(layout::ICON_SIZE)))
                            .text_color(t.text_faint),
                    )
                    // The grid's own column names, because the preview is
                    // dbdelve's `SELECT *` and a header is the server's word for
                    // the column rather than an alias.
                    .dropdown_menu({
                        let results = results.clone();
                        let chosen = filter.column.clone();
                        let raw = filter.raw;
                        move |menu, _, cx| {
                            results
                                .read(cx)
                                .delegate()
                                .columns()
                                .iter()
                                .filter(|column| crate::filter::filters_on(engine, &column.name))
                                .map(|column| &column.name)
                                .fold(
                                    menu.scrollable(true).max_h(px(layout::MENU_MAX_HEIGHT)),
                                    |menu, name| {
                                        menu.menu_with_check(
                                            name.clone(),
                                            !raw && chosen.as_ref() == Some(name),
                                            Box::new(SetFilterColumn {
                                                row,
                                                column: name.clone(),
                                            }),
                                        )
                                    },
                                )
                                // Below the names and behind a rule, because it
                                // is not one of them: it replaces the bar with
                                // a statement of the user's own.
                                .separator()
                                .menu_with_check(
                                    engine.raw_filter_label(),
                                    raw,
                                    Box::new(SetFilterRaw { row }),
                                )
                        }
                    }),
                )
                // A raw bar is one wide input: there is no column to compare
                // and no operator to compare it with.
                .children((!filter.raw).then(|| {
                    button(
                        ("filter-operator", row),
                        filter.operator.symbol(engine),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(move || format!("filter-operator-{row}"))
                    .child(
                        icon(icon::CHEVRON_DOWN)
                            .size(px(layout::chrome(layout::ICON_SIZE)))
                            .text_color(t.text_faint),
                    )
                    .dropdown_menu({
                        let chosen = filter.operator;
                        let column = filter.column.clone();
                        move |menu, _, _| {
                            Operator::ALL
                                .into_iter()
                                // An operator the engine cannot express is not
                                // offered: SQLite has no regex (spec §7).
                                .filter(|operator| operator.offered(engine, column.as_deref()))
                                .fold(
                                    menu.scrollable(true).max_h(px(layout::MENU_MAX_HEIGHT)),
                                    |menu, operator| {
                                        menu.menu_with_check(
                                            operator.label(engine),
                                            operator == chosen,
                                            Box::new(SetFilterOperator { row, operator }),
                                        )
                                    },
                                )
                        }
                    })
                }))
                .children(filter.shows_value().then(|| FilterValue {
                    editor: filter.value.clone(),
                    raw: filter.raw,
                }))
                .when(!filter.shows_value(), |line| line.child(div().flex_1()))
                .child(
                    icon_button(
                        ("remove-filter", row),
                        icon::CLOSE,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(move || format!("remove-filter-{row}"))
                    .tooltip(crate::i18n::t("views.remove_filter"))
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(Box::new(RemoveFilter { row }), cx);
                    }),
                )
        }))
}

/// `AND` or `OR`, as the two-state button it is. A dropdown of two rows is a
/// menu to open for something a click already says.
fn join_button(id: impl Into<gpui::ElementId>, conjunction: Conjunction, t: Theme) -> Button {
    button(id, conjunction.as_str(), Tone::Quiet, Control::Compact, t)
        .min_w(px(layout::chrome(FILTER_JOIN_WIDTH)))
        .tooltip(match conjunction {
            Conjunction::And => crate::i18n::t("views.switch_to_or"),
            Conjunction::Or => crate::i18n::t("views.switch_to_and"),
        })
}

/// A filter bar's value box: a code editor, dressed as the small one-line
/// input it sits among.
///
/// The editor reserves two rows whatever it holds, so the box is cut to one
/// and clips the other; the completion popup is drawn deferred, outside the
/// clip. The library draws no focus ring on an editor, so this draws the one
/// an input would have.
#[derive(IntoElement)]
struct FilterValue {
    editor: Entity<EditorState>,
    raw: bool,
}

impl RenderOnce for FilterValue {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focused = self.editor.read(cx).focus_handle(cx).is_focused(window);
        let t = *theme(cx);
        let font = match self.raw {
            true => fonts(cx).editor.clone(),
            false => fonts(cx).chrome.clone(),
        };
        // A small input's height. The extra-small size puts no inset above
        // the text, so a line as tall as the space inside the border centres.
        let height = window.rem_size() * 1.5;
        let editor = self.editor.clone();
        completion_target(&self.editor)
            .debug_selector(|| "filter-value".into())
            .relative()
            .flex_1()
            .min_w_0()
            .rounded(cx.theme().radius)
            // Plain Enter applies the bar; Shift+Enter would still break the
            // line, onto the row the box clips.
            .capture_action(|enter: &input::Enter, _, cx| {
                if enter.shift {
                    cx.stop_propagation();
                }
            })
            // Submit-on-enter emits the filter event and propagates the
            // action; consume it here instead of inserting a fallback newline.
            .on_action(|_: &input::Enter, _, cx| cx.stop_propagation())
            .when(focused, |this| this.focus_ring_style(window, cx))
            .child(
                Editor::new(&self.editor)
                    .with_size(gpui_component::Size::XSmall)
                    .h(height)
                    .overflow_hidden()
                    .bg(cx.theme().input_background())
                    .when(t.is_glass, |field| {
                        field.bg(t.element_active).border_color(t.border_strong)
                    })
                    .when(focused, |this| this.border_color(cx.theme().ring))
                    .font_family(font)
                    .text_sm()
                    .line_height(height - px(2.))
                    .on_paste(move |item, window, cx| {
                        let Some(text) = item.text().as_deref().and_then(crate::filter::one_line)
                        else {
                            return false;
                        };
                        editor.update(cx, |editor, cx| editor.replace(text, window, cx));
                        true
                    })
                    // The query editor's menu, less what a filter has no use for.
                    .context_menu(|menu, _, cx| {
                        menu.menu(crate::i18n::t("views.cut"), Box::new(input::Cut))
                            .menu(crate::i18n::t("result_grid.copy"), Box::new(input::Copy))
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
            )
    }
}

/// One line of controls, at the height every other control strip is.
pub(crate) fn control_row() -> gpui::Div {
    div()
        .w_full()
        .h(px(layout::chrome(layout::TAB_HEIGHT)))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .px(px(layout::SPACE_SM))
}

/// The "Insert" form (spec §4), in the place the row panel takes beside the
/// grid rather than over it.
///
/// The buttons are Cancel and **Review SQL**: this generates the statement and
/// shows it, and running it is the review panel's ask, not this one's.
fn render_new_row_panel(
    engine: Engine,
    form: &InsertForm,
    scope: &str,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);

    let fields: Vec<AnyElement> = form
        .fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            div()
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_XS))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .child(
                            div()
                                .min_w_0()
                                .max_w(gpui::relative(0.5))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(field.column.clone()),
                        )
                        // Takes what the name and the chips leave, and is cut
                        // short in it: an enum's type spells out every value,
                        // which the field's list already offers.
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_right()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                .text_color(t.text_faint)
                                .child(field.data_type.clone()),
                        )
                        .children(field.text_kind(engine).map(|_| {
                            icon_button(
                                ("insert-text", index),
                                icon::TEXT_EDITOR,
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(move || format!("insert-text-{index}"))
                            .tab_stop(false)
                            .tooltip(crate::i18n::t("result_grid.edit_in_a_larger_editor"))
                            .on_click(cx.listener(
                                move |workspace, _, window, cx| {
                                    workspace.edit_field_text(index, window, cx)
                                },
                            ))
                        }))
                        .child(
                            choice_button(
                                ("insert-default", index),
                                "DEFAULT",
                                insert_left_out(
                                    field.nulled,
                                    field.touched,
                                    field.sends_empty,
                                    &field.input.read(cx).value(),
                                ),
                                t,
                                cx,
                            )
                            .accessibility_label(format!("{} DEFAULT", field.column))
                            .on_click(cx.listener(
                                move |workspace, _: &ClickEvent, window, cx| {
                                    workspace.default_insert_field(index, window, cx)
                                },
                            )),
                        )
                        .child(
                            choice_button(("insert-null", index), "NULL", field.nulled, t, cx)
                                .debug_selector(|| format!("insert-null-{}", field.column))
                                .accessibility_label(format!("{} NULL", field.column))
                                .on_click(cx.listener(
                                    move |workspace, _: &ClickEvent, window, cx| {
                                        workspace.toggle_insert_null(index, window, cx)
                                    },
                                )),
                        ),
                )
                .child(
                    div()
                        .relative()
                        .child(Textarea::new(&field.input).small())
                        .children(
                            field
                                .date_card
                                .as_ref()
                                .filter(|card| {
                                    form.typing == Some(index) && card.read(cx).is_shown()
                                })
                                .map(|card| crate::date_card::under_input(card, &t, cx)),
                        )
                        .children(
                            field
                                .choices
                                .as_ref()
                                .filter(|choices| form.typing == Some(index) && choices.is_shown())
                                .map(|choices| {
                                    let pick =
                                        cx.listener(move |workspace, nth: &usize, window, cx| {
                                            workspace.pick_insert_choice(
                                                index,
                                                Some(*nth),
                                                window,
                                                cx,
                                            );
                                        });
                                    crate::choices::list(
                                        choices,
                                        layout::chrome(layout::TEXT_SM),
                                        &t,
                                        pick,
                                    )
                                }),
                        )
                        // Captured: the input would move its caret on `up` and
                        // `down`, and Enter would otherwise be its own.
                        .capture_action(cx.listener(move |workspace, _: &input::MoveUp, _, cx| {
                            if workspace.step_insert_choice(index, -1, cx) {
                                cx.stop_propagation();
                            }
                        }))
                        .capture_action(cx.listener(
                            move |workspace, _: &input::MoveDown, _, cx| {
                                if workspace.step_insert_choice(index, 1, cx) {
                                    cx.stop_propagation();
                                }
                            },
                        ))
                        .capture_action(cx.listener(
                            move |workspace, enter: &input::Enter, window, cx| {
                                // `shift-enter` stays a newline.
                                if enter.shift {
                                    return;
                                }
                                if workspace.pick_insert_choice(index, None, window, cx) {
                                    cx.stop_propagation();
                                }
                            },
                        )),
                )
                .into_any_element()
        })
        .collect();

    let cancel_workspace = cx.entity().downgrade();
    let review_workspace = cancel_workspace.clone();
    // Only where it holds for every field: MongoDB leaves an emptied field
    // out, and Redis one that is not text.
    let hint = if form.fields.iter().all(|field| field.sends_empty) {
        crate::i18n::t("views.default_leaves_a_column_out_so_it")
    } else {
        crate::i18n::t("views.default_leaves_a_column_out_so_it_2")
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_MD))
        .p(px(layout::SPACE_MD))
        .child(section_label(t, crate::i18n::t("toolbar.insert")))
        // The one line that says what an empty field means, because the
        // three-way rule is invisible otherwise.
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_faint)
                .child(hint),
        )
        .child(
            div()
                .id("new-row-fields")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .smooth_scroll(&smooth_scoped("new-row-fields", scope, cx))
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_MD))
                .children(fields),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(layout::SPACE_SM))
                .child(
                    button(
                        "cancel-new-row",
                        crate::i18n::t("menu.cancel"),
                        Tone::Quiet,
                        Control::Standard,
                        t,
                    )
                    .on_click(move |_, _, cx| {
                        _ = cancel_workspace.update(cx, |workspace, cx| {
                            workspace.close_new_row(cx);
                        });
                    }),
                )
                .child(
                    button(
                        "review-new-row",
                        engine.review_label(),
                        Tone::Primary,
                        Control::Standard,
                        t,
                    )
                    .on_click(move |_, window, cx| {
                        _ = review_workspace.update(cx, |workspace, cx| {
                            workspace.confirm_new_row(window, cx);
                        });
                    }),
                ),
        )
        .into_any_element()
}

fn render_routine(
    tab: &ObjectTab,
    scope: &str,
    bottom_corners: gpui::Corners<gpui::Pixels>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let code = fonts(cx).editor.clone();
    let ObjectBody::Routine(OpenRoutine {
        routine,
        definition,
    }) = &tab.body
    else {
        return div().into_any_element();
    };
    let kind = match routine.kind {
        RoutineKind::Function => crate::i18n::t("views.function"),
        RoutineKind::Procedure => crate::i18n::t("views.procedure"),
    };

    let workspace = cx.entity().downgrade();
    let name = routine.name.clone();
    let copied = match definition {
        DdlText::Ready(text) => text.clone(),
        DdlText::Loading | DdlText::Failed(_) => String::new(),
    };
    let shown = match definition {
        DdlText::Loading => div()
            .text_color(t.text_muted)
            .child(crate::i18n::t("views.reading_the_definition")),
        DdlText::Failed(message) => div()
            .debug_selector(|| "routine-failed".into())
            .text_color(t.danger)
            .child(message.clone()),
        DdlText::Ready(text) => div().font_family(code).child(text.clone()),
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(t.panel_glass())
        .rounded_bl(bottom_corners.bottom_left)
        .rounded_br(bottom_corners.bottom_right)
        .child(
            div()
                .p(px(layout::SPACE_LG))
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_SM))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_size(px(layout::chrome(layout::TEXT_LG)))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{}.{}", tab.schema, tab.name)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_LG))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(kind)
                        .child(crate::i18n::tf(
                            "views.language",
                            &[("routine_language", &routine.language)],
                        ))
                        .children((!routine.result_type.is_empty()).then(|| {
                            div().child(crate::i18n::tf(
                                "views.returns",
                                &[("routine_result_type", &routine.result_type)],
                            ))
                        }))
                        .child(
                            button(
                                "copy-routine",
                                crate::i18n::t("result_grid.copy"),
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(|| "copy-routine".into())
                            .disabled(copied.is_empty())
                            .on_click(move |_, _, cx| {
                                _ = workspace.update(cx, |workspace, cx| {
                                    workspace.copy_routine_definition(&name, copied.clone(), cx);
                                });
                            }),
                        ),
                ),
        )
        .child(
            div()
                .id("routine-definition")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .smooth_scroll(&smooth_scoped("routine-definition", scope, cx))
                .p(px(layout::SPACE_LG))
                .child(shown),
        )
        .into_any_element()
}

/// How long a sent cancel may go unanswered before the button stops claiming
/// it is cancelling and admits it is the server that has not replied.
const CANCEL_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

fn clock(elapsed: std::time::Duration) -> String {
    let seconds = elapsed.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A capture for a library key that steps the row: picked cells leave the
/// library no row to step from, so it gets the ring's first. Not stopped, so
/// the library then steps it. The grid's own keys only, not a menu's over it.
fn ring_to_library_first<A: gpui::Action>(
    results: &Entity<TableState<ResultGrid>>,
) -> impl Fn(&A, &mut Window, &mut App) + 'static {
    let results = results.clone();
    move |_, window, cx| {
        results.update(cx, |table, cx| {
            if table.focus_handle(cx).is_focused(window) {
                result_grid::ring_to_library(table, cx);
            }
        })
    }
}

/// The results plane: the brightest tone, because the data is the point.
///
/// A short status is centred and set in the app face -- it is a sentence
/// about the pane, not query output. An error keeps the editor's monospace
/// and the left edge, because it quotes the server and gets read against the
/// SQL above it. The grid and every message are alternatives, not layers: a
/// full-size message beside a full-size table gets pushed off the pane
/// entirely.
///
/// `query_tab` is the buffer's tab, and `None` for an object tab's preview,
/// which has no buffer.
#[allow(clippy::too_many_arguments)]
fn render_results(
    group: Option<&crate::session::Pane>,
    mirrored: bool,
    engine: Engine,
    // A failure on a connection that is gone is answered by reconnecting,
    // not by editing the statement.
    disconnected: bool,
    query: &QueryState,
    results: &Entity<TableState<ResultGrid>>,
    query_tab: Option<&QueryTab>,
    idle: Option<AnyElement>,
    session: &Session,
    folded: bool,
    editing: bool,
    split: &Entity<ResizableState>,
    row_panel: Option<&RowPanel>,
    form: Option<&InsertForm>,
    // The chord that pastes, when an empty table should say rows can be
    // brought in: one that takes imports, in a mode that writes them.
    import_invite: Option<String>,
    key_tree: Option<(u64, &crate::key_tree::KeyTreeState, &gpui::FocusHandle)>,
    scope: &str,
    bottom_corners: gpui::Corners<gpui::Pixels>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let live = results;
    let preview;
    let preview_scope;
    let (results, scope) = if let Some(group) = group.filter(|_| row_panel.is_none() && mirrored) {
        preview_scope = format!("{scope}-preview-{}", group.id);
        preview = window.use_keyed_state(preview_scope.clone(), cx, |window, cx| {
            TableState::new(ResultGrid::empty(), window, cx)
        });
        let grid = results.read(cx).delegate().preview();
        preview.update(cx, |table, cx| {
            *table.delegate_mut() = grid;
            table.refresh(cx);
        });
        if results.read(cx).delegate().streamed_set().is_some() {
            // The table needs its rows only through paint. Holding the Arc
            // until the next render would force append_rows to copy every
            // preceding batch when the worker next delivers rows.
            let frame = preview.clone();
            window.defer(cx, move |_, cx| {
                frame.update(cx, |table, cx| {
                    *table.delegate_mut() = ResultGrid::empty();
                    table.refresh(cx);
                });
            });
        }
        (&preview, preview_scope.as_str())
    } else {
        (results, scope)
    };
    if let Some(group) = group {
        group.show_grid(live, results, mirrored, cx);
    }
    let grid = results.read(cx).delegate();
    let shown = if row_panel.is_some() {
        session.shown_view(cx)
    } else {
        ResultView::Table
    };
    // The switch between the views sits on the bar above (`result_view_tabs`).
    let (json, map) = match shown {
        ResultView::Json if let Some(json) = session.json_results() => {
            // Explain leaves Data in the grid but takes over its status line.
            let result = grid.result();
            let capped =
                result.capped_from.is_some() || result.stopped == Some(db::Stopped::AtLimit);
            let controls = control_row()
                .border_b_1()
                .border_color(t.border)
                .child(div().flex_1())
                .when(
                    matches!(query, QueryState::Explained { .. }) && capped,
                    |bar| {
                        bar.child(
                            div()
                                .text_color(t.text_faint)
                                .debug_selector(|| "json-row-limit".into())
                                .child(crate::i18n::t("views.row_limit_reached")),
                        )
                    },
                );
            let json = (
                json.pane.clone(),
                render_json_results(results, json, controls, window, cx),
            );
            (Some(json), None)
        }
        ResultView::Map => {
            let (_, pane) = crate::workspace::render_result_map(session, results, t, cx);
            (None, Some(pane.into_any_element()))
        }
        _ => (None, None),
    };
    let pane = div().flex_1().min_h_0();
    let pane = match json {
        None if shown == ResultView::Chart => pane.child(crate::workspace::render_chart(
            session,
            results.read(cx).delegate(),
            t,
            cx,
        )),
        None if shown == ResultView::Compare => {
            let current = results.read(cx).delegate().shared_result();
            pane.child(crate::workspace::render_comparison(session, current, t, cx))
        }
        Some((focus, json)) => pane.track_focus(&focus).child(json),
        None => pane.child(render_result_body(
            engine,
            disconnected,
            query,
            results,
            query_tab,
            idle,
            folded,
            editing,
            split,
            row_panel,
            form,
            import_invite,
            key_tree,
            map,
            scope,
            window,
            cx,
        )),
    };
    div()
        .size_full()
        .min_h_0()
        .bg(t.data_glass())
        .rounded_bl(bottom_corners.bottom_left)
        .rounded_br(bottom_corners.bottom_right)
        .flex()
        .flex_col()
        .children(query_tab.and_then(|tab| result_switcher(tab, cx)))
        .child(pane)
        .into_any_element()
}

/// The view switch for the result in front, on the bar above
/// the pane rather than over the rows, which it pushed down as it appeared.
/// The map takes no keys, so the switch holds the keyboard for it, with the
/// map's own controls beside it.
fn result_view_tabs(session: &Session, cx: &mut Context<Workspace>) -> Option<AnyElement> {
    if !session.offers_result_views(cx) {
        return None;
    }
    let t = *theme(cx);
    let shown = session.shown_view(cx);
    let tabs = ResultView::ALL
        .into_iter()
        .filter(|view| session.offers(*view, cx))
        .map(|view| {
            let blocked = session.view_blocked(view, cx);
            let selector = match view {
                ResultView::Table => "table-results",
                ResultView::Json => "json-results",
                ResultView::Chart => "chart-results",
                ResultView::Map => "map-results",
                ResultView::Compare => "compare-results",
            }
            .to_string();
            choice_button(selector.clone(), view.label(), shown == view, t, cx)
                .accessibility_label(crate::i18n::tf(
                    "views.show_results",
                    &[("view_phrase", &(view.phrase()))],
                ))
                .debug_selector(move || selector)
                .disabled(blocked.is_some())
                .when_some(blocked, |button, why| button.tooltip(why))
                .on_click(cx.listener(move |workspace, _, window, cx| {
                    workspace.set_result_view(view, window, cx);
                }))
        })
        .collect::<Vec<_>>();
    // ponytail: the map's column picker shares the bar, which neither wraps
    // nor clips, so several long geometry column names in a narrow window
    // push the bar's right end off screen. A menu in place of the buttons
    // past two columns is the upgrade.
    let chrome = (shown == ResultView::Map)
        .then(|| session.active_results())
        .flatten()
        .map(|results| crate::workspace::render_result_map(session, results, t, cx).0);
    Some(
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .track_focus(&session.view_focus)
            .children(tabs)
            .children(chrome)
            .into_any_element(),
    )
}

pub(crate) struct JsonResults {
    pub(crate) editor: Entity<EditorState>,
    /// The pane around the editor and its bar, so a run that hides it can
    /// tell the keyboard was in it.
    pub(crate) pane: gpui::FocusHandle,
    /// The result the editor is being given, by its grid's fetched revision.
    revision: Rc<Cell<Option<(u64, u64)>>>,
    /// How many rows of how many the editor holds, once that result's
    /// preview has been written into it; `None` while it is being written.
    shown: Rc<Cell<Option<(usize, usize)>>>,
    /// The preview being written. Replacing it drops the one a newer result
    /// has made stale.
    writing: RefCell<Option<Task<()>>>,
}

/// The Copy JSON being written, app-wide. A click on the result already being
/// written joins it rather than writing the array again; a click on any other
/// result replaces it, so only the latest click reaches the clipboard, and the
/// write it replaced is dropped.
#[derive(Default)]
struct JsonCopy {
    /// The window, grid and fetched revision being written.
    asked: Option<(gpui::WindowId, gpui::EntityId, (u64, u64))>,
    clicks: Arc<AtomicU64>,
    writing: Option<Task<()>>,
}

impl gpui::Global for JsonCopy {}

// A selection copied or cut while a large array is still being written wins.
fn copy_editor_selection<A: gpui::Action>(
    editor: &Entity<EditorState>,
) -> impl Fn(&A, &mut Window, &mut App) + 'static {
    let editor = editor.clone();
    move |_, _, cx| {
        if cx.has_global::<JsonCopy>() && editor.read(cx).is_copyable() {
            cx.global_mut::<JsonCopy>().next_click();
        }
    }
}

/// A later copy from any view supersedes the array still being formatted.
pub(crate) fn copy_to_clipboard(item: ClipboardItem, cx: &mut App) {
    if cx.has_global::<JsonCopy>() {
        cx.global_mut::<JsonCopy>().next_click();
    }
    cx.write_to_clipboard(item);
}

/// The system clipboard as arboard holds it, for a copy as HTML. Kept for the
/// app's life: on X11 the copy is served from this process, and arboard stops
/// serving it once the last handle is dropped.
#[derive(Default)]
struct HtmlClipboard {
    #[cfg_attr(test, allow(dead_code))]
    clipboard: Option<arboard::Clipboard>,
    /// The last copy as HTML and the rows it was rendered from, which the
    /// system clipboard has no room for beside the HTML: a paste back takes
    /// them while the clipboard still holds that markup ([`read_clipboard`]).
    copied: Option<(String, String)>,
    /// What a test copied as HTML, where the real clipboard is left alone.
    #[cfg(test)]
    written: Option<String>,
}

impl gpui::Global for HtmlClipboard {}

/// What `copied` holds on the clipboard: its item, and for a table its text as
/// HTML too, the same markup a text editor pastes. `Err` says it did not go
/// as HTML and the item went alone, through GPUI as every other copy does.
pub(crate) fn put_on_clipboard(copied: result_grid::Copied, cx: &mut App) -> Result<(), String> {
    if !copied.html {
        copy_to_clipboard(copied.item, cx);
        return Ok(());
    }
    let html = copied.item.text().unwrap_or_default();
    let rows = copied.item.metadata().cloned();
    match write_html(html.clone(), html.clone(), cx) {
        Ok(()) => {
            if cx.has_global::<JsonCopy>() {
                cx.global_mut::<JsonCopy>().next_click();
            }
            cx.default_global::<HtmlClipboard>().copied = rows.map(|rows| (html, rows));
            Ok(())
        }
        Err(error) => {
            tracing::debug!(%error, "the clipboard refused HTML");
            cx.default_global::<HtmlClipboard>().copied = None;
            copy_to_clipboard(copied.item, cx);
            Err(crate::i18n::tf(
                "views.copied_the_html_as_text_the_clipboard",
                &[("error", &error)],
            ))
        }
    }
}

#[cfg(not(test))]
fn write_html(html: String, text: String, cx: &mut App) -> Result<(), arboard::Error> {
    let held = &mut cx.default_global::<HtmlClipboard>().clipboard;
    let clipboard = match held {
        Some(clipboard) => clipboard,
        None => held.insert(arboard::Clipboard::new()?),
    };
    clipboard.set().html(html, Some(text))
}

#[cfg(test)]
fn write_html(html: String, text: String, cx: &mut App) -> Result<(), arboard::Error> {
    cx.default_global::<HtmlClipboard>().written = Some(html);
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    Ok(())
}

/// The clipboard's text and the rows a copy from DBDelve carried beside it:
/// GPUI's own, or a copy as HTML's, which went through arboard without them.
pub(crate) fn read_clipboard(cx: &App) -> Option<(String, Option<String>)> {
    let item = cx.read_from_clipboard()?;
    let text = item.text()?;
    let rows = item
        .entries()
        .iter()
        .find_map(|entry| match entry {
            gpui::ClipboardEntry::String(string) => string.metadata.clone(),
            _ => None,
        })
        .or_else(|| {
            cx.try_global::<HtmlClipboard>()
                .and_then(|held| held.copied.as_ref())
                .filter(|(html, _)| *html == text)
                .map(|(_, rows)| rows.clone())
        });
    Some((text, rows))
}

/// The HTML the last copy as HTML wrote, in a test.
#[cfg(test)]
pub(crate) fn copied_html(cx: &App) -> Option<String> {
    cx.try_global::<HtmlClipboard>()
        .and_then(|held| held.written.clone())
}

/// Reading DDL or formatting an import can finish after a newer Copy JSON.
pub(crate) fn copy_when_ready(cx: &mut App) -> impl FnOnce(String, &mut App) -> bool + 'static {
    let click = cx.default_global::<JsonCopy>().next_click();
    move |text, cx| {
        if cx.global::<JsonCopy>().clicks.load(Ordering::Relaxed) != click {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }
}

pub(crate) fn cancel_json_copy_on_deactivation(window: &Window, cx: &mut App) {
    // A trip to another app can change the clipboard even if the user is back
    // by the time the array finishes.
    if !window.is_window_active()
        && cx.has_global::<JsonCopy>()
        && cx
            .global::<JsonCopy>()
            .asked
            .is_some_and(|(owner, _, _)| owner == window.window_handle().window_id())
    {
        cx.global_mut::<JsonCopy>().next_click();
    }
}

impl JsonCopy {
    /// The click to start writing for, or `None` when that result is
    /// already being written.
    fn ask(&mut self, result: (gpui::WindowId, gpui::EntityId, (u64, u64))) -> Option<u64> {
        if self.asked == Some(result) {
            return None;
        }
        let click = self.next_click();
        self.asked = Some(result);
        Some(click)
    }

    fn next_click(&mut self) -> u64 {
        self.asked = None;
        self.writing = None;
        self.clicks.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Whether `click`'s write is still the latest, which it stops being once
    /// it has landed.
    fn finish(&mut self, click: u64) -> bool {
        let latest = self.clicks.load(Ordering::Relaxed) == click && self.asked.is_some();
        if latest {
            self.asked = None;
        }
        latest
    }
}

impl JsonResults {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("json")
                .line_number(true)
                .folding(false)
                // Wrapping lays out the whole document on the main thread
                // whenever the width changes, not only the lines in view.
                .soft_wrap(false);
            state.set_readonly(true, cx);
            state
        });
        Self {
            editor,
            pane: cx.focus_handle(),
            revision: Rc::default(),
            shown: Rc::default(),
            writing: RefCell::default(),
        }
    }
}

fn render_json_results(
    results: &Entity<TableState<ResultGrid>>,
    json: &JsonResults,
    controls: Div,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let grid = results.read(cx).delegate();
    let revision = Some(grid.fetched_revision());
    let warning = grid.json_copy_warning();
    if json.revision.get() != revision {
        // The editor stays mounted, emptied rather than left showing the rows
        // it no longer stands for, so whatever in it holds focus keeps it.
        json.revision.set(revision);
        json.shown.set(None);
        let rows = grid.json_snapshot();
        json.editor
            .update(cx, |editor, cx| editor.set_value("", window, cx));
        let preview = cx
            .background_executor()
            .spawn(async move { rows.preview(result_grid::JSON_PREVIEW_BYTES) });
        let (editor, asked, shown) = (
            json.editor.downgrade(),
            json.revision.clone(),
            json.shown.clone(),
        );
        let writing = cx.spawn_in(window, async move |workspace, cx| {
            let preview = preview.await;
            if asked.get() != revision {
                return;
            }
            _ = workspace.update_in(cx, |_, window, cx| {
                let Some(editor) = editor.upgrade() else {
                    return;
                };
                editor.update(cx, |editor, cx| editor.set_value(preview.text, window, cx));
                shown.set(Some((preview.shown, preview.total)));
                cx.notify();
            });
        });
        *json.writing.borrow_mut() = Some(writing);
    }
    let status = match json.shown.get() {
        None => Some((
            "json-formatting",
            crate::i18n::t("views.formatting_json").to_string(),
        )),
        Some((0, 1)) => Some((
            "json-row-too-large",
            crate::i18n::t("views.the_row_is_too_large_to_show").to_string(),
        )),
        Some((0, total)) if total > 0 => Some((
            "json-row-too-large",
            crate::i18n::tf(
                "views.the_first_row_is_too_large_to",
                &[("value1", &(group_thousands(total as u64)))],
            ),
        )),
        Some((shown, total)) if shown < total => Some((
            "json-preview-cut",
            crate::i18n::tf(
                "views.showing_of_rows_copy_json_copies_all",
                &[
                    ("value1", &(group_thousands(shown as u64))),
                    ("value2", &(group_thousands(total as u64))),
                ],
            ),
        )),
        Some(_) => None,
    };
    let editor = json.editor.downgrade();
    let copied = results.downgrade();
    div()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        // Result switching treats keyboard focus anywhere in this pane as
        // focus in the current result.
        .track_focus(&results.focus_handle(cx))
        .debug_selector(|| "json-result-pane".into())
        .child(
            controls.child(
                button(
                    "copy-json-results",
                    crate::i18n::t("views.copy_json"),
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .accessibility_label(crate::i18n::t("views.copy_json"))
                .debug_selector(|| "copy-json-results".into())
                .on_click(move |_, window, cx| {
                    // The editor holds a preview, so the array is written
                    // again from the grid, whole and off the main thread.
                    let Some(results) = copied.upgrade() else {
                        return;
                    };
                    let grid = results.read(cx).delegate();
                    let clicked_in = window.window_handle();
                    let asked = (
                        clicked_in.window_id(),
                        results.entity_id(),
                        grid.fetched_revision(),
                    );
                    let rows = grid.json_snapshot();
                    if let Some(click) = cx.default_global::<JsonCopy>().ask(asked) {
                        let clicks = Arc::clone(&cx.global::<JsonCopy>().clicks);
                        let all = cx.background_executor().spawn(async move {
                            rows.all_while(|| clicks.load(Ordering::Relaxed) == click)
                        });
                        let was_active = window.is_window_active();
                        let writing = cx.spawn(async move |cx| {
                            let Some(all) = all.await else { return };
                            cx.update(|cx| {
                                // Landing after the user has moved to another
                                // window or app, it would overwrite whatever
                                // they copied there since. Asked rather than
                                // read off the clipboard, which can be anything
                                // of any size.
                                let active = clicked_in
                                    .update(cx, |_, window, _| window.is_window_active())
                                    .unwrap_or(false);
                                let moved = (was_active && !active)
                                    || cx.active_window().is_some_and(|front| front != clicked_in);
                                if cx.global_mut::<JsonCopy>().finish(click) && !moved {
                                    cx.write_to_clipboard(ClipboardItem::new_string(all));
                                }
                            });
                        });
                        cx.global_mut::<JsonCopy>().writing = Some(writing);
                    }
                    if let Some(editor) = editor.upgrade() {
                        editor.focus_handle(cx).focus(window, cx);
                    }
                }),
            ),
        )
        .children(warning.map(|text| {
            div()
                .flex_shrink_0()
                .px(px(layout::SPACE_SM))
                .pb(px(layout::SPACE_XS))
                .text_color(t.text)
                .debug_selector(|| "json-copy-warning".into())
                .child(text)
        }))
        .children(status.map(|(selector, text)| {
            div()
                .flex_shrink_0()
                .px(px(layout::SPACE_SM))
                .pb(px(layout::SPACE_XS))
                .text_color(t.text_faint)
                .debug_selector(move || selector.into())
                .child(text)
        }))
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .debug_selector(|| "json-array-scroll".into())
                .capture_action(copy_editor_selection::<input::Copy>(&json.editor))
                .child(
                    Editor::new(&json.editor)
                        .h_full()
                        .appearance(false)
                        .bordered(false)
                        .readonly(true)
                        .aria_label(crate::i18n::t("views.json_results"))
                        .font_family(fonts(cx).editor.clone())
                        .text_size(px(layout::grid(layout::BODY_FONT_SIZE))),
                ),
        )
        .into_any_element()
}

/// Keep the shortcut in sync with remapped and unbound Run commands.
fn idle_results(bindings: &HashMap<String, String>, cx: &mut Context<Workspace>) -> AnyElement {
    let t = *theme(cx);
    div()
        .flex()
        .flex_wrap()
        .justify_center()
        .items_center()
        .gap(px(layout::SPACE_MD))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text_muted)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .when_some(chord_for("run_query", bindings), |row, chord| {
                    row.child(keycaps(&chord, t))
                })
                .child(crate::i18n::t(
                    "views.run_the_selection_or_current_statement",
                )),
        )
        .child(
            icon_label_button(
                "idle-history",
                icon::HISTORY,
                crate::i18n::t("views.query_history"),
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .debug_selector(|| "idle-history".into())
            .on_click(cx.listener(|workspace, _, window, cx| {
                workspace.open_palette(
                    crate::PaletteMode::Search(crate::Scope::History),
                    window,
                    cx,
                );
            })),
        )
        .into_any_element()
}

/// What the pane says of a run that left no rows to show. An engine that names
/// its columns before the first row ends a cancelled read here, not as an error.
fn empty_outcome(cancelled: bool, rows_affected: Option<u64>) -> String {
    match rows_affected {
        _ if cancelled => crate::i18n::t("views.cancelled_before_any_rows_arrived").into(),
        Some(rows) => crate::i18n::tf("views.query_completed_server_row_count", &[("rows", &rows)]),
        None => crate::i18n::t("views.query_completed").into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_result_body(
    engine: Engine,
    disconnected: bool,
    query: &QueryState,
    results: &Entity<TableState<ResultGrid>>,
    query_tab: Option<&QueryTab>,
    idle: Option<AnyElement>,
    folded: bool,
    editing: bool,
    split: &Entity<ResizableState>,
    row_panel: Option<&RowPanel>,
    form: Option<&InsertForm>,
    import_invite: Option<String>,
    key_tree: Option<(u64, &crate::key_tree::KeyTreeState, &gpui::FocusHandle)>,
    map: Option<AnyElement>,
    scope: &str,
    window: &Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    // The map shows the rows as fetched; Edit is the table's.
    let edit = map.is_none().then_some(editing);
    let t = *theme(cx);
    let grid = fonts(cx).grid.clone();
    let centered = |child: AnyElement| {
        div()
            .size_full()
            .p(px(layout::SPACE_LG))
            .flex()
            .items_center()
            .justify_center()
            .child(child)
            .into_any_element()
    };
    let quiet_line = |line: String| {
        div()
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_muted)
            .child(line)
            .into_any_element()
    };
    // A refresh leaves the old rows readable. Only the status bar shows
    // progress once there are rows on screen.
    let has_rows = results.read(cx).delegate().rows_count(cx) > 0;

    // The two loading states, overlaid on the grid rather than replacing it
    // (below). Opening a tab focuses the grid before its first result lands,
    // and a `message` that replaces it unmounts the very element that focus
    // handle names -- the window is left with a focused handle no element
    // tracks, and no dispatch path for anything, `secondary-w` included.
    let loading = match query {
        QueryState::Idle if query_tab.is_none() && !has_rows => Some(centered(quiet_line(
            crate::i18n::t("views.waiting_for_preview").into(),
        ))),
        QueryState::Running { .. } if !has_rows => render_running(query, None, cx).map(centered),
        _ => None,
    };

    // The run's messages stand in for the selected result, form and inspector
    // included: both describe rows that are not on screen.
    let run_messages = query_tab.filter(|tab| tab.messages_shown()).map(|tab| {
        let said = tab.messages();
        render_messages(&said, None, "run-messages", scope, cx)
    });
    let message = match query {
        _ if run_messages.is_some() => run_messages,
        QueryState::Idle => idle.map(centered),
        QueryState::Failed(error) => {
            let at = query_tab
                .and_then(|tab| error_in_buffer(tab, cx))
                .map(|(at, _)| at);
            let position = match (at, error.position) {
                (None, Some(position)) => {
                    crate::i18n::tf("views.at_byte", &[("position", &position)])
                }
                _ => String::new(),
            };
            let jump = at.map(|at| {
                crate::i18n::tf(
                    "views.go_to_line_column",
                    &[
                        ("at_line_1", &(at.line + 1)),
                        ("at_character_1", &(at.character + 1)),
                    ],
                )
            });
            Some(render_query_error(
                &error.message,
                &position,
                jump,
                scope,
                disconnected,
                cx,
            ))
        }
        // A restored snapshot written before it kept a row count is `Complete`
        // over zero rows it can nonetheless show, so the count alone cannot
        // decide this.
        QueryState::Complete {
            rows,
            rows_affected,
            messages,
            ..
        } if *rows == 0 && !has_rows => {
            let cancelled =
                results.read(cx).delegate().result().stopped == Some(db::Stopped::Cancelled);
            let line = quiet_line(empty_outcome(cancelled, *rows_affected));
            // An empty table asks for rows; a read stopped early never said
            // the table was empty.
            let line = match import_invite.filter(|_| !cancelled) {
                None => line,
                Some(chord) => div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .child(line)
                    .child(import_invite_line(&chord, t, cx))
                    .into_any_element(),
            };
            Some(match messages.is_empty() {
                true => centered(line),
                // Read top to bottom like the log it is, the outcome last,
                // where it would have been printed.
                false => render_messages(
                    &[Said {
                        index: 0,
                        sql: "",
                        messages,
                    }],
                    Some(line),
                    "result-messages",
                    scope,
                    cx,
                ),
            })
        }
        _ => None,
    };

    let mut max_width = px(layout::INSPECTOR_MAX_WIDTH);
    let mut body = div().size_full().flex().min_h_0().relative().when(
        results.read(cx).delegate().column_picker_open,
        |body| {
            body.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(column_picker(results, t)),
            )
        },
    );
    if let Some(panel) = row_panel {
        let available = panel.reveal.available.clone();
        if available.get() > px(0.) {
            max_width = (available.get() - gpui_base::PANEL_MIN_SIZE)
                .clamp(px(layout::INSPECTOR_MIN_WIDTH), max_width);
        }
        body = body.on_prepaint(move |bounds, _, _| available.set(bounds.size.width));
    }
    let mut bar_opacity = 1.;
    let reveal = row_panel
        .filter(|_| form.is_none() && !query_tab.is_some_and(QueryTab::messages_shown))
        .map(|panel| {
            let width = split
                .read(cx)
                .sizes()
                .get(1)
                .copied()
                .filter(|width| *width > px(0.))
                .unwrap_or(px(layout::INSPECTOR_WIDTH))
                .clamp(px(layout::INSPECTOR_MIN_WIDTH), max_width);
            let grid = results.read(cx).delegate();
            let closing = folded || grid.selected_row().is_none();
            let (row, fraction, opacity) = panel.reveal.sample(
                results.read(cx),
                folded,
                width,
                edit == Some(true),
                window,
                cx,
            );
            bar_opacity = opacity;
            (panel, width, row, fraction, closing)
        });

    // Values are read by comparing them down a column, which only lines up in
    // a monospaced face -- and the header inherits it, so the heading of a
    // column sits in the same rhythm as its values. The library's table sets
    // no family of its own, so this is where the cells and their headings get
    // theirs.
    let grid = div()
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .child({
            results.update(cx, result_grid::fit_to_face);
            let rows_scroll = smooth_for(
                "results",
                scope,
                results.read(cx).vertical_scroll_handle.clone(),
                results.read(cx).horizontal_scroll_handle.clone(),
                cx,
            );
            div()
                .id("results")
                .smooth_scroll(&rows_scroll)
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .font_family(grid)
                .text_size(px(layout::grid(layout::BODY_FONT_SIZE)))
                // The grid's own delegate has no key hook and the
                // focused element is the table root, so `enter` is
                // caught here on its way out of the Table context.
                .on_action(cx.listener(Workspace::edit_cell))
                .on_action(cx.listener(Workspace::copy_cell))
                .on_action(cx.listener(Workspace::copy_selection))
                // Captured, so the ring steps before the library's own
                // handler steps from its stale column.
                .capture_action({
                    let results = results.clone();
                    move |_: &SelectNextColumn, window, cx| {
                        results.update(cx, |table, cx| result_grid::step_col(table, 1, window, cx))
                    }
                })
                .capture_action({
                    let results = results.clone();
                    move |_: &SelectPrevColumn, window, cx| {
                        results.update(cx, |table, cx| result_grid::step_col(table, -1, window, cx))
                    }
                })
                .capture_action(ring_to_library_first::<SelectDown>(results))
                .capture_action(ring_to_library_first::<SelectUp>(results))
                .capture_action(ring_to_library_first::<SelectPageDown>(results))
                .capture_action(ring_to_library_first::<SelectPageUp>(results))
                .on_action(cx.listener(Workspace::hide_column))
                .on_action(cx.listener(Workspace::toggle_pin_column))
                .on_action(cx.listener(Workspace::show_all_columns))
                .on_action(cx.listener(Workspace::copy_row))
                .on_action(cx.listener(Workspace::copy_rows))
                .on_action(cx.listener(Workspace::copy_results))
                .on_action(cx.listener(Workspace::set_null))
                .on_action(cx.listener(Workspace::set_empty))
                .on_action(cx.listener(Workspace::set_default))
                .on_action(cx.listener(Workspace::revert_cell))
                .on_action(cx.listener(Workspace::request_write_mode))
                .on_action(cx.listener(Workspace::refuse_edit))
                .on_action(cx.listener(Workspace::step_past_edge))
                .on_action(cx.listener(Workspace::delete_row))
                .on_action(cx.listener(Workspace::follow_foreign_key))
                .on_action(cx.listener(Workspace::open_reference))
                .on_action(cx.listener(Workspace::show_references))
                // The library's medium row, held in proportion to the grid's text.
                .child(
                    DataTable::new(results)
                        .horizontal_scrollbar_opacity(bar_opacity)
                        // The active cell's ring is where the keyboard is; a
                        // second ring around the whole grid says nothing more.
                        .focus_ring(false)
                        .bordered(false)
                        .stripe(false)
                        .with_size(gpui_component::Size::Size(px(layout::grid(
                            gpui_component::Size::Medium.table_row_height().into(),
                        )))),
                )
                .on_prepaint({
                    let (results, rows_scroll) = (results.clone(), rows_scroll.clone());
                    move |_, window, cx| {
                        if let Some(x) = results.update(cx, result_grid::keep_active_in_view) {
                            rows_scroll.glide_across(x, window, cx);
                        }
                    }
                })
        })
        .into_any_element();

    let content = match message {
        // Holding the grid's handle in its place: a table opened empty was
        // given the keyboard as it opened, and a handle no element tracks
        // leaves the window with no dispatch path at all. Its context too, or
        // `cmd-v`, the way rows reach an empty table, would find no binding.
        Some(message) => div()
            .key_context("DataTable")
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .min_w_0()
            .track_focus(&results.focus_handle(cx))
            .debug_selector(|| "empty-results".into())
            .child(message)
            .into_any_element(),
        None => match loading {
            // A child rather than replacing the grid: it must stay mounted
            // for the focus a fresh tab put on it, `secondary-w` included --
            // see the comment above `loading`.
            Some(overlay) => div()
                .relative()
                .size_full()
                .min_h_0()
                .min_w_0()
                .child(grid)
                .child(
                    // Pinned to the corner: a `div` is block layout, which puts
                    // an absolute child with no insets where it would have
                    // flowed -- below the full-height grid, out of sight.
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        // Without this a header click reaches the grid
                        // mounted underneath -- empty or stale, since this is
                        // exactly the state a run has not replaced it yet.
                        // The overlay's own Cancel button still works: this
                        // only stops a click from reaching past the overlay,
                        // never from landing on it.
                        .occlude()
                        .child(overlay),
                )
                .into_any_element(),
            None => match (map, key_tree) {
                (Some(map), _) => map,
                (None, Some((tab_id, kt, focus))) => {
                    render_key_tree(tab_id, results, query, kt, focus, scope, cx)
                }
                (None, None) => grid,
            },
        },
    };

    // The new-row form, or the selected row's inspector, takes a slice beside
    // whatever is occupying the main area -- the grid, a message or a loading
    // overlay -- rather than just the grid, so New row stays usable on an
    // empty table and Delete's refusal is visible after a failed preview.
    // The split is absent while folded. Track available space even then,
    // so a remount after a window resize uses the same width as the reveal.
    let panel = match form {
        _ if query_tab.is_some_and(QueryTab::messages_shown) => None,
        Some(form) => Some((render_new_row_panel(engine, form, scope, cx), false)),
        None => {
            let Some((panel, width, row, fraction, closing)) = reveal else {
                return body.child(content).into_any_element();
            };
            let strip = folded && fraction.is_none();
            let Some(inspector) = row
                .and_then(|row| render_row_inspector(results, row, strip, edit, panel, scope, cx))
            else {
                return body.child(content).into_any_element();
            };
            if let Some(fraction) = fraction {
                if closing {
                    panel.searched.set(false);
                }
                return body
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(content),
                    )
                    .child(
                        crate::workspace::panel_slide::clipped_panel(
                            div()
                                .h_full()
                                .border_l_1()
                                .border_color(t.border)
                                .child(inspector),
                            width,
                            fraction,
                            closing,
                        )
                        .debug_selector(|| "row-panel-slide".into()),
                    )
                    .into_any_element();
            }
            Some((inspector, strip))
        }
    };
    match panel {
        None => body.child(content),
        // Folded, the panel keeps a strip of the edge rather than
        // vanishing: a selected row with nowhere to bring its
        // values back from is a panel the user has lost.
        Some((strip, true)) => body.child(content).child(strip),
        Some((panel, false)) => body.child(
            h_resizable("row-inspector-split")
                .with_state(split)
                .child(resizable_panel().child(content))
                .child(
                    resizable_panel()
                        .size(px(layout::INSPECTOR_WIDTH))
                        .fixed()
                        .size_range(px(layout::INSPECTOR_MIN_WIDTH)..max_width)
                        .child(panel),
                ),
        ),
    }
    .into_any_element()
}

/// One chip per statement of a queue, from the moment it starts: those that
/// have run, the one running, and those still to go, above the result the
/// selected chip is showing. Then, once the server has said anything during
/// the run, one for what it said.
///
/// Only from the second chip: one is nothing to switch between. An ordinary
/// run has no queue, and a chip for its one result only to stand beside its
/// messages.
fn result_switcher(tab: &QueryTab, cx: &mut Context<Workspace>) -> Option<AnyElement> {
    let t = *theme(cx);
    let said = tab.messages();
    let messages_shown = tab.showing_messages && !said.is_empty();
    let mut chips: Vec<AnyElement> = match tab.queue.as_ref() {
        Some(queue) => {
            // The statement in flight is the tab's own slot, not one of
            // `done`, so it is the chip one past the end. Selecting it is what
            // following the run means; any other chip reads a result while
            // that one keeps going.
            let running = queue.awaiting.then(|| {
                let label = tab
                    .ran_from
                    .as_ref()
                    .map(|(_, sql)| query_label(sql))
                    .unwrap_or_default();
                let index = queue.done.len();
                result_chip(
                    tab.id,
                    index,
                    &label,
                    &tab.query,
                    index == queue.showing && !messages_shown,
                    cx,
                )
            });
            let mut chips: Vec<AnyElement> = queue
                .done
                .iter()
                .enumerate()
                .map(|(index, finished)| {
                    result_chip(
                        tab.id,
                        index,
                        &query_label(&finished.sql),
                        tab.state_of(finished),
                        index == queue.showing && !messages_shown,
                        cx,
                    )
                })
                .chain(running)
                .collect();
            for (offset, range) in queue.remaining.iter().enumerate() {
                let index = queue.done.len() + usize::from(queue.awaiting) + offset;
                let label = queue.sql.get(range.clone()).map(query_label);
                chips.push(result_chip(
                    tab.id,
                    index,
                    &label.unwrap_or_default(),
                    &QueryState::Idle,
                    false,
                    cx,
                ));
            }
            chips
        }
        None if !said.is_empty() => {
            // A restored tab no longer knows which statement it ran.
            let label = said
                .first()
                .map(|said| query_label(said.sql))
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| crate::i18n::t("views.result").into());
            vec![result_chip(
                tab.id,
                0,
                &label,
                &tab.query,
                !messages_shown,
                cx,
            )]
        }
        None => return None,
    };
    if !said.is_empty() {
        let count = said.iter().map(|said| said.messages.len()).sum::<usize>();
        let id = tab.id;
        chips.push(
            switcher_chip("messages-chip", messages_shown, false, t)
                .child(crate::i18n::t("views.messages"))
                .child(div().text_color(t.text_faint).child(compact_count(count)))
                .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                    workspace.show_messages(Tab::Query(id), cx);
                }))
                .into_any_element(),
        );
    }
    if chips.len() < 2 {
        return None;
    }

    Some(
        div()
            .id("query-results")
            .h(px(layout::chrome(layout::TAB_HEIGHT)))
            .flex_shrink_0()
            .px(px(layout::SPACE_SM))
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .border_b_1()
            .border_color(t.border)
            // A long queue is scrolled through rather than allowed to push
            // the grid it labels off the pane.
            .overflow_x_scroll()
            .children(chips)
            .into_any_element(),
    )
}

/// A switcher chip's clothes, the row-limit chips': what the result and
/// Messages chips share.
fn switcher_chip(
    id: impl Into<gpui::ElementId>,
    selected: bool,
    queued: bool,
    t: Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .h(px(layout::chrome(24.)))
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .whitespace_nowrap()
        .map(|chip| {
            if selected {
                chip.bg(t.element_active).text_color(t.text)
            } else if queued {
                // Nothing to show yet, so nothing to offer on hover.
                chip.text_color(t.text_faint)
            } else {
                chip.text_color(t.text_muted)
                    .hover(|style| style.bg(t.element_hover))
            }
        })
}

/// One statement of a queue: its place in the queue, what it was, and what
/// it came back with.
fn result_chip(
    id: u64,
    index: usize,
    label: &str,
    state: &QueryState,
    selected: bool,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let queued = matches!(state, QueryState::Idle);
    let (readout, tint) = match state {
        QueryState::Idle => (
            Some(crate::i18n::t("views.queued").to_string()),
            t.text_faint,
        ),
        QueryState::Running { .. } => (
            Some(crate::i18n::t("views.running_2").to_string()),
            t.text_muted,
        ),
        QueryState::Complete { rows, .. } => (Some(compact_count(*rows)), t.text_faint),
        QueryState::Failed(_) => (
            Some(crate::i18n::t("status.tx_failed").to_string()),
            t.danger,
        ),
        _ => (None, t.text_faint),
    };
    switcher_chip(("queued-result", index), selected, queued, t)
        .child(
            div()
                .text_color(t.text_faint)
                .child(format!("{}.", index + 1)),
        )
        .child(label.to_string())
        .children(readout.map(|readout| div().text_color(tint).child(readout)))
        .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
            let focused_view = workspace.profile().is_some_and(|profile| {
                let session = &profile.session;
                !session.shows_table(cx)
                    && session.active_results().is_some_and(|results| {
                        results.focus_handle(cx).contains_focused(window, cx)
                    })
            });
            workspace.show_queued_result(Tab::Query(id), index, cx);
            if focused_view {
                workspace.focus_shown_result(window, cx);
            }
        }))
        .into_any_element()
}

/// The pane under a run's selectable text: its messages or its error.
///
/// Copy is `Root`'s, which reads the window's selection, and a focused buffer
/// or grid would take the keystroke for a copy of its own first, so a press
/// hands focus to the window's floor, which has no copy of its own.
///
/// `SelectableText` emits its selection's change without asking for a frame,
/// so the highlight would lag the pointer until something else repainted.
/// Hence a frame on every press (a double click's word) and on every move
/// with the button held (a drag).
fn selectable_text_floor<E: InteractiveElement>(pane: E, cx: &mut Context<Workspace>) -> E {
    pane.on_mouse_down(
        MouseButton::Left,
        cx.listener(|workspace, _: &MouseDownEvent, window, cx| {
            workspace.focus.focus(window, cx);
            cx.notify();
        }),
    )
    .on_mouse_move(cx.listener(|_, event: &MouseMoveEvent, _, cx| {
        if event.pressed_button == Some(MouseButton::Left) {
            cx.notify();
        }
    }))
}

/// A failed run's error, selectable and copyable so it can be searched for.
/// Copy takes the server's words alone, without the byte offset DBDelve adds.
fn render_query_error(
    message: &str,
    position: &str,
    jump: Option<String>,
    scope: &str,
    disconnected: bool,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let code = fonts(cx).editor.clone();
    let copied = message.to_string();
    let danger: Hsla = t.danger.into();
    // Keep recovery actions in reach even for a long server diagnostic.
    selectable_text_floor(div(), cx)
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_wrap()
                .items_center()
                .bg(danger.opacity(0.075))
                .border_b_1()
                .border_color(danger.opacity(0.20))
                .px(px(layout::SPACE_MD))
                .py(px(layout::SPACE_XS))
                .gap(px(layout::SPACE_SM))
                .child(
                    icon(icon::INFO)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.danger),
                )
                .child(
                    div()
                        .flex_1()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.danger)
                        .child(if disconnected {
                            crate::i18n::t("views.connection_failed")
                        } else {
                            crate::i18n::t("views.query_failed")
                        }),
                )
                .child(
                    icon_label_button(
                        "copy-error",
                        icon::COPY,
                        crate::i18n::t("views.copy_error"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(|| "copy-error".into())
                    .on_click(move |_, _, cx| {
                        copy_to_clipboard(ClipboardItem::new_string(copied.clone()), cx)
                    }),
                )
                .when_some(jump, |row, label| {
                    row.child(
                        button("jump-to-error", label, Tone::Quiet, Control::Compact, t).on_click(
                            cx.listener(|workspace, _, window, cx| {
                                workspace.jump_to_error(window, cx);
                            }),
                        ),
                    )
                })
                .when(disconnected, |row| {
                    row.child(reconnect_button("reconnect-from-error", t))
                }),
        )
        .child(
            div()
                .id("query-error-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .smooth_scroll(&smooth_scoped("query-error-scroll", scope, cx))
                .p(px(layout::SPACE_MD))
                .font_family(code)
                .text_color(t.text)
                .child(SelectableText::new(
                    "query-error",
                    format!("{message}{position}"),
                )),
        )
        .into_any_element()
}

/// What the server said running a run's statements, as it said it, read top
/// to bottom like the log it is. In the editor's face, as an error is: it
/// quotes the server. Under a heading per statement only when more than one
/// said something, the heading reading as that statement's chip does.
///
/// Each message is plain selectable text, never Markdown: a `PRINT` is the
/// server's words and its `*` and `#` are not formatting.
fn render_messages(
    said: &[Said],
    tail: Option<AnyElement>,
    id: &'static str,
    scope: &str,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let (code, chrome) = (fonts(cx).editor.clone(), fonts(cx).chrome.clone());
    let headed = said.len() > 1;
    // The window's selection is a map of runs, so a copy across several only
    // comes out in reading order, a line apiece, if each says where it sits.
    let mut order: usize = 0;
    let groups: Vec<_> = said
        .iter()
        .map(|said| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .when(headed, |group| {
                    group.child(
                        div()
                            .flex()
                            .gap(px(layout::SPACE_XS))
                            .pb(px(layout::SPACE_XS))
                            .font_family(chrome.clone())
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(t.text_muted)
                            .child(
                                div()
                                    .text_color(t.text_faint)
                                    .child(format!("{}.", said.index + 1)),
                            )
                            .child(query_label(said.sql)),
                    )
                })
                .children(said.messages.iter().map(|message| {
                    order += 1;
                    div().text_color(t.text).child(
                        SelectableText::new(("message", order), message.clone())
                            .document_order(order as u64),
                    )
                }))
        })
        .collect();
    selectable_text_floor(div().id(id), cx)
        .size_full()
        .min_h_0()
        .overflow_y_scroll()
        .smooth_scroll(&smooth_scoped(id, scope, cx))
        .p(px(layout::SPACE_LG))
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_MD))
        .font_family(code)
        .children(groups)
        .children(tail.map(|tail| div().font_family(chrome).child(tail)))
        .into_any_element()
}

/// "Paste rows with ⌘V or import a file…", each half a way in.
fn import_invite_line(chord: &str, t: Theme, cx: &mut Context<Workspace>) -> AnyElement {
    let paste = match chord.is_empty() {
        true => crate::i18n::t("views.paste_rows").to_string(),
        false => crate::i18n::tf("views.paste_rows_with", &[("chord", &chord)]),
    };
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text_faint)
        .child(
            button("paste-rows", paste, Tone::Quiet, Control::Inline, t)
                .debug_selector(|| "paste-rows".into())
                .on_click(cx.listener(|workspace, _, window, cx| {
                    workspace.import_rows_from_clipboard(&ImportRowsFromClipboard, window, cx)
                })),
        )
        .child(crate::i18n::t("views.or"))
        .child(
            button(
                "import-file",
                crate::i18n::t("views.import_a_file"),
                Tone::Quiet,
                Control::Inline,
                t,
            )
            .on_click(cx.listener(|workspace, _, window, cx| {
                workspace.import_rows(&ImportRows, window, cx)
            })),
        )
        .into_any_element()
}

/// The selected row, one field per line, beside the grid.
///
/// A row read across a grid is a row read against the column headings
/// twenty columns away; read down a list it is just a row. The list also
/// has room for a value the column had to clip, which is what makes this
/// the value inspector the spec asks for in §4.4.
///
/// Nothing here is state of dbdelve's own: the selected row belongs to the
/// grid, so the panel cannot disagree with the highlight in the grid, and
/// arrow keys move both.
fn render_row_inspector(
    results: &Entity<TableState<ResultGrid>>,
    row_ix: usize,
    folded: bool,
    // Whether Edit is on; `None` where the view in front edits nothing.
    edit: Option<bool>,
    row_panel: &RowPanel,
    scope: &str,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let t = *theme(cx);
    let grid = fonts(cx).grid.clone();
    let editing = edit == Some(true);

    let (row_ix, rows, fields, active, row_editable, chips) = {
        let table = results.read(cx);
        let delegate = table.delegate();
        // What each editable field offers to stage besides typed text, gated
        // as the cell menu is; `None` for a field Edit mode leaves as text.
        let chips: Vec<Option<Vec<(&'static str, NewValue)>>> = (0..delegate.columns().len())
            .filter(|_| editing)
            .map(|col| {
                delegate.editable(row_ix, col).then(|| {
                    [
                        (delegate.offers_null(col), "NULL", NewValue::Null),
                        (
                            delegate.offers_empty(col),
                            crate::i18n::t("views.empty"),
                            NewValue::Value(SharedString::default()),
                        ),
                        (delegate.offers_default(col), "DEFAULT", NewValue::Default),
                    ]
                    .into_iter()
                    .filter_map(|(offered, label, value)| offered.then_some((label, value)))
                    .collect()
                })
            })
            .collect();
        (
            row_ix,
            // Rows of the result: an added row is no part of the count.
            delegate.fetched_rows(),
            delegate.fields(row_ix),
            delegate.active(),
            delegate.row_editable(row_ix),
            chips,
        )
    };
    let inputs = row_panel
        .inputs
        .as_ref()
        .filter(|inputs| editing && inputs.name(results, row_ix, cx));
    let maps = row_panel
        .maps
        .as_ref()
        .filter(|maps| maps.of(results, row_ix, cx));
    // A selection can outlive the rows it was made against.
    if fields.is_empty() {
        return None;
    }
    row_panel
        .on_screen
        .set(results.read(cx).delegate().selected_row().is_some());

    let fold = |id: &'static str, tooltip: &'static str, cx: &mut Context<Workspace>| {
        icon_button(id, icon::ROW_PANEL, Tone::Quiet, Control::Compact, t)
            .tooltip(tooltip)
            .on_click(cx.listener(|workspace, _, window, cx| {
                workspace.toggle_row_panel(&ToggleRowPanel, window, cx);
            }))
    };
    if folded {
        row_panel.revealed.take();
        return Some(
            div()
                .h_full()
                .w(folded_width())
                .flex_shrink_0()
                .px(px(layout::SPACE_XS))
                .border_l_1()
                .border_color(t.border)
                .child(
                    div()
                        .h(px(layout::chrome(layout::TAB_HEIGHT)))
                        .flex()
                        .items_center()
                        .child(fold(
                            "show-row-inspector",
                            crate::i18n::t("views.show_the_row_panel"),
                            cx,
                        )),
                )
                .into_any_element(),
        );
    }

    let query = row_panel.search.read(cx).value().trim().to_lowercase();
    let fields: Vec<_> = fields
        .into_iter()
        .enumerate()
        .filter(|(col, field)| {
            // Checked before lowercasing anything: a value can be a whole
            // JSON document, and this runs every frame.
            query.is_empty()
                || inputs.is_some() && row_panel.typing == Some(*col)
                || field.name.to_lowercase().contains(query.as_str())
                || field
                    .value
                    .as_ref()
                    .is_some_and(|value| value.to_lowercase().contains(query.as_str()))
        })
        .collect();

    let reveal = active.map(|(row, col)| (scope.to_owned(), row, col));
    let at = active.and_then(|(_, col)| fields.iter().position(|(c, _)| *c == col));
    let last = row_panel.revealed.replace(reveal.clone());
    let last_at = row_panel.revealed_at.replace(at);
    if last != reveal {
        // Another row, whichever column, with the last cell's field scrolled
        // out of view: the user is reading other fields, and going from row
        // to row to compare them.
        let reading = match (&last, active) {
            (Some((tab, from, _)), Some((to, _))) if tab == scope && *from != to => {
                last_at.is_some_and(|ix| !in_view("row-inspector", scope, ix, cx))
            }
            _ => false,
        };
        if !reading && let Some(ix) = at {
            scroll_to("row-inspector", scope, ix, cx);
        }
    }

    // The inputs in the order they are drawn, each with its place among the
    // scroll's children, for `up` and `down` to step through.
    let order: Vec<(usize, Entity<TextareaState>)> = fields
        .iter()
        .enumerate()
        .filter_map(|(ix, (col, _))| Some((ix, inputs?.fields.get(*col)?.as_ref()?.input.clone())))
        .collect();

    row_panel.searched.set(true);
    let table = results.clone();
    let edit_toggle = (row_editable && edit.is_some()).then(|| {
        icon_button(
            "edit-row-inspector",
            icon::EDIT,
            match editing {
                true => Tone::Primary,
                false => Tone::Quiet,
            },
            Control::Compact,
            t,
        )
        .tooltip(match editing {
            true => crate::i18n::t("views.done_editing"),
            false => crate::i18n::t("views.edit_this_row"),
        })
        .debug_selector(|| "edit-row-inspector".into())
        .on_click(cx.listener(|workspace, _, _, cx| {
            workspace.toggle_row_panel_edit(cx);
        }))
    });
    Some(
        div()
            .debug_selector(|| "row-inspector-body".into())
            .size_full()
            .flex()
            .flex_col()
            // The same plane as the results, separated by the split's seam
            // rather than its tone: a second tint here reads as a slab pasted
            // over the window instead of a panel inside it.
            .child(
                div()
                    .h(px(layout::chrome(layout::TAB_HEIGHT)))
                    .px(px(layout::SPACE_SM))
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .child(
                        div()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(t.text_muted)
                            // A row added in the grid is past the rows the
                            // result has, and "3 of 2" would read as a bug.
                            .child(match row_ix < rows {
                                true => crate::i18n::tf(
                                    "views.row_of",
                                    &[
                                        ("value1", &(group_thousands(row_ix as u64 + 1))),
                                        ("value2", &(group_thousands(rows as u64))),
                                    ],
                                ),
                                false => crate::i18n::t("views.new_row").to_string(),
                            }),
                    )
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .children(edit_toggle)
                            .child(fold(
                                "hide-row-inspector",
                                crate::i18n::t("views.hide_the_row_panel"),
                                cx,
                            ))
                            .child(
                                icon_button(
                                    "close-row-inspector",
                                    icon::CLOSE,
                                    Tone::Quiet,
                                    Control::Compact,
                                    t,
                                )
                                .tooltip(crate::i18n::t("views.close_the_row_panel"))
                                .on_click(move |_, _, cx| {
                                    table.update(cx, |table, cx| table.clear_selection(cx));
                                }),
                            ),
                    ),
            )
            .child(
                div()
                    .h(px(layout::chrome(layout::TAB_HEIGHT)))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .px(px(layout::SPACE_SM))
                    .border_y_1()
                    .border_color(t.border)
                    .child(row_icon(t, icon::SEARCH))
                    // Clipped by a box of its own, as the explorer's filter
                    // is: the placeholder is laid out at the input's full width.
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Input::new(&row_panel.search)
                                .w_full()
                                .min_w_0()
                                .appearance(false)
                                .cleanable(true),
                        ),
                    ),
            )
            .child(
                div()
                    .id("row-inspector")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .smooth_scroll(&smooth_scoped("row-inspector", scope, cx))
                    .pb(px(layout::SPACE_SM))
                    .flex()
                    .flex_col()
                    .when(fields.is_empty(), |list| {
                        list.child(
                            div()
                                .p(px(layout::SPACE_SM))
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("views.no_matching_columns")),
                        )
                    })
                    .children(fields.into_iter().enumerate().map(|(ix, (col_ix, field))| {
                        let group = format!("row-field-{col_ix}");
                        let copy = field.value.is_some().then(|| {
                            if row_panel.copied == Some((row_ix, col_ix)) {
                                return div()
                                    .size(px(Control::Compact.height()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        icon(icon::CHECK)
                                            .size(px(layout::chrome(layout::ICON_SIZE)))
                                            .text_color(t.success),
                                    )
                                    .with_animation(
                                        ("copied-row-field", col_ix),
                                        Animation::new(std::time::Duration::from_millis(150)),
                                        |tick, delta| tick.opacity(delta),
                                    )
                                    .into_any_element();
                            }
                            div()
                                .opacity(0.)
                                .group_hover(group.clone(), |style| style.opacity(1.))
                                .child(
                                    icon_button(
                                        ("copy-row-field", col_ix),
                                        icon::COPY,
                                        Tone::Quiet,
                                        Control::Compact,
                                        t,
                                    )
                                    .tooltip(crate::i18n::t("views.copy_value"))
                                    .on_click(cx.listener(
                                        move |workspace, _, _, cx| {
                                            workspace.copy_row_field(row_ix, col_ix, cx);
                                        },
                                    )),
                                )
                                .into_any_element()
                        });
                        // The stored value, drawn: a staged edit has no map
                        // until it is applied.
                        let map = maps
                            .filter(|_| field.edit.is_none())
                            .and_then(|maps| maps.views.get(col_ix)?.clone());
                        let current = active.is_some_and(|(_, col)| col == col_ix);
                        let input = inputs
                            .and_then(|inputs| inputs.fields.get(col_ix)?.as_ref())
                            .map(|field| field.input.clone());
                        let text = input
                            .as_ref()
                            .and_then(|_| results.read(cx).delegate().text_kind(row_ix, col_ix));
                        let chips = input
                            .is_some()
                            .then(|| chips.get(col_ix).cloned().flatten())
                            .flatten()
                            .unwrap_or_default();
                        // Which chip names what the cell holds, filled as the
                        // new-row form's chip is: an empty input cannot say
                        // whether it is a NULL, an empty string or a DEFAULT.
                        let held = match (&field.edit, &field.value) {
                            (Some(NewValue::Default), _) => Some(NewValue::Default),
                            (_, None) if !field.missing => Some(NewValue::Null),
                            (_, Some(value)) if value.is_empty() => {
                                Some(NewValue::Value(SharedString::default()))
                            }
                            _ => None,
                        };
                        div()
                            .debug_selector(move || format!("row-field-{col_ix}"))
                            .group(group)
                            .flex()
                            .flex_col()
                            .gap(px(layout::SPACE_XS))
                            .p(px(layout::SPACE_SM))
                            // A hairline under every field, so a name reads as
                            // the heading of the value below it rather than as
                            // the line after the value above.
                            .border_b_1()
                            .border_color(t.border)
                            // The grid's wash for a staged cell wins over the
                            // active field's: the name's accent still says
                            // which one is active.
                            .map(|row| match (field.edit.is_some(), current) {
                                (true, _) => row.bg(t.edited),
                                (false, true) => row.bg(t.element_active),
                                (false, false) => row,
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(layout::SPACE_SM))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                                            .text_color(match current {
                                                true => t.accent,
                                                false => t.text_muted,
                                            })
                                            .child(field.name),
                                    )
                                    // Absent rather than guessed: a type
                                    // dbdelve could not learn is not shown as
                                    // one it inferred from the text.
                                    .child(
                                        div()
                                            .ml_auto()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(layout::SPACE_XS))
                                            .children(field.data_type.map(|data_type| {
                                                div()
                                                    .id(("field-type", ix))
                                                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                                                    .text_color(t.text_faint)
                                                    .child(data_type)
                                                    .when_some(field.choices, |label, choices| {
                                                        label.tooltip(move |window, cx| {
                                                            Tooltip::new(choices.clone())
                                                                .build(window, cx)
                                                        })
                                                    })
                                            }))
                                            .children(text.map(|_| {
                                                icon_button(
                                                    ("edit-row-text", col_ix),
                                                    icon::TEXT_EDITOR,
                                                    Tone::Quiet,
                                                    Control::Compact,
                                                    t,
                                                )
                                                .debug_selector(move || {
                                                    format!("edit-row-text-{col_ix}")
                                                })
                                                .tab_stop(false)
                                                .tooltip(crate::i18n::t(
                                                    "result_grid.edit_in_a_larger_editor",
                                                ))
                                                .on_click(cx.listener(
                                                    move |workspace, _, window, cx| {
                                                        workspace.edit_cell_text(
                                                            (row_ix, col_ix),
                                                            true,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                            }))
                                            .children(copy),
                                    ),
                            )
                            .children(map)
                            .map(|row| match input {
                                Some(input) => {
                                    let at = order.binary_search_by_key(&ix, |(at, _)| *at).ok();
                                    let beside = |by: isize| {
                                        at.and_then(|at| at.checked_add_signed(by))
                                            .and_then(|to| order.get(to).cloned())
                                    };
                                    let (up, down) = (beside(-1), beside(1));
                                    let (up_input, down_input) = (input.clone(), input.clone());
                                    let (up_scope, down_scope) =
                                        (scope.to_string(), scope.to_string());
                                    let list = inputs
                                        .and_then(|inputs| inputs.fields.get(col_ix)?.as_ref())
                                        .filter(|_| row_panel.typing == Some(col_ix))
                                        .and_then(|field| field.choices.as_ref())
                                        .filter(|choices| choices.is_shown())
                                        .map(|choices| {
                                            let pick = cx.listener(
                                                move |workspace, nth: &usize, window, cx| {
                                                    workspace.pick_row_choice(
                                                        row_ix,
                                                        col_ix,
                                                        Some(*nth),
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            );
                                            crate::choices::list(
                                                choices,
                                                layout::grid(layout::TEXT_SM),
                                                &t,
                                                pick,
                                            )
                                        });
                                    let card = inputs
                                        .and_then(|inputs| inputs.fields.get(col_ix)?.as_ref())
                                        .filter(|_| row_panel.typing == Some(col_ix))
                                        .and_then(|field| field.date_card.as_ref())
                                        .filter(|card| card.read(cx).is_shown())
                                        .map(|card| crate::date_card::under_input(card, &t, cx));
                                    // Lines as typed, not as wrapped: a long
                                    // value on one line steps off at once.
                                    row.child(
                                        div()
                                            .relative()
                                            .children(list)
                                            .children(card)
                                            // Ahead of the field's own keys
                                            // while its list shows: Enter
                                            // takes the highlighted value, and
                                            // `shift-enter` stays a newline.
                                            .capture_action(cx.listener(
                                                move |workspace, enter: &input::Enter, window, cx| {
                                                    if enter.shift {
                                                        return;
                                                    }
                                                    if workspace.pick_row_choice(
                                                        row_ix, col_ix, None, window, cx,
                                                    ) {
                                                        cx.stop_propagation();
                                                    }
                                                },
                                            ))
                                            .capture_action(cx.listener(
                                                move |workspace, _: &input::MoveUp, window, cx| {
                                                    if workspace.step_row_choice(col_ix, -1, cx) {
                                                        cx.stop_propagation();
                                                        return;
                                                    }
                                                    if up_input.read(cx).cursor_position().line == 0
                                                    {
                                                        workspace.step_row_input(
                                                            &up_input,
                                                            up.clone(),
                                                            &up_scope,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                },
                                            ))
                                            .capture_action(cx.listener(
                                                move |workspace, _: &input::MoveDown, window, cx| {
                                                    if workspace.step_row_choice(col_ix, 1, cx) {
                                                        cx.stop_propagation();
                                                        return;
                                                    }
                                                    let state = down_input.read(cx);
                                                    if state.cursor_position().line as usize + 1
                                                        >= state.text().lines_len()
                                                    {
                                                        workspace.step_row_input(
                                                            &down_input,
                                                            down.clone(),
                                                            &down_scope,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                },
                                            ))
                                            .child(
                                                Textarea::new(&input)
                                                    .font_family(grid.clone())
                                                    .text_size(px(layout::grid(layout::TEXT_SM))),
                                            ),
                                    )
                                }
                                None => row.child(
                                    div()
                                        .font_family(grid.clone())
                                        .text_size(px(layout::grid(layout::TEXT_SM)))
                                        // Off the grid, as in `render_messages`: the grid
                                        // would take ⌘C for a copy of its own cell before
                                        // `Root` copies the selection.
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(
                                                |workspace, _: &MouseDownEvent, window, cx| {
                                                    workspace.focus.focus(window, cx)
                                                },
                                            ),
                                        )
                                        .map(|value| {
                                            // Selectable, so part of a value can be copied and
                                            // not only the whole of it; keyed by tab and row as
                                            // well, so a selection does not carry over to the
                                            // next row or to the same cell of another tab.
                                            let id = SharedString::from(format!(
                                                "row-value-{scope}-{row_ix}-{col_ix}"
                                            ));
                                            // Drawn order, so a selection over several fields
                                            // is copied top to bottom.
                                            let order = ix as u64;
                                            match field.value {
                                                Some(text) if field.json => {
                                                    let highlights = json_highlights(
                                                        &text,
                                                        &cx.theme().highlight_theme,
                                                    );
                                                    value.text_color(t.text).child(
                                                        SelectableStyledText::new(
                                                            id, text, highlights,
                                                        )
                                                        .document_order(order),
                                                    )
                                                }
                                                Some(text) => value
                                                    .text_color(if field.unparsed {
                                                        t.text_muted
                                                    } else {
                                                        t.text
                                                    })
                                                    .child(
                                                        SelectableStyledText::value(
                                                            id,
                                                            text,
                                                            t.text_muted.into(),
                                                        )
                                                        .document_order(order),
                                                    ),
                                                None if field.missing => value,
                                                // Italic so a NULL cannot be read
                                                // as the four-letter string.
                                                None => value
                                                    .text_color(t.text_faint)
                                                    .italic()
                                                    .child(match field.edit {
                                                        Some(NewValue::Default) => {
                                                            result_grid::DEFAULT_LABEL
                                                        }
                                                        _ => result_grid::NULL_LABEL,
                                                    }),
                                            }
                                        }),
                                ),
                            })
                            .when(!chips.is_empty(), |row| {
                                row.child(div().flex().gap(px(layout::SPACE_XS)).children(
                                    chips.into_iter().map(|(label, value)| {
                                        let tone = match held.as_ref() == Some(&value) {
                                            true => Tone::Primary,
                                            false => Tone::Quiet,
                                        };
                                        button((label, col_ix), label, tone, Control::Inline, t)
                                            .on_click(cx.listener(
                                                move |workspace, _, window, cx| {
                                                    workspace.stage_row_field(
                                                        row_ix,
                                                        col_ix,
                                                        value.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ))
                                    }),
                                ))
                            })
                    })),
            )
            .into_any_element(),
    )
}

thread_local! {
    // ponytail: this saves only the query compile. Every repaint still
    // reparses every JSON field, and because one highlighter is shared the
    // same-text skip only hits when a row has a single JSON field. If a
    // release build ever feels slow, compute highlights once per (row, col)
    // next to the reformatted value, or keep one highlighter per column.
    static JSON_HIGHLIGHTER: std::cell::RefCell<SyntaxHighlighter> =
        std::cell::RefCell::new(SyntaxHighlighter::new("json"));
}

fn json_highlights(
    text: &str,
    syntax: &HighlightTheme,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    JSON_HIGHLIGHTER.with_borrow_mut(|highlighter| {
        let new = Rope::from_str(text);
        let old = highlighter.text();
        let point = |rope: &Rope| {
            let end = rope.offset_to_point(rope.len());
            tree_sitter::Point::new(end.row, end.column)
        };
        let edit = tree_sitter::InputEdit {
            start_byte: 0,
            old_end_byte: old.len(),
            new_end_byte: new.len(),
            start_position: tree_sitter::Point::new(0, 0),
            old_end_position: point(old),
            new_end_position: point(&new),
        };
        highlighter.update(Some(edit), &new, None);
        highlighter.styles(&(0..text.len()), syntax)
    })
}

/// One segment of the Data | Structure pair. A quiet chip rather than a
/// filled button: it selects a view of the same object, it does not act.
/// One chip of a two-way toggle over the results pane. It carries the command
/// it runs rather than deciding from its label, because there are two of these
/// toggles now -- an object tab's data and structure, and a query tab's rows
/// and plan -- and a label is not what tells them apart.
fn preview_tab(
    id: &'static str,
    label: &'static str,
    path: &'static str,
    selected: bool,
    command: Command,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let t = *theme(cx);
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .h(px(layout::chrome(24.)))
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .map(|tab| {
            if selected {
                tab.bg(t.element_active).text_color(t.text)
            } else {
                tab.text_color(t.text_muted)
                    .hover(|style| style.bg(t.element_hover))
            }
        })
        .child(
            icon(path).size(px(layout::chrome(12.))).text_color(
                kind_color(path)
                    .map(crate::theme::ConnectionColor::swatch)
                    .unwrap_or(if selected { t.text } else { t.text_faint }),
            ),
        )
        .child(label)
        .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
            workspace.run_command(command.clone(), window, cx);
        }))
}

pub(crate) fn row_limit_button(id: gpui::ElementId, limit: Option<usize>, t: Theme) -> Button {
    let label = limit.map_or_else(
        || crate::i18n::t("row_limit.no_limit").to_string(),
        rows_label,
    );
    button(id, label, Tone::Quiet, Control::Compact, t).child(
        icon(icon::CHEVRON_DOWN)
            .size(px(layout::chrome(layout::ICON_SIZE)))
            .text_color(t.text_faint),
    )
}

/// A row limit, and the menu that changes it: none at all, the sizes on offer,
/// and a number of one's own. While `editing` is the field Custom… opened, it
/// stands where the button was.
pub(crate) fn row_limit_menu(
    target: LimitTarget,
    limit: Option<usize>,
    editing: Option<&Entity<InputState>>,
    t: Theme,
) -> AnyElement {
    if let Some(input) = editing {
        // Dressed as the pager's page field, for the reason given there.
        return div()
            .h(px(layout::chrome(layout::CONTROL_HEIGHT_COMPACT)))
            .w(px(layout::chrome(88.)))
            .px(px(layout::SPACE_SM))
            .flex()
            .items_center()
            .rounded(px(layout::RADIUS_CONTROL))
            .bg(t.element_active)
            .border_1()
            .border_color(t.border_strong)
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text)
            .child(
                Input::new(input)
                    .appearance(false)
                    .px_0()
                    .h_full()
                    .text_size(px(layout::chrome(layout::TEXT_SM))),
            )
            .into_any_element();
    }
    let pick = move |rows: Option<usize>| -> Box<dyn gpui::Action> {
        match target {
            LimitTarget::Query(editor) => Box::new(QueryMenu {
                editor,
                choice: QueryChoice::Limit(rows),
            }),
            LimitTarget::Relation(_) => Box::new(SetRowLimit { rows }),
            LimitTarget::Board(revision) => {
                Box::new(crate::actions::SetBoardLimit { revision, rows })
            }
            LimitTarget::Default => Box::new(SetDefaultRowLimit { rows }),
        }
    };
    let id = match target {
        LimitTarget::Query(id) => gpui::ElementId::from(("query-limit", id.as_u64())),
        LimitTarget::Relation(id) => ("relation-limit", id).into(),
        LimitTarget::Board(revision) => ("board-limit", revision).into(),
        LimitTarget::Default => "default-limit".into(),
    };
    row_limit_button(id, limit, t)
        .dropdown_menu(move |menu, _, _| {
            let menu = menu
                .menu_with_check(
                    crate::i18n::t("row_limit.no_limit"),
                    limit.is_none(),
                    pick(None),
                )
                .separator();
            let custom = limit.filter(|rows| !ROW_LIMITS.contains(rows));
            ROW_LIMITS
                .into_iter()
                .fold(menu, |menu, rows| {
                    menu.menu_with_check(rows_label(rows), limit == Some(rows), pick(Some(rows)))
                })
                .separator()
                .menu_with_check(
                    match custom {
                        Some(rows) => {
                            let count = group_thousands(rows as u64);
                            crate::i18n::tf("row_limit.custom_value", &[("count", &count)])
                        }
                        None => crate::i18n::t("row_limit.custom").to_string(),
                    },
                    custom.is_some(),
                    Box::new(CustomRowLimit { target }),
                )
        })
        .into_any_element()
}

fn render_structure(
    state: &StructureState,
    grid: &Entity<TableState<StructureGrid>>,
    scope: &str,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    // The grid's own focus handle, held by the line standing in for it: the
    // tab gives the grid focus as it opens, and a handle no element tracks
    // leaves the window with no dispatch path at all.
    let standing_in = |line: AnyElement| {
        div()
            .size_full()
            .track_focus(&grid.focus_handle(cx))
            .child(line)
            .into_any_element()
    };
    let structure = match state {
        StructureState::Loading => {
            return standing_in(
                div()
                    .p(px(layout::SPACE_LG))
                    .text_color(t.text_muted)
                    .child(crate::i18n::t("views.loading_structure"))
                    .into_any_element(),
            );
        }
        StructureState::Failed(message) => {
            return standing_in(
                div()
                    .p(px(layout::SPACE_LG))
                    .text_color(t.danger)
                    .child(message.clone())
                    .into_any_element(),
            );
        }
        StructureState::Loaded(structure) => structure,
    };

    let shown = grid.read(cx).delegate().section();
    let chips = control_row().border_b_1().border_color(t.border).children(
        Section::ALL
            .into_iter()
            .filter(|section| section.offered(structure))
            .map(|section| {
                let selected = section == shown;
                div()
                    .id(("structure-section", section as usize))
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .h(px(layout::chrome(24.)))
                    .px(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .map(|chip| match selected {
                        true => chip.bg(t.element_active).text_color(t.text),
                        false => chip
                            .text_color(t.text_muted)
                            .hover(|style| style.bg(t.element_hover)),
                    })
                    .child(section.label())
                    .child(
                        div()
                            .text_color(t.text_faint)
                            .child(section.count(structure).to_string()),
                    )
                    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                        workspace.show_structure_section(section, cx);
                    }))
            }),
    );

    let rows_scroll = smooth_for(
        "structure",
        scope,
        grid.read(cx).vertical_scroll_handle.clone(),
        grid.read(cx).horizontal_scroll_handle.clone(),
        cx,
    );
    let copy = {
        let grid = grid.clone();
        move |cx: &mut App| {
            if let Some(text) = grid.read(cx).delegate().selection_text() {
                copy_to_clipboard(ClipboardItem::new_string(text), cx);
            }
        }
    };
    let copy_cell = copy.clone();
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(chips)
        .child(
            div()
                .id("structure")
                .smooth_scroll(&rows_scroll)
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .font_family(fonts(cx).grid.clone())
                .text_size(px(layout::grid(layout::BODY_FONT_SIZE)))
                // The data grid's copy keystrokes, answered from this grid's
                // selection rather than the hidden rows'.
                .on_action(move |_: &CopySelection, _, cx| copy(cx))
                .on_action(move |_: &CopyCell, _, cx| copy_cell(cx))
                .child(
                    DataTable::new(grid)
                        .focus_ring(false)
                        .bordered(false)
                        .stripe(false)
                        .with_size(gpui_component::Size::Size(px(layout::grid(
                            gpui_component::Size::Medium.table_row_height().into(),
                        )))),
                ),
        )
        .into_any_element()
}

/// What the preview in front asked the server for: its limit, its offset, and
/// whether a page may follow. Only while its rows are shown: it is a property
/// of these rows, not of the window.
fn relation_preview(session: &Session) -> Option<(Option<usize>, usize, bool)> {
    session.active_object().and_then(|tab| match &tab.body {
        ObjectBody::Relation {
            limit,
            offset,
            query,
            ..
        } => Some((
            *limit,
            *offset,
            // A full page may have another behind it; a short one is the
            // relation's end. The same gate `turn_page` holds, read here only
            // to decide whether the button is worth drawing.
            matches!(
                query,
                QueryState::Complete { rows, .. } if limit.is_some_and(|limit| *rows >= limit)
            ),
        )),
        _ => None,
    })
}

/// The status bar and the empty grid share the elapsed clock and Cancel.
/// The clock ticks once a second. A repeating spinner here would redraw the
/// whole window at display speed for the duration of a query.
pub(crate) fn render_running(
    query: &QueryState,
    results: Option<&Entity<TableState<ResultGrid>>>,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let QueryState::Running {
        started,
        cancelling,
        ..
    } = query
    else {
        return None;
    };
    let t = *theme(cx);
    let (rows, streaming, filled) = results.map_or((0, false, None), |results| {
        let grid = results.read(cx).delegate();
        (
            grid.fetched_rows(),
            grid.streamed_set().is_some(),
            grid.filled(),
        )
    });
    // Stopped where the limit filled: the rows on screen are all the run will
    // keep, and the time spent stopping or draining the statement after them
    // is not time spent fetching them.
    let elapsed = filled.map_or_else(|| started.elapsed(), |at| at.duration_since(*started));
    let what = match (streaming, rows) {
        // The rows are all in, and the statement is being stopped or drained
        // behind them: still running, but no longer fetching anything shown.
        (true, rows) if filled.is_some() => crate::i18n::tf(
            "views.finishing",
            &[
                ("value1", &(crate::ui::row_readout(rows, rows))),
                ("clock_elapsed", &(clock(elapsed))),
            ],
        ),
        (true, rows) => crate::i18n::tf(
            "views.fetched",
            &[("value1", &(crate::ui::row_readout(rows, rows)))],
        ),
        // A refresh keeps the rows it is replacing on screen until it lands.
        (false, 1..) => crate::i18n::t("views.refreshing").to_string(),
        (false, 0) => crate::i18n::t("views.running_3").to_string(),
    };
    // A word rather than an icon: a square or a cross beside a status line
    // reads as "close this". Once the request is out the label is the only
    // acknowledgement the click gets, and the statement is still running, so
    // the button goes inert rather than away.
    let label = match cancelling {
        Some(sent) if sent.elapsed() >= CANCEL_PATIENCE => {
            crate::i18n::t("views.still_waiting_on_server")
        }
        Some(_) => crate::i18n::t("views.cancelling"),
        None => crate::i18n::t("menu.cancel"),
    };
    Some(
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .child(
                div()
                    .whitespace_nowrap()
                    .text_color(t.text_muted)
                    .child(match filled {
                        Some(_) => what,
                        None => format!("{what} \u{b7} {}", clock(elapsed)),
                    }),
            )
            .child(
                // Its own id: the results pane shows its Cancel at the same
                // time, and accessibility drops the second of two alike.
                button(
                    "cancel-query-status",
                    label,
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .disabled(cancelling.is_some())
                .on_click(cx.listener(|workspace, _, window, cx| {
                    workspace.cancel_query(&CancelQuery, window, cx);
                })),
            )
            .into_any_element(),
    )
}

/// The preview's row limit and pager, in the status bar: what the
/// relation's rows were asked for, and the way to the ones after them. `None`
/// where there are no rows to page.
pub(crate) fn render_paging(
    profile: &Profile,
    custom_limit: Option<&(LimitTarget, Entity<InputState>)>,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let t = *theme(cx);
    let session = &profile.session;
    let preview = relation_preview(session);
    let row_limit = preview.map(|(limit, _, _)| {
        let target = LimitTarget::Relation(session.active_object().map_or(0, |tab| tab.id));
        let editing = custom_limit
            .filter(|(editing, _)| *editing == target)
            .map(|(_, input)| input);
        row_limit_menu(target, limit, editing, t)
    });
    // The pager appears only once there is somewhere to go: a first page
    // shorter than its limit is the whole relation, and arrows over it are
    // controls that can do nothing. So is one over a statement with no page
    // after its first to ask for.
    let pages = profile.config.engine().pages();
    let pager = preview
        .filter(|_| pages)
        .and_then(|(_, offset, full_page)| {
            (offset > 0 || full_page).then(|| {
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .children((offset > 0).then(|| {
                        icon_button(
                            "previous-page",
                            icon::CHEVRON_LEFT,
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .tooltip(crate::i18n::t("palette.previous_page"))
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(Box::new(PreviousPage), cx);
                        })
                    }))
                    .child(
                        // Dressed as the row-limit chips beside it rather than as
                        // the library's field: its own fill is the frost again,
                        // which stacks to a black slab on this strip. A wash lets
                        // the glass through and is a faint step on opaque themes.
                        div()
                            .h(px(layout::chrome(layout::CONTROL_HEIGHT_COMPACT)))
                            .w(px(layout::chrome(44.)))
                            .px(px(layout::SPACE_SM))
                            .flex()
                            .items_center()
                            .rounded(px(layout::RADIUS_CONTROL))
                            .bg(t.element_active)
                            // The strong edge is what says "type here": on glass
                            // the wash alone is close to the strip behind it.
                            .border_1()
                            .border_color(t.border_strong)
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(t.text)
                            .child(
                                Input::new(&session.page_input)
                                    .appearance(false)
                                    .px_0()
                                    .h_full()
                                    .text_size(px(layout::chrome(layout::TEXT_SM))),
                            ),
                    )
                    .children(full_page.then(|| {
                        icon_button(
                            "next-page",
                            icon::CHEVRON_RIGHT,
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "next-page".into())
                        .tooltip(crate::i18n::t("palette.next_page"))
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(Box::new(NextPage), cx);
                        })
                    }))
            })
        });

    preview.map(|_| {
        div()
            .debug_selector(|| "table-paging".into())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_MD))
            .children(row_limit)
            .children(pager)
            .into_any_element()
    })
}

/// How many of the grid's columns are hidden, and the way to get them back.
/// `None` while every column is drawn.
pub(crate) fn render_hidden_columns(
    profile: &Profile,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let hidden = profile
        .session
        .active_results()?
        .read(cx)
        .delegate()
        .hidden_columns();
    (hidden > 0).then(|| {
        let t = *theme(cx);
        button(
            "show-hidden-columns",
            crate::i18n::tf(
                "views.hidden_show",
                &[
                    ("hidden", &hidden),
                    (
                        "value1",
                        &(if hidden == 1 {
                            crate::i18n::t("views.column_2")
                        } else {
                            crate::i18n::t("views.columns")
                        }),
                    ),
                ],
            ),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
            workspace.show_all_columns(&crate::ShowAllColumns, window, cx);
        }))
        .into_any_element()
    })
}

/// Keyboard place in Choose Columns: the uniform list only mounts the rows
/// on screen, so Tab, Down and Page Down have to move this cursor and scroll.
struct ColumnPickerNav {
    scroll: gpui::UniformListScrollHandle,
    cursor: usize,
    query: String,
    handles: Vec<FocusHandle>,
    pending_focus: Option<usize>,
}

/// A disabled checkbox does not track focus, so the last visible column and
/// every column while an edit is pending stay off the keyboard.
fn column_picker_locked(grid: &ResultGrid, index: usize) -> bool {
    if !grid.can_choose_columns() {
        return true;
    }
    let visible = grid.columns().len().saturating_sub(grid.hidden_columns());
    visible == 1 && grid.visible_columns().get(index).copied() == Some(true)
}

fn column_picker_enabled_position(
    shown: &[usize],
    table: &Entity<TableState<ResultGrid>>,
    cx: &App,
    start: usize,
    dir: isize,
) -> Option<usize> {
    let grid = table.read(cx).delegate();
    let mut position = start as isize;
    while position >= 0 && (position as usize) < shown.len() {
        let index = position as usize;
        if !column_picker_locked(grid, shown[index]) {
            return Some(index);
        }
        position += dir;
    }
    None
}

fn column_picker(results: &Entity<TableState<ResultGrid>>, t: Theme) -> impl IntoElement {
    let results = results.clone();
    let target = results.clone();
    gpui_component::popover::Popover::new(("column-picker", results.entity_id()))
        .anchor(gpui::Anchor::TopLeft)
        .trigger(button("columns-anchor", "", Tone::Quiet, Control::Compact, t).invisible())
        .open(true)
        .on_open_change(move |open, window, cx| {
            window.refresh();
            target.update(cx, |table, cx| {
                table.delegate_mut().column_picker_open = *open;
                cx.notify();
            });
        })
        .content(move |_, window, cx| {
            // A new result drops the picker without a dismiss event. Return
            // focus only if it still belongs to a control inside this picker.
            let scope = window.use_keyed_state("column-picker-focus", cx, |window, cx| {
                cx.observe_in(
                    &results,
                    window,
                    |scope: &mut gpui::FocusHandle, table, window, cx| {
                        if !table.read(cx).delegate().column_picker_open
                            && scope.contains_focused(window, cx)
                        {
                            table.focus_handle(cx).focus(window, cx);
                        }
                    },
                )
                .detach();
                cx.focus_handle()
            });
            let search = window.use_keyed_state("column-search", cx, |window, cx| {
                let input =
                    InputState::new(window, cx).placeholder(crate::i18n::t("views.find_columns"));
                input.focus(window, cx);
                input
            });
            let typed = search.read(cx).value().to_string();
            let query = crate::fuzzy::Query::new(&typed);
            let mut fuzzy = crate::fuzzy::Fuzzy::new();
            let (total, visible, selection, can_choose, matches) = {
                let grid = results.read(cx).delegate();
                let total = grid.columns().len();
                let visible = total - grid.hidden_columns();
                let matches = (!query.is_empty()).then(|| {
                    grid.columns()
                        .iter()
                        .enumerate()
                        .filter_map(|(index, column)| {
                            fuzzy.matches(&query, &column.name).then_some(index)
                        })
                        .collect::<Vec<_>>()
                });
                (
                    total,
                    visible,
                    grid.visible_columns(),
                    grid.can_choose_columns(),
                    matches,
                )
            };
            let count = matches.as_ref().map_or(total, Vec::len);
            let shown = matches
                .clone()
                .unwrap_or_else(|| (0..total).collect::<Vec<_>>());
            let row_height = layout::chrome(28.);
            let nav = window.use_keyed_state("column-picker-nav", cx, |_, cx| ColumnPickerNav {
                scroll: gpui::UniformListScrollHandle::new(),
                cursor: 0,
                query: String::new(),
                handles: (0..total).map(|_| cx.focus_handle()).collect(),
                pending_focus: None,
            });
            nav.update(cx, |nav, cx| {
                if nav.handles.len() != total {
                    nav.handles = (0..total).map(|_| cx.focus_handle()).collect();
                    nav.cursor = 0;
                    nav.pending_focus = None;
                }
                if nav.query != typed {
                    nav.query = typed.clone();
                    nav.cursor = 0;
                    nav.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
                }
                if nav.cursor >= count {
                    nav.cursor = count.saturating_sub(1);
                }
            });
            let search_focus = search.read(cx).focus_handle(cx);
            let pending = nav.read(cx).pending_focus;
            if let Some(index) = pending {
                nav.update(cx, |nav, _| nav.pending_focus = None);
                // A disabled checkbox never mounts its handle.
                if column_picker_locked(results.read(cx).delegate(), index) {
                    search_focus.focus(window, cx);
                } else if let Some(handle) = nav.read(cx).handles.get(index).cloned() {
                    handle.focus(window, cx);
                }
            }
            let rows_table = results.clone();
            let matches = matches.map(Rc::new);
            let indices = matches.clone();
            let handles = nav.read(cx).handles.clone();
            let draw_query = crate::fuzzy::Query::new(&typed);
            let restore_search = search_focus.clone();
            let rows = gpui::uniform_list(
                "column-options",
                count,
                cx.processor(move |_, range: std::ops::Range<usize>, window, cx| {
                    // The list also asks for one item to measure row height.
                    // That range is not the viewport.
                    let measuring = count > 1 && range.len() == 1;
                    // A wheel scroll unmounts rows outside this range. Focus
                    // left on that handle has no dispatch path, so Escape
                    // would miss the picker and close the form under it.
                    if !measuring
                        && let Some(column) =
                            handles.iter().position(|handle| handle.is_focused(window))
                    {
                        let mounted = range.clone().any(|position| {
                            indices.as_ref().map_or(position, |rows| rows[position]) == column
                        });
                        if !mounted {
                            restore_search.focus(window, cx);
                        }
                    }
                    let grid = rows_table.read(cx).delegate();
                    let mut fuzzy = crate::fuzzy::Fuzzy::new();
                    range
                        .filter_map(|position| {
                            let index = indices.as_ref().map_or(position, |rows| rows[position]);
                            let column = grid.columns().get(index)?;
                            let checked = *selection.get(index)?;
                            let locked = !grid.can_choose_columns() || (checked && visible == 1);
                            let table = rows_table.clone();
                            let handle = handles.get(index)?.clone();
                            let ranges = fuzzy.highlights(&draw_query, &column.name);
                            Some(
                                div().key_context("ColumnPickerOption").child(
                                    gpui_base::Checkbox::new(("column-option", index))
                                        .track_focus(&handle)
                                        .checked(checked)
                                        .disabled(locked)
                                        .accessibility_label(column.name.clone())
                                        .focus(|style| style.bg(t.element_hover))
                                        .debug_selector(move || format!("column-option-{index}"))
                                        .flex()
                                        .items_center()
                                        .gap(px(layout::SPACE_SM))
                                        .h(px(row_height))
                                        .px(px(layout::SPACE_SM))
                                        .rounded_md()
                                        .child(
                                            div()
                                                .w(px(layout::chrome(layout::ICON_SIZE)))
                                                .children(
                                                    checked.then(|| row_icon(t, icon::CHECK)),
                                                ),
                                        )
                                        .child(
                                            div().min_w_0().flex_1().truncate().child(highlighted(
                                                column.name.clone(),
                                                &ranges,
                                                t,
                                            )),
                                        )
                                        .when_some(column.data_type.clone(), |row, kind| {
                                            row.child(
                                                div()
                                                    .max_w(px(layout::chrome(104.)))
                                                    .truncate()
                                                    .text_color(t.text_muted)
                                                    .child(kind),
                                            )
                                        })
                                        .when(locked, |row| row.text_color(t.text_muted))
                                        .when(!locked, |row| {
                                            row.cursor_pointer()
                                                .hover(|style| style.bg(t.element_hover))
                                                .on_change(move |_, _, window, cx| {
                                                    table.update(cx, |table, cx| {
                                                        if !table.delegate().can_choose_columns() {
                                                            return;
                                                        }
                                                        table
                                                            .delegate_mut()
                                                            .toggle_picker_column(index);
                                                        result_grid::relaid(table, cx);
                                                        cx.notify();
                                                    });
                                                    window.refresh();
                                                })
                                        }),
                                ),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .w_full()
            .h(px(row_height * count.min(10) as f32))
            .track_scroll(&nav.read(cx).scroll);
            let key_nav = nav.clone();
            let key_shown = shown.clone();
            let key_table = results.clone();
            let tab_nav = nav.clone();
            let tab_shown = shown.clone();
            let tab_table = results.clone();
            let prev_nav = nav.clone();
            let prev_shown = shown.clone();
            let prev_table = results.clone();
            let key_search = search_focus.clone();
            let tab_search = search_focus.clone();
            let prev_search = search_focus;
            div()
                .id("column-picker")
                .key_context("ColumnPicker")
                .track_focus(scope.read(cx))
                .capture_key_down(move |event: &KeyDownEvent, window, cx| {
                    column_picker_key(
                        event,
                        &key_nav,
                        &key_shown,
                        &key_search,
                        &key_table,
                        window,
                        cx,
                    );
                })
                .capture_action(move |_: &ColumnPickerNext, window, cx| {
                    column_picker_step(
                        1,
                        &tab_nav,
                        &tab_shown,
                        false,
                        Some(&tab_search),
                        &tab_table,
                        window,
                        cx,
                    );
                })
                .capture_action(move |_: &ColumnPickerPrev, window, cx| {
                    column_picker_step(
                        -1,
                        &prev_nav,
                        &prev_shown,
                        false,
                        Some(&prev_search),
                        &prev_table,
                        window,
                        cx,
                    );
                })
                .w(px(layout::chrome(310.)))
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_XS))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text)
                .child(
                    div()
                        .debug_selector(|| "column-search".into())
                        .child(Input::new(&search).cleanable(true).w_full()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(crate::i18n::tf(
                            "views.visible_of_total",
                            &[("visible", &visible), ("total", &total)],
                        ))
                        .child({
                            let table = results.clone();
                            button(
                                "show-all-columns",
                                crate::i18n::t("views.show_all"),
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(|| "show-all-columns".into())
                            .disabled(!can_choose || visible == total)
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                    table.update(cx, |table, cx| {
                                        if !table.delegate().can_choose_columns() {
                                            return;
                                        }
                                        table.delegate_mut().show_all_columns();
                                        result_grid::relaid(table, cx);
                                        cx.notify();
                                    });
                                    cx.notify();
                                },
                            ))
                        }),
                )
                .when_some(matches, |panel, indices| {
                    let table = results.clone();
                    panel.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(crate::i18n::tf("views.matching", &[("count", &count)]))
                            .child(
                                button(
                                    "only-matches",
                                    crate::i18n::t("views.show_only_matches"),
                                    Tone::Quiet,
                                    Control::Compact,
                                    t,
                                )
                                .debug_selector(|| "only-matches".into())
                                .disabled(!can_choose || count == 0)
                                .on_click(cx.listener(
                                    move |_, _, _, cx| {
                                        table.update(cx, |table, cx| {
                                            table.delegate_mut().show_only_columns(&indices);
                                            result_grid::relaid(table, cx);
                                            cx.notify();
                                        });
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                })
                .when(count == 0, |list| {
                    list.child(crate::i18n::t("views.no_matching_columns"))
                })
                .when(count > 0, |list| list.child(rows))
        })
}

fn column_picker_key(
    event: &KeyDownEvent,
    nav: &Entity<ColumnPickerNav>,
    shown: &[usize],
    search: &FocusHandle,
    table: &Entity<TableState<ResultGrid>>,
    window: &mut Window,
    cx: &mut App,
) {
    if shown.is_empty() {
        return;
    }
    let key = event.keystroke.key.as_str();
    let option_focused = nav
        .read(cx)
        .handles
        .iter()
        .any(|handle| handle.is_focused(window));
    let step = match key {
        "down" => 1,
        "up" => -1,
        "pagedown" => 10,
        "pageup" => -10,
        _ => return,
    };
    // Left and right stay with the search caret. Down from the field enters
    // the list; Tab from the field still walks Show All and the first options.
    if !option_focused && !search.is_focused(window) {
        return;
    }
    column_picker_step(
        step,
        nav,
        shown,
        search.is_focused(window),
        None,
        table,
        window,
        cx,
    );
}

#[allow(clippy::too_many_arguments)]
fn column_picker_step(
    step: isize,
    nav: &Entity<ColumnPickerNav>,
    shown: &[usize],
    from_search: bool,
    leave_to: Option<&FocusHandle>,
    table: &Entity<TableState<ResultGrid>>,
    window: &mut Window,
    cx: &mut App,
) {
    if shown.is_empty() {
        return;
    }
    let option_focused = nav
        .read(cx)
        .handles
        .iter()
        .any(|handle| handle.is_focused(window));
    let current = nav
        .read(cx)
        .handles
        .iter()
        .enumerate()
        .find_map(|(index, handle)| handle.is_focused(window).then_some(index))
        .and_then(|column| shown.iter().position(|&shown| shown == column))
        .unwrap_or_else(|| {
            if from_search && step > 0 {
                usize::MAX
            } else {
                nav.read(cx).cursor
            }
        });
    let dir = if step >= 0 { 1 } else { -1 };
    let next = if current == usize::MAX {
        column_picker_enabled_position(shown, table, cx, 0, 1)
    } else {
        let raw = current.saturating_add_signed(step).min(shown.len() - 1);
        if raw == current {
            None
        } else {
            column_picker_enabled_position(shown, table, cx, raw, dir)
        }
    };
    let Some(next) = next.filter(|&next| current == usize::MAX || next != current) else {
        // Tab and Shift-Tab leave the list at its ends. Stopping here would
        // trap the keyboard; Down and Page Down stay clamped.
        if option_focused && let Some(search) = leave_to {
            search.focus(window, cx);
            cx.stop_propagation();
            return;
        }
        if option_focused || from_search {
            cx.stop_propagation();
        }
        return;
    };
    let column = shown[next];
    nav.update(cx, |nav, _| {
        nav.cursor = next;
        nav.pending_focus = Some(column);
        nav.scroll
            .scroll_to_item(next, gpui::ScrollStrategy::Nearest);
    });
    cx.stop_propagation();
    window.refresh();
}

/// Whether the view in front is sorted in memory, on any grid with columns to
/// click. `None` where there is nothing to sort, or no choice in how: the
/// status bar's Server and Client, and the palette's rows for them.
pub(crate) fn view_sorts_on_client(profile: &Profile, cx: &App) -> Option<bool> {
    let session = &profile.session;
    // Memory is the only choice there, so there is no choice to show.
    if !profile.config.engine().sorts_on_server() {
        return None;
    }
    match session.active {
        Tab::Object(_) => relation_preview(session).and(session.sorting(session.active)),
        Tab::Query(_) => session
            .active_results()
            .filter(|results| !results.read(cx).delegate().columns().is_empty())
            .and(session.sorting(session.active)),
    }
    .map(|sorting| sorting.client_keys().is_some())
}

/// Who orders the view in front.
pub(crate) fn render_view_sorting(
    profile: &Profile,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let t = *theme(cx);
    view_sorts_on_client(profile, cx).map(|client| {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_faint)
                    .child(crate::i18n::t("palette.sort")),
            )
            .children(
                [
                    (false, crate::i18n::t("settings.sorting.server")),
                    (true, crate::i18n::t("settings.sorting.client")),
                ]
                .map(|(choice, label)| {
                    choice_chip(
                        ("view-sorting", choice as usize),
                        label,
                        choice == client,
                        cx,
                        move |workspace, window, cx| workspace.set_view_sorting(choice, window, cx),
                    )
                }),
            )
            .into_any_element()
    })
}

/// The element name of a chip, or of `part` of it (`context`, `tint`), for a
/// test to find. `profile` is in it because two connections' tabs can share an
/// id.
pub(crate) fn chip_selector(part: &str, profile: &str, tab: Tab) -> String {
    let (kind, id) = match tab {
        Tab::Query(id) => ('q', id),
        Tab::Object(id) => ('o', id),
    };
    match part {
        "" => format!("tab-chip-{profile}-{kind}{id}"),
        part => format!("tab-chip-{part}-{profile}-{kind}{id}"),
    }
}

/// What a chip says besides the tab's name: the connection it belongs to in
/// complex mode, where one strip holds several, and the database (and schema)
/// it is bound to in either.
pub(crate) fn chip_context(profile: &Profile, tab: Tab, complex: bool) -> Option<String> {
    let binding = profile.binding_of(tab).map(|binding| binding.label());
    match (complex, binding) {
        (true, Some(binding)) => Some(format!("{} \u{b7} {binding}", profile.name)),
        (true, None) => Some(profile.name.clone()),
        (false, binding) => binding,
    }
}

/// The edit mode of the view in front, where there is a choice of one: `None`
/// on anything but a relation's rows, and on a target whose relations are not
/// edited. The status bar's menu and the palette's rows for it.
pub(crate) fn view_edit_mode(profile: &Profile) -> Option<EditMode> {
    let session = &profile.session;
    // The target is asked, never the engine. Every target whose relations are
    // edited has Classic and Draft to choose between; which offer Row is
    // `EditMode::offered`'s to say.
    (relation_preview(session).is_some() && profile.config.target().edits_relations())
        .then(|| session.edit_mode(session.active))
}

/// How the view in front sends its edits: Classic and Draft hold them for a
/// review, Row sends a row's own `UPDATE`.
pub(crate) fn render_edit_mode(
    profile: &Profile,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    if !profile.session.shows_table(cx) {
        return None;
    }
    let t = *theme(cx);
    let target = profile.config.target();
    view_edit_mode(profile).map(|mode| {
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_faint)
                    .child(crate::i18n::t("settings.keyboard.edit")),
            )
            // One menu rather than a chip per mode: three chips cost the bar
            // the room its other controls need on a narrow window.
            .child(
                div().debug_selector(|| "edit-mode".into()).child(
                    button("edit-mode", mode.label(), Tone::Quiet, Control::Compact, t)
                        .child(
                            icon(icon::CHEVRON_DOWN)
                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                .text_color(t.text_faint),
                        )
                        .dropdown_menu(move |menu, _, _| {
                            EditMode::offered(target).fold(menu, |menu, choice| {
                                menu.menu_with_check(
                                    choice.label(),
                                    choice == mode,
                                    Box::new(SetEditMode { mode: choice }),
                                )
                            })
                        }),
                ),
            )
            .into_any_element()
    })
}

/// What the button over staged edits says it does: a Row view saves the row,
/// a Classic or Draft view applies the edits through the review.
pub(crate) fn apply_label(mode: Option<EditMode>) -> &'static str {
    match mode {
        Some(EditMode::Row) => crate::i18n::t("views.save_row"),
        _ => crate::i18n::t("views.apply_edits"),
    }
}

/// Transaction control: whether each statement commits on its own, and the
/// way to end one that is open.
///
/// Only where the engine has a transaction for the user to drive, and only on
/// a live connection: every control here writes a statement into the buffer
/// and runs it, and with nothing connected there is nothing to run it on.
pub(crate) fn render_transaction(
    profile: &Profile,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    if profile.config.engine().begins_transaction().is_none() || profile.connection().is_none() {
        return None;
    }
    let t = *theme(cx);
    let (auto_commit, open) = (profile.auto_commit, profile.in_transaction);
    // Only Roll back ends a failed transaction: a COMMIT would roll it back.
    let failed = profile.transaction_failed();
    let mut control = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_faint)
                .child("Tx"),
        )
        .children(
            [
                (true, crate::i18n::t("agent.policy.auto")),
                (false, crate::i18n::t("views.manual")),
            ]
            .map(|(choice, label)| {
                choice_chip(
                    ("auto-commit", choice as usize),
                    label,
                    choice == auto_commit,
                    cx,
                    move |workspace, window, cx| {
                        // One action that flips, two chips that name a side:
                        // clicking the one already lit would flip it away from
                        // what it says. Read now rather than at render, since a
                        // run since then may have changed it.
                        let current = workspace.profile().map(|profile| profile.auto_commit);
                        if current.is_some_and(|current| current != choice) {
                            workspace.toggle_auto_commit(&ToggleAutoCommit, window, cx);
                        }
                    },
                )
            }),
        );
    if open {
        control = control
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_color(t.text_muted)
                    .child(match failed {
                        true => crate::i18n::t("status.tx_failed"),
                        false => crate::i18n::t("status.tx_open"),
                    }),
            )
            .children((!failed).then(|| {
                button(
                    "commit-transaction",
                    crate::i18n::t("toolbar.commit"),
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                    workspace.commit_transaction(&CommitTransaction, window, cx);
                }))
            }))
            .child(
                button(
                    "rollback-transaction",
                    crate::i18n::t("toolbar.roll_back"),
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                    workspace.rollback_transaction(&RollbackTransaction, window, cx);
                })),
            );
    }
    Some(control.into_any_element())
}

/// Give each chip its first position in the dragged order, falling back to
/// the default order for unplaced chips. Closed tabs leave gaps in the ranks
/// but have no element to draw.
fn flat_chips<T>(keys: &[TabKey], chips: Vec<T>, order: &[TabKey]) -> Vec<(usize, T)> {
    let mut positions = HashMap::with_capacity(keys.len());
    for (rank, key) in order.iter().chain(keys).enumerate() {
        positions.entry(key).or_insert(rank);
    }
    let mut placed: Vec<_> = keys
        .iter()
        .zip(chips)
        .map(|(key, chip)| (positions[key], chip))
        .collect();
    placed.sort_by_key(|(rank, _)| *rank);
    placed
}

/// The tab strip. It sits directly above the tab's surface and starts where the
/// editor's text does, so a tab labels the surface under it rather than the
/// window. The active tab sits over a rail on the strip's hairline. Glass
/// adds a tint to keep the active label legible against the backdrop.
#[allow(clippy::too_many_arguments)]
fn render_tab_strip(
    front: &Profile,
    pane: Option<&crate::session::Pane>,
    focused: bool,
    profiles: &[Profile],
    mode: ViewMode,
    color_titlebar: bool,
    (chrome_zoom, editor_zoom, grid_zoom): (u32, u32, u32),
    strip: &TabStrip,
    keybindings: &HashMap<String, String>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let workspace = cx.entity().downgrade();
    let session = &front.session;
    let pane_id = pane.map_or(0, |p| p.id);

    let split = pane.is_some();
    let current = pane.map_or(session.active, |p| p.selected.tab);
    let runnable = session.editor(current).is_some();
    let complex = mode == ViewMode::Complex || split;
    let code = fonts(cx).editor.clone();

    // Full height, so the rail at its foot lands on the strip's hairline.
    // Bounded both ways and the name ellipsized, so a chip's width does not
    // follow its name and the strip stops jumping as tabs open and close.
    let chip = |active: bool, group: &str| {
        div()
            .group(SharedString::from(group.to_string()))
            .relative()
            .h_full()
            .min_w(px(layout::chrome(layout::TAB_MIN_WIDTH)))
            .max_w(px(layout::chrome(layout::TAB_MAX_WIDTH)))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .pl(px(layout::SPACE_SM))
            .pr(px(layout::SPACE_XS))
            .map(|tab| match active {
                true => tab.text_color(t.text).when(t.is_glass, |tab| {
                    tab.bg(t.element_active).font_weight(FontWeight::MEDIUM)
                }),
                false => tab.text_color(t.text_muted).hover(|style| {
                    let style = style.text_color(t.text);
                    if t.is_glass {
                        style.bg(t.element_hover)
                    } else {
                        style
                    }
                }),
            })
    };
    // Colour marks the one tab that matters: behind it, every icon is the
    // muted ink of its name, unless its connection is coloured.
    let tab_icon = |active: bool, path: &'static str| -> AnyElement {
        match active {
            true => row_icon(t, path).into_any_element(),
            false => icon(path)
                .size(px(layout::chrome(layout::ICON_SIZE)))
                .text_color(t.text_muted)
                .into_any_element(),
        }
    };
    let name_label = |name: String| {
        div()
            // Gives way to the connection after it, whose width is capped so
            // the name keeps most of a crowded chip: it should still say
            // which table it is, and the label whose.
            .min_w_0()
            .max_w(px(layout::chrome(layout::TAB_NAME_MAX_WIDTH)))
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(name)
    };
    // The close button sits in front always, behind only under the pointer.
    // An unsaved file's dot holds the slot until the pointer comes for it.
    let close_slot = |shown: bool, group: &str| {
        div()
            .flex_shrink_0()
            // At the chip's right edge however short the name, so a chip held
            // at its minimum width keeps its button where the others do.
            .ml_auto()
            .when(!shown, |slot| slot.opacity(0.))
            .group_hover(SharedString::from(group.to_string()), |style| {
                style.opacity(1.)
            })
    };
    // The connection a tab runs on and the database it is bound to, after its
    // name. A chip of another connection is the only way to tell whose tab it
    // is.
    let context_label = |profile: &Profile, tab: Tab| {
        let text = chip_context(profile, tab, complex)?;
        Some(
            div()
                .debug_selector({
                    let name = chip_selector("context", &profile.id, tab);
                    move || name
                })
                .flex_shrink_0()
                .max_w(px(layout::chrome(layout::TAB_CONTEXT_MAX_WIDTH)))
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                // In the chip's own ink, smaller: it tells two tabs of one
                // name apart, so it has to read as well as the name does.
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .child(text),
        )
    };
    // A coloured connection's chips wear its colour, as its titlebar and its
    // sidebar row do, while the setting that colours them is on: the rail in
    // front is in the connection's ink rather than the accent, and every one
    // of its chips draws its icon in that ink, since in complex mode the
    // strip mixes connections and the colour is the one way to tell them
    // apart at a glance. The icon rather than a mark of its own: a dot reads
    // as the unsaved file's, and a faint rail under every tab as a row of
    // half-selected tabs.
    let tint_of = |profile: &Profile| profile.color.filter(|_| complex && color_titlebar);
    let tinted_icon = |color: ConnectionColor, profile: &Profile, tab: Tab, path: &'static str| {
        div()
            .debug_selector({
                let name = chip_selector("tint", &profile.id, tab);
                move || name
            })
            .flex()
            .flex_shrink_0()
            .child(
                icon(path)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(color.ink(t)),
            )
            .into_any_element()
    };
    let rail = |active: bool, tint: Option<ConnectionColor>, group: &str| {
        // `a_tab_rail_reads_in_every_theme` holds the rail in front against
        // the chrome under it.
        let (rest, hover) = match active {
            true => (
                tint.map_or(t.tab_rail(), |color| color.ink(t)).alpha(1.),
                None,
            ),
            false => (t.text.alpha(0.), Some(t.text.alpha(0.2))),
        };
        div()
            .absolute()
            .bottom_0()
            .left(px(layout::SPACE_XS))
            .right(px(layout::SPACE_XS))
            .h(px(2.))
            .rounded_full()
            .bg(rest)
            .when_some(hover, |rail, hover| {
                rail.group_hover(SharedString::from(group.to_string()), move |style| {
                    style.bg(hover)
                })
            })
    };

    // Middle-click closes the tab, as it does in every browser and editor,
    // through the same guard on unapplied edits as `cmd+w`. A chip of another
    // connection brings it forward first: a close acts on the connection in
    // front, and two connections' tabs can share an id.
    let close_on_middle_click = |chip: Stateful<Div>, index: usize, target: Tab| {
        let workspace = workspace.clone();
        chip.on_aux_click(move |event, window, cx| {
            if !event.is_middle_click() {
                return;
            }
            _ = workspace.update(cx, |workspace, cx| {
                workspace.close_chip(index, target, window, cx);
            });
        })
    };

    // One chip per unsaved buffer, numbered in strip order. There used to be
    // exactly one, because there used to be exactly one editor.
    // A chip that follows the pointer while it is being dragged, and reports
    // where it sits for the drag that may start from it. The others slide by
    // however far the drag has made room.
    let drag_layout = strip.drag.as_ref().map(|drag| (drag, drag.layout()));
    let owner = cx.entity();
    let animate = cx.animations_enabled();
    let draggable = |chip: Stateful<Div>, key: TabKey, profile: &Profile, tab: Tab| {
        let is_front = profile.id == front.id;
        let target = drag_layout
            .as_ref()
            .filter(|_| is_front && !split)
            .and_then(|(drag, layout)| {
                let at = drag.slots.iter().position(|slot| slot.key == key)?;
                Some((layout.offsets[at], drag.key == key))
            });
        let held = target.is_some_and(|(_, held)| held);
        // The chip in hand is where the pointer has it; the rest glide to
        // where the drag has made room, or back to nothing once it is over.
        let offset = match target {
            Some((offset, held)) if held || !animate => {
                strip.shift.place(&key, offset);
                offset
            }
            Some((offset, _)) => strip.shift.glide(&key, offset),
            None if is_front && !split && !animate => {
                strip.shift.place(&key, 0.);
                0.
            }
            None if is_front && !split => strip.shift.glide(&key, 0.),
            None => 0.,
        };
        let begin = owner.clone();
        let before = crate::session::PaneTab::new(profile, tab);

        let source = DragTab {
            workspace: owner.entity_id(),
            pane: pane_id,
            profile: profile.id.clone(),
            tab,
        };
        let (begin_key, bounds_key) = (key.clone(), key);
        let bounds = strip.bounds.clone();
        chip.relative()
            .left(px(offset))
            // Lifted: a chip with no fill of its own would be a name sliding
            // over the names it passes.
            .when(held, |chip| {
                chip.bg(t.overlay).rounded(px(layout::RADIUS_CONTROL))
            })
            .on_drag(source, move |source, grab, window, cx| {
                let pointer = f32::from(window.mouse_position().x);
                begin.update(cx, |workspace, cx| {
                    let label = workspace
                        .profiles
                        .iter()
                        .find(|p| p.id == source.profile)
                        .map(|p| pane_label(p, tab).1)
                        .unwrap_or_default();
                    if !split && is_front {
                        workspace.begin_tab_drag(begin_key.clone(), pointer, cx);
                    }
                    workspace.drag_label(source, grab, label.into(), cx)
                })
            })
            .when(split, |chip| {
                chip.on_drop(cx.listener(move |w, drag: &DragTab, window, cx| {
                    w.drop_pane(drag, pane_id, None, Some(before.clone()), window, cx);
                    cx.stop_propagation();
                }))
            })
            .on_prepaint(move |chip, _, _| {
                if split || !is_front {
                    return;
                }
                let mut bounds = bounds.borrow_mut();
                match bounds.iter_mut().find(|(key, _)| *key == bounds_key) {
                    Some(entry) => entry.1 = chip,
                    None => bounds.push((bounds_key, chip)),
                }
            })
    };
    // A chip's last wiring: middle click, context menu, and drag where available.
    //
    // Horizontal reorder bounds use connection-local keys. Edge drops carry the owner too.
    let wire = |chip: Stateful<Div>, key: TabKey, index: usize, tab: Tab| {
        use gpui_component::menu::ContextMenuExt as _;

        let owner = profiles[index].id.clone();
        let workspace = workspace.clone();
        let chip = close_on_middle_click(chip, index, tab);
        draggable(chip, key, &profiles[index], tab)
            .context_menu(move |menu, _, cx| Workspace::tab_menu(&workspace, &owner, tab, menu, cx))
            .into_any_element()
    };

    let file_label = crate::explorer::file_labeler(
        profiles
            .iter()
            .flat_map(|profile| &profile.session.queries)
            .filter_map(|tab| tab.file.as_ref())
            .map(|file| file.path.as_path()),
    );

    // The chips of one connection, in the order its strip keeps them.
    let chips_of = |index: usize, profile: &Profile| -> Vec<(usize, AnyElement)> {
        let session = &profile.session;
        let is_front = profile.id == front.id;
        let pid = profile.id.as_str();
        let tint = tint_of(profile);
        // The chip in front is one of the connection in front only; every
        // connection keeps its own tab in front for when it comes back.
        let active_is = |tab: Tab| is_front && current == tab;
        let rail_of = |tab: Tab, group: &str| rail(active_is(tab), tint, group);
        let icon_of = |tab: Tab, path: &'static str| match tint {
            Some(color) => tinted_icon(color, profile, tab, path),
            None => tab_icon(active_is(tab), path),
        };
        let mut tabs = session
            .queries
            .iter()
            .filter(|tab| tab.file.is_none())
            .enumerate()
            .map(|(position, tab)| {
                let id = tab.id;
                let this = Tab::Query(id);
                let group = format!("unsaved-query-tab-{pid}-{id}");
                let open_workspace = workspace.clone();
                let close_workspace = workspace.clone();
                let label = scratch_label(position);
                let active = active_is(this);
                chip(active, &group)
                    .id(SharedString::from(format!("unsaved-query-tab-{pid}-{id}")))
                    .debug_selector({
                        let name = chip_selector("", pid, this);
                        move || name
                    })
                    .child(rail_of(this, &group))
                    // A pen, not a file: an unsaved buffer is a place to write, and
                    // the distinction is what makes the saved tabs read as files.
                    .child(icon_of(this, icon::SCRATCH_QUERY))
                    .child(name_label(label))
                    .children(context_label(profile, this))
                    .child(
                        close_slot(active, &group).child(
                            icon_button(
                                SharedString::from(format!("close-unsaved-query-{pid}-{id}")),
                                icon::CLOSE,
                                Tone::Quiet,
                                Control::Inline,
                                t,
                            )
                            .tooltip(crate::i18n::t("palette.close_tab"))
                            .on_click(move |_, window, cx| {
                                // Or the chip underneath activates the tab
                                // this just closed, in the same click.
                                cx.stop_propagation();
                                _ = close_workspace.update(cx, |workspace, cx| {
                                    workspace.close_chip(index, this, window, cx);
                                });
                            }),
                        ),
                    )
                    .on_click(move |_, window, cx| {
                        _ = open_workspace.update(cx, |workspace, cx| {
                            workspace.activate_chip(index, this, window, cx);
                        });
                    })
                    .map(|chip| wire(chip, TabKey::Unsaved(id), index, this))
            })
            .collect::<Vec<_>>();

        // A file tab's chip closes like any other: the file stays where it is.
        tabs.extend(session.queries.iter().filter_map(|tab| {
            let path = tab.file.as_ref()?.path.clone();
            let id = tab.id;
            let this = Tab::Query(id);
            let group = format!("file-tab-{pid}-{id}");
            let open_workspace = workspace.clone();
            let close_workspace = workspace.clone();
            let dirty = tab.dirty;
            let active = active_is(this);
            Some(
                chip(active, &group)
                    .id(SharedString::from(format!("file-tab-{pid}-{id}")))
                    .debug_selector({
                        let name = chip_selector("", pid, this);
                        move || name
                    })
                    .child(rail_of(this, &group))
                    .tooltip({
                        let path = path.display().to_string();
                        move |window, cx| Tooltip::new(path.clone()).build(window, cx)
                    })
                    .child(icon_of(
                        this,
                        saved_query_icon(profile.config.engine().syntax()),
                    ))
                    .child(name_label(file_label(&path)))
                    .children(context_label(profile, this))
                    .child(
                        // An unsaved file's dot sits where the close button
                        // goes, and gives way to it under the pointer.
                        div()
                            .relative()
                            .flex_shrink_0()
                            .ml_auto()
                            .child(
                                close_slot(active && !dirty, &group).child(
                                    icon_button(
                                        SharedString::from(format!("close-file-tab-{pid}-{id}")),
                                        icon::CLOSE,
                                        Tone::Quiet,
                                        Control::Inline,
                                        t,
                                    )
                                    .tooltip(crate::i18n::t("palette.close_tab"))
                                    .on_click(
                                        move |_, window, cx| {
                                            // Or the chip underneath activates
                                            // the tab this just closed, in the
                                            // same click.
                                            cx.stop_propagation();
                                            _ = close_workspace.update(cx, |workspace, cx| {
                                                workspace.close_chip(index, this, window, cx);
                                            });
                                        },
                                    ),
                                ),
                            )
                            .when(dirty, |slot| {
                                slot.child(
                                    div()
                                        .debug_selector({
                                            let name = chip_selector("dirty", pid, this);
                                            move || name
                                        })
                                        .absolute()
                                        .inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .group_hover(group, |style| style.opacity(0.))
                                        .child(div().size(px(6.)).rounded_full().bg(t.text)),
                                )
                            }),
                    )
                    .on_click(move |_, window, cx| {
                        _ = open_workspace.update(cx, |workspace, cx| {
                            workspace.activate_chip(index, this, window, cx);
                        });
                    })
                    .map(|chip| wire(chip, TabKey::File(path), index, this)),
            )
        }));

        // Opened objects sit after the queries, in the order they were opened.
        tabs.extend(session.objects.iter().map(|object| {
            let id = object.id;
            let this = Tab::Object(id);
            let group = format!("object-tab-{pid}-{id}");
            let open_workspace = workspace.clone();
            let close_workspace = workspace.clone();
            let active = active_is(this);
            chip(active, &group)
                .id(SharedString::from(format!("object-tab-{pid}-{id}")))
                .debug_selector({
                    let name = chip_selector("", pid, this);
                    move || name
                })
                .child(rail_of(this, &group))
                .child(icon_of(this, object_glyph(object)))
                .child(name_label(object.label().to_string()))
                .when(
                    matches!(&object.body,crate::session::ObjectBody::Board(s) if s.unsaved(cx)),
                    |chip| {
                        let name = chip_selector("dirty", pid, this);
                        chip.child(
                            div()
                                .debug_selector(move || name)
                                .flex_shrink_0()
                                .size(px(6.))
                                .rounded_full()
                                .bg(t.text),
                        )
                    },
                )
                // One relation can have as many tabs as it has filters (spec §6.3),
                // so a strip that labelled them all `customers` would cost a click
                // each to tell apart. Bounded and ellipsized: a filter can be long.
                // Muted text in the editor's face rather than a pill: a pill in
                // a tab would read as a control inside it. Not faint, which is
                // under any floor in some light themes at this size.
                .children((!object.filter().is_empty()).then(|| {
                    div()
                        .max_w(px(120.))
                        .min_w_0()
                        .font_family(code.clone())
                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                        .text_color(t.text_muted)
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(object.filter().to_string())
                }))
                .children(context_label(profile, this))
                .child(
                    close_slot(active, &group).child(
                        icon_button(
                            SharedString::from(format!("close-object-{pid}-{id}")),
                            icon::CLOSE,
                            Tone::Quiet,
                            Control::Inline,
                            t,
                        )
                        .tooltip(crate::i18n::t("palette.close_tab"))
                        .on_click(move |_, window, cx| {
                            // Or the chip underneath activates the tab
                            // this just closed, in the same click.
                            cx.stop_propagation();
                            _ = close_workspace.update(cx, |workspace, cx| {
                                workspace.close_chip(index, this, window, cx);
                            });
                        }),
                    ),
                )
                .on_click(move |_, window, cx| {
                    _ = open_workspace.update(cx, |workspace, cx| {
                        workspace.activate_chip(index, this, window, cx);
                    });
                })
                .map(|chip| wire(chip, TabKey::Object(id), index, this))
        }));

        let default_keys = session.default_chips();
        let Some(pane) = pane else {
            return flat_chips(&default_keys, tabs, &session.tab_order);
        };
        default_keys
            .into_iter()
            .zip(tabs)
            .filter_map(|(key, chip)| {
                let tab = session.tab_of(&key)?;
                let position = pane
                    .tabs
                    .iter()
                    .position(|v| v.profile == profile.id && v.tab == tab)?;
                Some((position, chip))
            })
            .collect()
    };
    let mut tabs: Vec<_> = profiles
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            pane.map_or(complex || p.id == front.id, |group| {
                group.tabs.iter().any(|v| v.profile == p.id)
            })
        })
        .flat_map(|(index, profile)| chips_of(index, profile))
        .collect();
    if split {
        tabs.sort_by_key(|(i, _)| *i);
    }
    let tabs = tabs.into_iter().map(|(_, chip)| chip);

    // 100% is not information; a pane's readout appears only once its zoom
    // has somewhere to return to.
    let zoom: Vec<String> = [
        (crate::i18n::t("settings.font.chrome"), chrome_zoom, true),
        (
            crate::i18n::t("settings.keyboard.group.editor"),
            editor_zoom,
            runnable,
        ),
        (
            crate::i18n::t("settings.font.grid"),
            grid_zoom,
            session.active_results().is_some(),
        ),
    ]
    .into_iter()
    .filter(|&(_, percent, shown)| shown && percent != 100)
    .map(|(pane, percent, _)| format!("{pane} {percent}%"))
    .collect();
    let new_workspace = workspace.clone();

    div()
        .relative()
        .h(px(layout::chrome(layout::TAB_HEIGHT)))
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .px(px(layout::SPACE_SM))
        // Between the tabs and whatever is under them: the editor, the
        // filters, or the Structure bar. Drawn under the tabs rather than as
        // the strip's border, which the scrolling tabs would be clipped above,
        // so the rail in front can lie over it.
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(1.))
                .bg(if focused && split {
                    t.accent.opaque()
                } else {
                    t.border
                }),
        )
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .child(
            div()
                .id("query-tabs-scroll")
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS / 2.))
                .overflow_x_scroll()
                .smooth_scroll(&smooth_scoped(
                    "tab-strip",
                    pane.map_or_else(String::new, |p| format!("pane-{}", p.id)),
                    cx,
                ))
                .when(split, |bar| {
                    bar.on_drop(cx.listener(move |w, drag: &DragTab, window, cx| {
                        w.drop_pane(drag, pane_id, None, None, window, cx)
                    }))
                })
                .on_drag_move::<DragTab>({
                    let workspace = workspace.clone();
                    move |event, _, cx| {
                        if !event.bounds.contains(&event.event.position) {
                            _ = workspace.update(cx, |w, cx| w.move_tab_drag(None, cx));
                            return;
                        }
                        let pointer = f32::from(event.event.position.x);
                        _ = workspace.update(cx, |workspace, cx| {
                            workspace.move_tab_drag(Some(pointer), cx);
                        });
                    }
                })
                .on_mouse_up(gpui::MouseButton::Left, {
                    let workspace = workspace.clone();
                    move |_, _, cx| {
                        _ = workspace.update(cx, |workspace, cx| workspace.end_tab_drag(cx));
                    }
                })
                .on_mouse_up_out(gpui::MouseButton::Left, {
                    let workspace = workspace.clone();
                    move |_, _, cx| {
                        _ = workspace.update(cx, |workspace, cx| workspace.cancel_tab_drag(cx));
                    }
                })
                .children(tabs),
        )
        .child(
            // Outside the scrolling strip and shrink-proof, so a strip full
            // enough to scroll never scrolls this out of reach with it.
            div().flex_shrink_0().child(
                icon_button(
                    "new-query-tab",
                    icon::PLUS,
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .tooltip_with_action(crate::i18n::t("toolbar.new_query"), &NewQuery, None)
                .on_click(move |_, window, cx| {
                    _ = new_workspace.update(cx, |workspace, cx| {
                        workspace.new_query(&NewQuery, window, cx);
                    });
                }),
            ),
        )
        .children(session.is_open(session.active).then(|| {
            let hint = |title: &str, action| {
                let chord = chord_hint(action, keybindings);
                if chord.is_empty() {
                    title.to_owned()
                } else {
                    format!("{title}  {chord}")
                }
            };
            let items = [
                (
                    crate::i18n::t("menu.split_right"),
                    "split_right",
                    "split-right",
                ),
                (
                    crate::i18n::t("menu.split_left"),
                    "split_left",
                    "split-left",
                ),
                (crate::i18n::t("menu.split_up"), "split_up", "split-up"),
                (
                    crate::i18n::t("menu.split_down"),
                    "split_down",
                    "split-down",
                ),
            ]
            .map(|(label, key, id)| (label, chord_hint(key, keybindings), id));

            div()
                .flex()
                .flex_shrink_0()
                .child(
                    icon_button("split-menu", icon::SPLIT, Tone::Quiet, Control::Compact, t)
                        .debug_selector(move || {
                            if focused {
                                "split-menu".into()
                            } else {
                                format!("split-menu-{pane_id}")
                            }
                        })
                        .tooltip(crate::i18n::t("views.split_pane"))
                        .dropdown_menu(move |menu, _, _| {
                            let mut menu = menu.min_w(px(layout::chrome(210.))).scrollable(false);
                            let actions: [Box<dyn gpui::Action>; 4] = [
                                Box::new(SplitRight),
                                Box::new(SplitLeft),
                                Box::new(SplitUp),
                                Box::new(SplitDown),
                            ];
                            for ((label, chord, id), action) in
                                items.clone().into_iter().zip(actions)
                            {
                                menu = menu.item(
                                    PopupMenuItem::element(move |_, _| {
                                        div()
                                            .debug_selector(move || id.into())
                                            .flex()
                                            .flex_1()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(layout::SPACE_MD))
                                            .child(label)
                                            .child(
                                                div().text_color(t.text_muted).child(chord.clone()),
                                            )
                                    })
                                    .action(action),
                                );
                            }
                            if split {
                                menu.separator()
                                    .menu(crate::i18n::t("menu.hide_pane"), Box::new(HidePane))
                            } else {
                                menu
                            }
                        }),
                )
                .children(split.then(|| {
                    icon_button(
                        "toggle-split",
                        icon::MAXIMIZE,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(move || {
                        if focused {
                            "toggle-split".into()
                        } else {
                            format!("toggle-split-{pane_id}")
                        }
                    })
                    .tooltip(hint(
                        crate::i18n::t("views.exit_split_screen"),
                        "toggle_split",
                    ))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleSplit), cx))
                }))
        }))
        .children((!zoom.is_empty()).then(|| {
            div()
                .flex_shrink_0()
                .text_color(t.text_faint)
                .child(crate::i18n::tf(
                    "views.resets",
                    &[
                        ("zoom_join", &(zoom.join(" · "))),
                        ("keycap_text_secondary_0", &(keycap_text("secondary-0"))),
                    ],
                ))
        }))
        .into_any_element()
}

/// What acts on a query's buffer, between the editor and the rows it produces:
/// the Data/Plan pair on the left, saving and running it on the right.
fn render_query_toolbar(
    in_split: bool,
    session: &Session,
    target: Target,
    custom_limit: Option<&(LimitTarget, Entity<InputState>)>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    // Drawn only once there is a plan to turn to. Before that the pair would be
    // a control with one working half, which is the same as no control at all.
    // Nor while the pane it flips is hidden.
    let plan_toggle = session
        .active_query_tab()
        .filter(|tab| tab.flips_to_plan() && !tab.results_hidden)
        .map(|tab| {
            div()
                .flex_shrink_0()
                .flex()
                .gap(px(layout::SPACE_XS))
                .child(preview_tab(
                    "Data",
                    crate::i18n::t("toolbar.data"),
                    icon::TABLE,
                    tab.plan_shown().is_none() && !tab.messages_shown(),
                    Command::ShowPlan(false),
                    cx,
                ))
                .child(preview_tab(
                    "Plan",
                    crate::i18n::t("views.plan"),
                    icon::PLAN,
                    tab.plan_shown().is_some(),
                    Command::ShowPlan(true),
                    cx,
                ))
        });

    // Only over rows read from one table with its key: what the grid
    // writes its edits back to is what the new row is inserted into. Named,
    // since a queue's results can each be a different table.
    let new_row = session
        .query_insert_target(target, cx)
        .map(|(_, table, _)| {
            insert_button(
                "new-row",
                crate::i18n::tf("views.insert_in", &[("table", &table)]),
                t,
            )
        });

    // First on the bar that is the editor/results boundary, and on every query
    // tab: an empty pane is exactly the room someone writing DDL wants back.
    let results_toggle = session.active_query_tab().map(|tab| {
        let label = if tab.results_hidden {
            crate::i18n::t("views.show_results_2")
        } else {
            crate::i18n::t("views.hide_results")
        };
        icon_button(
            "toggle-results",
            icon::RESULTS,
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .tooltip_with_action(label, &ToggleResults, None)
        .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleResults), cx))
    });

    control_row()
        .gap(px(layout::SPACE_SM))
        .id("query-toolbar")
        .overflow_x_scroll()
        .when(t.is_glass, |bar| bar.bg(t.surface.alpha(0.42)).border_b_1())
        // Between the buffer and this bar; the split's handle is under it.
        .border_t_1()
        .border_color(t.border)
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .children(results_toggle)
        .children(plan_toggle)
        .children(result_view_tabs(session, cx))
        .child(div().flex_1())
        .children(new_row)
        .children(
            session
                .active_query_tab()
                .filter(|_| !in_split)
                .map(|tab| query_actions(tab, target.engine, custom_limit, false, cx)),
        )
        .into_any_element()
}

/// In a split these sit above the buffer so Run stays in the same place
/// when results open, close or grow in either pane.
fn query_actions(
    tab: &QueryTab,
    engine: Engine,
    custom_limit: Option<&(LimitTarget, Entity<InputState>)>,
    split: bool,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let t = *theme(cx);
    let target = LimitTarget::Query(tab.editor.entity_id());
    let editing = custom_limit
        .filter(|(editing, _)| *editing == target)
        .map(|(_, input)| input);
    let editor = tab.editor.entity_id();
    // Tab ids repeat across connections. Never run a different buffer
    // if the target changed between pointer down and release.
    let owns_buffer = move |workspace: &Workspace| workspace.owns_query_editor(editor);
    let run = if t.is_glass {
        let enabled = !split || !matches!(tab.query, QueryState::Running { .. });
        crate::ui::accent_button(
            "run-query",
            crate::i18n::t("toolbar.run"),
            enabled,
            Control::Compact,
            t,
            cx,
        )
        .child(
            icon(icon::RUN)
                .size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.on_accent),
        )
    } else if split {
        icon_label_button(
            "run-query",
            icon::RUN,
            crate::i18n::t("toolbar.run"),
            Tone::Primary,
            Control::Compact,
            t,
        )
        .disabled(matches!(tab.query, QueryState::Running { .. }))
    } else {
        icon_button("run-query", icon::RUN, Tone::Primary, Control::Compact, t)
    };
    let id = tab.id;
    let tools = div()
        .id("query-tools")
        .min_w_0()
        .overflow_x_scroll()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .child(
            icon_button("save-query", icon::SAVE, Tone::Quiet, Control::Compact, t)
                .tooltip_with_action(crate::i18n::t("toolbar.save"), &SaveQuery, None)
                .on_click(cx.listener(move |workspace, _, window, cx| {
                    if owns_buffer(workspace) {
                        workspace.save_query(&SaveQuery, window, cx);
                    }
                })),
        )
        .child(row_limit_menu(target, tab.row_limit, editing, t))
        // Beside Run, because it asks about the same statement Run would run.
        // A menu rather than a button: the two modes differ by whether the
        // statement is executed, and a single button would have to pick one of
        // those on the user's behalf. Absent on an engine with no mode at all,
        // rather than a menu with nothing in it.
        .children(
            ExplainMode::ALL
                .into_iter()
                .any(|mode| engine.explain_prefix(mode).is_some())
                .then(|| {
                    icon_button(
                        "explain-query",
                        icon::PLAN,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip_with_action(
                        crate::i18n::t("toolbar.explain"),
                        &ExplainQuery {
                            mode: ExplainMode::Plan,
                        },
                        None,
                    )
                    .dropdown_menu(move |menu, _, _| {
                        ExplainMode::ALL
                            .into_iter()
                            // A mode the engine does not have is not offered, the
                            // same way a filter operator it cannot express is not.
                            .filter(|mode| engine.explain_prefix(*mode).is_some())
                            .fold(menu, |menu, mode| {
                                menu.menu(
                                    format!("{} — {}", mode.label(), mode.caption()),
                                    Box::new(QueryMenu {
                                        editor,
                                        choice: QueryChoice::Explain(mode),
                                    }),
                                )
                            })
                    })
                }),
        );
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .child(tools)
        .child(
            div()
                .flex_shrink_0()
                .debug_selector(move || format!("run-editor-{editor:?}"))
                .child(
                    run.debug_selector(move || format!("run-query-{id}"))
                        .tooltip_with_action(crate::i18n::t("toolbar.run"), &RunQuery, None)
                        .on_click(cx.listener(move |workspace, _, window, cx| {
                            if owns_buffer(workspace) {
                                workspace.run_query(&RunQuery, window, cx);
                            }
                        })),
                ),
        )
}

/// A relation's two views, each a tab of its own, and its New row: on the right
/// of whatever bar sits over the view, the filters' last line or a structure
/// tab's bar of its own.
fn relation_controls(
    structure: bool,
    takes_inserts: bool,
    key_tree: Option<(bool, Option<&Entity<InputState>>)>,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let t = *theme(cx);
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .when_some(key_tree, |row, (tree_enabled, delimiter_input)| {
            row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .child(preview_tab(
                        "Flat",
                        crate::i18n::t("views.flat"),
                        icon::TABLE,
                        !tree_enabled,
                        Command::ToggleKeyTree(false),
                        cx,
                    ))
                    .child(preview_tab(
                        "Tree",
                        crate::i18n::t("views.tree"),
                        icon::FOLDER,
                        tree_enabled,
                        Command::ToggleKeyTree(true),
                        cx,
                    ))
                    .when(tree_enabled, |row| {
                        row.when_some(delimiter_input, |row, input| {
                            row.child(div().w(px(44.0)).child(Input::new(input).small()))
                        })
                    }),
            )
        })
        .child(
            div()
                .flex()
                .gap(px(layout::SPACE_XS))
                .child(preview_tab(
                    "Data",
                    crate::i18n::t("toolbar.data"),
                    icon::TABLE,
                    !structure,
                    Command::ShowStructure(false),
                    cx,
                ))
                .child(preview_tab(
                    "Structure",
                    crate::i18n::t("toolbar.structure"),
                    icon::STRUCTURE,
                    structure,
                    Command::ShowStructure(true),
                    cx,
                )),
        )
        .children(
            takes_inserts
                .then(|| insert_button("new-row", crate::i18n::t("toolbar.insert").into(), t)),
        )
}

fn render_key_tree(
    tab_id: u64,
    results: &Entity<TableState<ResultGrid>>,
    query: &QueryState,
    key_tree: &crate::key_tree::KeyTreeState,
    focus: &gpui::FocusHandle,
    scope: &str,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = *theme(cx);
    let grid_font = fonts(cx).grid.clone();
    let Some(tree) = &key_tree.tree else {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .key_context("DataTable")
            .track_focus(focus)
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(match query {
                        QueryState::Running { .. } => crate::i18n::t("views.loading_keys"),
                        _ => crate::i18n::t("views.no_keys_to_display"),
                    }),
            )
            .into_any_element();
    };

    if key_tree.visible.is_empty() {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .key_context("DataTable")
            .track_focus(focus)
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(crate::i18n::t("views.no_keys_to_display")),
            )
            .into_any_element();
    }

    let visible = key_tree.visible.clone();
    let tree = tree.clone();
    let rows_id = key_tree.rows_id;
    // One answer for drawing the ring and for every key that moves or acts on
    // it: the tree's own cursor once it has been reached, else the key the
    // grid shows. A folder has no row of its own, so the fallback never names
    // one.
    let ring = key_tree.ring(results.read(cx).delegate().current_row());
    let scroll = key_tree.scroll.clone();
    let results_entity = results.clone();
    let workspace = cx.entity().clone();
    let count = visible.len();

    div()
        .size_full()
        // The tree's own handle: Tree mode unmounts the grid, and borrowing
        // its handle would leave the grid's own actions on the dispatch path
        // for keys meant for the list.
        .key_context("DataTable")
        .track_focus(focus)
        .on_action({
            let workspace = workspace.clone();
            move |_: &SelectDown, _, cx: &mut gpui::App| {
                workspace.update(cx, |workspace, cx| {
                    workspace.step_key_tree(tab_id, rows_id, 1, cx)
                });
            }
        })
        .on_action({
            let workspace = workspace.clone();
            move |_: &SelectUp, _, cx: &mut gpui::App| {
                workspace.update(cx, |workspace, cx| {
                    workspace.step_key_tree(tab_id, rows_id, -1, cx)
                });
            }
        })
        .on_action({
            let workspace = workspace.clone();
            move |_: &SelectNextColumn, _, cx: &mut gpui::App| {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_key_tree(tab_id, rows_id, Some(true), None, cx)
                });
            }
        })
        .on_action({
            let workspace = workspace.clone();
            move |_: &SelectPrevColumn, _, cx: &mut gpui::App| {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_key_tree(tab_id, rows_id, Some(false), None, cx)
                });
            }
        })
        .on_action({
            let workspace = workspace.clone();
            move |_: &crate::actions::EditCell, window: &mut Window, cx: &mut gpui::App| {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_key_tree(tab_id, rows_id, None, Some(window), cx)
                });
            }
        })
        .relative()
        .child(
            // Per tab, so each keeps its own scroll position.
            gpui::uniform_list(
                format!("redis-key-tree:{scope}"),
                count,
                move |range, _window, cx| {
                    let grid = results_entity.read(cx).delegate();
                    let type_col = grid.column_named("type");
                    let ttl_col = grid.column_named("ttl");
                    range
                        .map(|ix| {
                            let row = visible[ix];
                            let is_ringed = ring == Some(ix);
                            let indent = px((row.depth as f32) * 16.0 + 8.0);
                            match tree.node(row.node_index) {
                                Some(crate::key_tree::KeyNode::Folder {
                                    prefix,
                                    segment,
                                    key_count,
                                    ..
                                }) => {
                                    let prefix = prefix.clone();
                                    let placeholder = segment.is_empty();
                                    let label = crate::key_tree::segment_label(segment);
                                    let chevron = if row.is_expanded {
                                        icon::CHEVRON_DOWN
                                    } else {
                                        icon::CHEVRON_RIGHT
                                    };
                                    div()
                                        .id(("key-tree-folder", ix))
                                        .h(px(26.0))
                                        .pl(indent)
                                        .pr(px(layout::SPACE_SM))
                                        .flex()
                                        .items_center()
                                        .gap(px(layout::SPACE_XS))
                                        .when(is_ringed, |el| el.bg(t.selection))
                                        .hover(|el| el.bg(t.element_hover))
                                        .cursor_pointer()
                                        .on_click({
                                            let workspace = workspace.clone();
                                            move |_, _, cx| {
                                                let prefix = prefix.clone();
                                                workspace.update(cx, |workspace, cx| {
                                                    workspace
                                                        .toggle_key_tree_folder(tab_id, prefix, cx);
                                                });
                                            }
                                        })
                                        .child(
                                            icon(chevron)
                                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                                .text_color(t.text_muted),
                                        )
                                        .child(
                                            icon(icon::FOLDER)
                                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                                .text_color(t.text_muted),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(grid_font.clone())
                                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                                .text_color(t.text)
                                                // A real segment spelled `(empty)`
                                                // keeps the text, not the styling.
                                                .when(placeholder, |el| {
                                                    el.italic().text_color(t.text_muted)
                                                })
                                                .child(label),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                                .text_color(t.text_muted)
                                                .child(key_count.to_string()),
                                        )
                                        .into_any_element()
                                }
                                Some(crate::key_tree::KeyNode::Key {
                                    segment, row_index, ..
                                }) => {
                                    let row_index = *row_index;
                                    let placeholder = segment.is_empty();
                                    let label = crate::key_tree::segment_label(segment);
                                    let kind = type_col
                                        .and_then(|c| grid.cell(row_index, c))
                                        .unwrap_or_default()
                                        .to_string();
                                    let ttl = ttl_col
                                        .and_then(|c| grid.cell(row_index, c))
                                        .filter(|v| !v.is_empty() && *v != "-1")
                                        .map(str::to_string);
                                    div()
                                        .id(("key-tree-leaf", ix))
                                        .h(px(26.0))
                                        .pl(indent + px(16.0))
                                        .pr(px(layout::SPACE_SM))
                                        .flex()
                                        .items_center()
                                        .gap(px(layout::SPACE_XS))
                                        .when(is_ringed, |el| el.bg(t.selection))
                                        .hover(|el| el.bg(t.element_hover))
                                        .cursor_pointer()
                                        .on_click({
                                            let workspace = workspace.clone();
                                            move |event: &ClickEvent, window, cx| {
                                                let clicks = event.click_count();
                                                workspace.update(cx, |workspace, cx| {
                                                    if clicks >= 2 {
                                                        workspace.open_key_tree_row(
                                                            tab_id, rows_id, row_index, window, cx,
                                                        );
                                                    } else {
                                                        workspace.select_key_tree_row(
                                                            tab_id, rows_id, row_index, cx,
                                                        );
                                                    }
                                                });
                                            }
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(grid_font.clone())
                                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                                .text_color(t.text)
                                                .when(placeholder, |el| {
                                                    el.italic().text_color(t.text_muted)
                                                })
                                                .child(label),
                                        )
                                        .when_some(ttl, |el, ttl| {
                                            el.child(
                                                div()
                                                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                                                    .text_color(t.text_muted)
                                                    .child(format!("TTL {ttl}")),
                                            )
                                        })
                                        .when(!kind.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                                                    .text_color(t.text_muted)
                                                    .child(kind),
                                            )
                                        })
                                        .into_any_element()
                                }
                                None => div().h(px(26.0)).into_any_element(),
                            }
                        })
                        .collect()
                },
            )
            // The tab's own handle, so leaving it and coming back finds the
            // list where it was left.
            .track_scroll(&scroll)
            .size_full()
            // Flat draws a bar over its rows; without one a tree taller than
            // the pane said nothing about the keys below. Its gutter is
            // reserved so the labels do not sit under the bar.
            .pr(Scrollbar::width()),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .w(Scrollbar::width())
                .child(Scrollbar::vertical(&scroll).viewport_from_layout()),
        )
        .into_any_element()
}

/// A table's neighbourhood in its schema's diagram, where the profile draws
/// one and the table is a card in it.
fn diagram_button(
    tab: &ObjectTab,
    draws_diagrams: bool,
    cx: &mut Context<Workspace>,
) -> Option<Button> {
    let Some(crate::explorer::ObjectKind::Relation(kind)) = tab.kind else {
        return None;
    };
    if !draws_diagrams || !crate::workspace::drawn_in_diagrams(kind) {
        return None;
    }
    let command = Command::ShowDiagram {
        database: tab.database.clone(),
        schema: tab.schema.clone(),
        centre: Some(tab.name.clone()),
    };
    let t = *theme(cx);
    Some(
        icon_label_button(
            "show-diagram",
            icon::DIAGRAM,
            crate::i18n::t("diagram_view.diagram"),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .debug_selector(|| "show-diagram".into())
        .tooltip(crate::i18n::t(
            "views.show_this_table_among_its_parents_and",
        ))
        .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
            workspace.run_command(command.clone(), window, cx);
        })),
    )
}

/// Insert reads as an action, not a third view beside Data and Plan: a plus
/// leads it and it takes the same button box as the controls around it.
fn insert_button(id: &'static str, label: String, t: Theme) -> Button {
    icon_label_button(id, icon::PLUS, label, Tone::Quiet, Control::Compact, t).on_click(
        |_, window, cx| {
            window.dispatch_action(Box::new(NewRow), cx);
        },
    )
}

/// One choice of a handful, in the row-limit chips' clothes: all of them on
/// screen, the one in force filled in.
fn choice_chip(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    selected: bool,
    cx: &mut Context<Workspace>,
    apply: impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) -> AnyElement {
    let t = *theme(cx);
    div()
        .id(id)
        .flex()
        .items_center()
        .h(px(layout::chrome(24.)))
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .whitespace_nowrap()
        .map(|chip| {
            if selected {
                chip.bg(t.element_active).text_color(t.text)
            } else {
                chip.text_color(t.text_muted)
                    .hover(|style| style.bg(t.element_hover))
            }
        })
        .child(label.into())
        .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
            apply(workspace, window, cx);
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::HashMap, rc::Rc};

    use gpui::{Render, TestAppContext};
    use lsp_types::CompletionItem;

    use super::*;

    #[test]
    fn flat_strip_keeps_the_first_placement_then_the_unplaced_chips_in_default_order() {
        use TabKey::{File, Object, Unsaved};
        let keys = [Unsaved(1), Unsaved(2), File("daily.sql".into()), Object(1)];
        let order = [Object(4), Object(1), Unsaved(2), Object(1)];
        let placed = flat_chips(&keys, vec!["one", "two", "daily", "table"], &order);
        let chips: Vec<_> = placed.into_iter().map(|(_, chip)| chip).collect();
        assert_eq!(chips, ["table", "two", "one", "daily"]);
    }

    #[test]
    fn a_read_cancelled_before_its_first_row_never_says_it_completed() {
        assert_eq!(
            empty_outcome(true, None),
            "Cancelled before any rows arrived."
        );
        assert_eq!(empty_outcome(false, None), "Query completed.");
        assert_eq!(
            empty_outcome(false, Some(3)),
            "Query completed. Server row count: 3."
        );
    }

    #[test]
    fn copy_json_clicks_on_one_result_share_a_write_and_the_latest_click_lands() {
        let id = |n: u64| gpui::EntityId::from(n);
        let window = gpui::WindowId::from(1u64);
        let result = |n, revision| (window, id(n), (0, revision));
        let mut copy = JsonCopy::default();
        let first = copy.ask(result(1, 0)).unwrap();
        assert_eq!(copy.ask(result(1, 0)), None);
        // Another pane, then the first pane's newer revision, each replace it.
        let other = copy.ask(result(2, 0)).unwrap();
        let newer = copy.ask(result(1, 1)).unwrap();
        assert!(!copy.finish(first) && !copy.finish(other));
        assert!(copy.finish(newer));
        // Landed, the same result can be asked for again.
        assert!(!copy.finish(newer));
        let pending = copy.ask(result(1, 1)).unwrap();
        copy.next_click();
        assert_ne!(copy.clicks.load(Ordering::Relaxed), pending);
        assert!(!copy.finish(pending));
        assert!(copy.ask(result(1, 1)).is_some());
    }

    #[gpui::test]
    fn copying_from_another_view_supersedes_a_pending_json_array(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let result = (
                gpui::WindowId::from(1u64),
                gpui::EntityId::from(1u64),
                (0, 0),
            );
            let earlier = copy_when_ready(cx);
            let click = cx.global_mut::<JsonCopy>().ask(result).unwrap();
            assert!(!earlier("old DDL".into(), cx));
            assert!(cx.global_mut::<JsonCopy>().finish(click));

            let click = cx.global_mut::<JsonCopy>().ask(result).unwrap();
            let later = copy_when_ready(cx);
            assert!(!cx.global_mut::<JsonCopy>().finish(click));
            assert!(later("new DDL".into(), cx));

            let pending = copy_when_ready(cx);
            copy_to_clipboard(ClipboardItem::new_string("title".into()), cx);
            assert!(!pending("import".into(), cx));
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().as_deref(),
                Some("title")
            );
        });
    }

    #[gpui::test]
    fn pending_json_copy_stays_cancelled_when_its_window_returns(cx: &mut TestAppContext) {
        let observe = |window: &mut Window, cx: &mut Context<gpui::EmptyView>| {
            cx.observe_window_activation(window, |_, window, cx| {
                cancel_json_copy_on_deactivation(window, cx);
            })
            .detach();
            gpui::EmptyView
        };
        let owner = cx.add_window(observe);
        let other = cx.add_window(observe);
        other
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| assert_eq!(other.is_active(cx), Some(true)));

        let result = (owner.window_id(), gpui::EntityId::from(1u64), (0, 0));
        let ask = |cx: &mut App| cx.default_global::<JsonCopy>().ask(result).unwrap();
        // The new front window can receive the click before the old window's
        // deactivation callback runs.
        let foreground = owner
            .update(cx, |_, window, cx| {
                window.activate_window();
                ask(cx)
            })
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(other.is_active(cx), Some(false));
            assert_eq!(owner.is_active(cx), Some(true));
            assert!(cx.global_mut::<JsonCopy>().finish(foreground));
        });

        // Leave the next request pending until after a round trip to another window.
        let pending = cx.update(ask);
        other
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        owner
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(owner.is_active(cx), Some(true));
            assert!(!cx.global_mut::<JsonCopy>().finish(pending));
            let retry = ask(cx);
            assert!(cx.global_mut::<JsonCopy>().finish(retry));
        });
    }

    #[test]
    fn the_button_over_staged_edits_names_what_it_does_in_each_mode() {
        assert_eq!(apply_label(Some(EditMode::Row)), "Save row");
        assert_eq!(apply_label(Some(EditMode::Draft)), "Apply edits");
        assert_eq!(apply_label(Some(EditMode::Classic)), "Apply edits");
        assert_eq!(apply_label(None), "Apply edits");
    }

    #[test]
    fn a_parallel_chip_for_the_largest_worker_count_counts_the_leader_without_overflow() {
        assert_eq!(
            parallel_tooltip(u32::MAX),
            "Times below are per-worker averages over 4294967296 participants: \
             4294967295 workers and the leader"
        );
        assert!(parallel_tooltip(2).contains("over 3 participants: 2 workers"));
    }

    struct CompletionEditors {
        query: Entity<EditorState>,
        filters: [Entity<EditorState>; 2],
    }

    impl Render for CompletionEditors {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    completion_target(&self.query)
                        .key_context("Editor")
                        .child(Editor::new(&self.query)),
                )
                .children(self.filters.iter().map(|editor| FilterValue {
                    editor: editor.clone(),
                    raw: true,
                }))
        }
    }

    fn completion_editors(
        cx: &mut TestAppContext,
        overrides: HashMap<String, String>,
    ) -> (Entity<CompletionEditors>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(crate::theme::Fonts::default());
            cx.set_global(crate::theme::Theme::glass());
            cx.bind_keys(crate::keybindings::build_bindings(&overrides));
        });
        cx.add_window_view(|window, cx| {
            let query = cx.new(|cx| EditorState::new(window, cx).default_value("cust"));
            let filters = ["untouched", "cust"].map(|value| {
                cx.new(|cx| {
                    EditorState::new(window, cx)
                        .default_value(value)
                        .tab_size(gpui_base::input::TabSize {
                            tab_size: 4,
                            hard_tabs: true,
                        })
                        .submit_on_enter(true)
                })
            });
            CompletionEditors { query, filters }
        })
    }

    #[gpui::test]
    fn tab_completes_the_focused_raw_filter_without_applying_it(cx: &mut TestAppContext) {
        let (view, cx) = completion_editors(cx, HashMap::new());
        let (query, filters) =
            view.read_with(cx, |view, _| (view.query.clone(), view.filters.clone()));
        let applied = Rc::new(Cell::new(false));
        let _subscription = cx.update(|_, cx| {
            let applied = applied.clone();
            cx.subscribe(&filters[1], move |_, event: &input::InputEvent, _| {
                if matches!(event, input::InputEvent::PressEnter { .. }) {
                    applied.set(true);
                }
            })
        });

        for (editor, navigation, expected) in [
            (&filters[1], "down tab", "customer_email"),
            (&query, "tab", "customer_name"),
        ] {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.set_selected_range(4..4, cx);
                    editor.focus(window, cx);
                    editor.present_completion_items(
                        0,
                        "cust",
                        ["customer_name", "customer_email"]
                            .map(|label| CompletionItem {
                                label: label.into(),
                                ..Default::default()
                            })
                            .into(),
                        cx,
                    );
                });
                window.draw(cx).clear(cx);
            });
            cx.simulate_keystrokes(navigation);
            cx.read(|cx| {
                assert_eq!(editor.read(cx).value(), expected);
                assert_eq!(filters[0].read(cx).value(), "untouched");
                assert!(!applied.get(), "Tab must not submit the filter");
            });
        }
        cx.read(|cx| assert_eq!(filters[1].read(cx).value(), "customer_email"));
        cx.update(|window, cx| filters[1].focus_handle(cx).focus(window, cx));
        cx.simulate_keystrokes("tab");
        cx.read(|cx| {
            assert_eq!(filters[1].read(cx).value(), "customer_email\t");
            assert!(!applied.get(), "Indenting must not submit the filter");
        });
    }

    #[gpui::test]
    fn enter_completion_override_still_submits_a_filter_without_a_popup(cx: &mut TestAppContext) {
        let (view, cx) = completion_editors(
            cx,
            HashMap::from([("accept_completion".into(), "enter".into())]),
        );
        let editor = view.read_with(cx, |view, _| view.filters[1].clone());
        let submissions = Rc::new(Cell::new(0));
        let _subscription = cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_selected_range(4..4, cx);
                editor.focus(window, cx);
                editor.present_completion_items(
                    0,
                    "cust",
                    vec![CompletionItem {
                        label: "customer_name".into(),
                        ..Default::default()
                    }],
                    cx,
                );
            });
            let submissions = submissions.clone();
            let subscription = cx.subscribe(&editor, move |_, event: &input::InputEvent, _| {
                if matches!(event, input::InputEvent::PressEnter { .. }) {
                    submissions.set(submissions.get() + 1);
                }
            });
            window.draw(cx).clear(cx);
            subscription
        });
        cx.simulate_keystrokes("enter");
        cx.read(|cx| {
            assert_eq!(editor.read(cx).value(), "customer_name");
            assert_eq!(submissions.get(), 0);
        });
        cx.simulate_keystrokes("enter");
        cx.read(|cx| {
            assert_eq!(editor.read(cx).value(), "customer_name");
            assert_eq!(submissions.get(), 1);
        });
    }

    fn missed(direction: Direction, factor: f64) -> Misestimate {
        Misestimate {
            factor,
            direction,
            tier: Tier::of_misestimate(factor).expect("a factor of ten or more has a tier"),
        }
    }

    #[test]
    fn a_misestimate_reads_as_an_arrow_and_a_grouped_factor() {
        for (direction, factor, text) in [
            (Direction::Under, 340.0, "↓ ×340"),
            (Direction::Over, 12.0, "↑ ×12"),
            (Direction::Under, 1234.4, "↓ ×1,234"),
            (Direction::Over, 10.0, "↑ ×10"),
            // Warm: the band a rounding helper printed as `×100`.
            (Direction::Under, 99.6, "↓ ×99"),
            (Direction::Under, 99.99, "↓ ×99"),
            (Direction::Under, 100.0, "↓ ×100"),
            // Hot through exactly 1000, Danger only above it.
            (Direction::Over, 1000.0, "↑ ×1,000"),
            (Direction::Under, 1000.3, "↓ ×1,001"),
            (Direction::Under, 1000.49, "↓ ×1,001"),
        ] {
            assert_eq!(
                misestimate_text(&missed(direction, factor)),
                text,
                "{factor}"
            );
        }
    }

    #[test]
    fn a_printed_factor_never_crosses_its_tier_boundary() {
        let above_a_thousand = f64::from_bits(1000.0f64.to_bits() + 1);
        let sweep = (1000..=200_000).map(|i| i as f64 / 100.0);
        for factor in sweep.chain([above_a_thousand]) {
            let miss = missed(Direction::Under, factor);
            let digits: String = misestimate_text(&miss)
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            let printed: u64 = digits.parse().expect("the chip prints a whole number");
            assert_eq!(
                Tier::of_misestimate(printed as f64),
                Some(miss.tier),
                "{factor} printed as {printed}"
            );
        }
    }

    #[test]
    fn a_long_summary_value_is_clipped_to_forty_characters_and_a_short_one_is_not() {
        let long = "Functions: 12 · Options: Inlining false, Optimization false, Expressions true";
        let clipped = clip_summary(long).expect("longer than forty characters");
        assert_eq!(clipped.chars().count(), 41);
        assert!(clipped.ends_with('…'));
        assert!(long.starts_with(&clipped[..clipped.len() - '…'.len_utf8()]));

        let exactly_forty = "x".repeat(40);
        assert_eq!(clip_summary(&exactly_forty), None);
        assert_eq!(clip_summary("0.123 ms"), None);
        // Multi-byte characters are counted, not their bytes.
        assert_eq!(
            clip_summary(&"é".repeat(41)),
            Some(format!("{}…", "é".repeat(40)))
        );
    }
}
