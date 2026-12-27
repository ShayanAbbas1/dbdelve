//! Interactive boards stay on a bounded copy of the fetched result. Selections
//! never touch SQL, a result tab's sort order or its pending edits.

use super::board_data::{self, Board, Library, Source};
use super::result_chart::{self as chart, Snapshot, number, operand, short};
use super::visual::{self, Aggregate, Card, Kind};
use super::*;
use crate::ui::{choice_button, icon_label_button};
use gpui::SharedString;
use gpui_component::input::{Textarea, TextareaState};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

mod datasets;
mod history;
mod motion;
mod range;
mod table;
use datasets::Projection;
mod rich;
use range::OrderedRange;

const PAGE: usize = 6;
const TABLE_COLUMNS: usize = 12;

fn dataset_summary(board: &Board) -> String {
    let rows = board.datasets().map(|d| d.rows.len()).sum::<usize>();
    let count = board.extra.len() + 1;
    if count == 1 {
        format!("{rows} rows")
    } else {
        format!("{rows} rows across {count} datasets")
    }
}

fn starter(data: &db::QueryResult) -> String {
    let (x, y, second) = chart::suggested_columns(data);
    let name = |i: usize| short(&data.columns[i].name);
    let mut cards = vec![Card {
        dataset: 0,
        group: None,
        denominator: None,
        format: Default::default(),
        title: "Rows".into(),
        kind: Kind::Kpi,
        x: None,
        y: None,
        aggregate: Aggregate::Count,
        relative: false,
        wide: false,
    }];
    if let Some(i) = y {
        for (title, aggregate) in [("Total", Aggregate::Sum), ("Average", Aggregate::Avg)] {
            cards.push(Card {
                dataset: 0,
                group: None,
                denominator: None,
                format: Default::default(),
                title: format!("{title} {}", name(i)),
                kind: Kind::Kpi,
                x: None,
                y: Some(i),
                aggregate,
                relative: false,
                wide: false,
            });
        }
    }
    let title = |column: Option<usize>| {
        format!(
            "{} by {}",
            column.map(name).unwrap_or_else(|| "Rows".into()),
            name(x)
        )
    };
    cards.push(Card {
        dataset: 0,
        group: None,
        denominator: None,
        format: Default::default(),
        title: title(y),
        kind: Kind::Bar,
        x: Some(x),
        y,
        aggregate: if y.is_some() {
            Aggregate::Sum
        } else {
            Aggregate::Count
        },
        relative: false,
        wide: y.is_none(),
    });
    if let Some(i) = y {
        cards.push(Card {
            dataset: 0,
            group: None,
            denominator: None,
            format: Default::default(),
            title: second
                .map(|j| title(Some(j)))
                .unwrap_or_else(|| format!("Average {} by {}", name(i), name(x))),
            kind: Kind::Area,
            x: Some(x),
            y: Some(second.unwrap_or(i)),
            aggregate: if second.is_some() {
                Aggregate::Sum
            } else {
                Aggregate::Avg
            },
            relative: false,
            wide: false,
        });
    }
    cards.push(Card {
        dataset: 0,
        group: None,
        denominator: None,
        format: Default::default(),
        title: "Records".into(),
        kind: Kind::Table,
        x: None,
        y: None,
        aggregate: Aggregate::None,
        relative: false,
        wide: true,
    });
    serde_json::to_string_pretty(&visual::Board {
        title: format!("{} overview", y.map(name).unwrap_or_else(|| name(x))),
        filter: Some(x),
        animate: false,
        range: None,
        cards,
    })
    .expect("board fields are JSON values")
}

#[derive(Clone, Copy, PartialEq)]
struct Selection {
    dataset: usize,
    column: usize,
    row: usize,
}

struct Category {
    label: String,
    key: Selection,
}

fn categories(
    data: &db::QueryResult,
    rows: &[usize],
    dataset: usize,
    column: usize,
    group: bool,
) -> (Vec<Category>, Vec<usize>) {
    let mut choices = vec![];
    let mut slots = vec![];
    let mut seen = HashMap::new();
    let mut counts = HashMap::new();
    let mut used = HashSet::new();
    for &row in rows {
        let value = data.rows[row].get(column);
        let slot = if group {
            *seen.entry(value).or_insert(choices.len())
        } else {
            choices.len()
        };
        slots.push(slot);
        if slot < choices.len() {
            continue;
        }
        let base = match value {
            None => "NULL".into(),
            Some("") => "(empty)".into(),
            Some(text) => short(text),
        };
        let mut label = base.clone();
        let count = counts.entry(base.clone()).or_insert(1);
        while !used.insert(label.clone()) {
            *count += 1;
            label = format!("{base} · {count}");
        }
        choices.push(Category {
            label,
            key: Selection {
                dataset,
                column,
                row,
            },
        });
    }
    (choices, slots)
}

// Preserve small contributions when large positive and negative amounts
// cancel (Neumaier summation). An overflowing sum remains undefined.
fn add_compensated(value: &mut f64, correction: &mut f64, term: f64) {
    let sum = *value + term;
    *correction += if value.abs() >= term.abs() {
        (*value - sum) + term
    } else {
        (term - sum) + *value
    };
    *value = sum;
}

#[derive(Clone, Default)]
struct Measure {
    value: f64,
    denominator: f64,
    corrections: [f64; 2],
    count: usize,
    populated: bool,
}

impl Measure {
    fn push(&mut self, data: &db::QueryResult, row: usize, card: &Card) -> bool {
        self.populated = true;
        let cell = |column| data.rows[row].get(column);
        if card.aggregate == Aggregate::Ratio {
            // Both sums must describe the same set of rows.
            let (Some(top), Some(bottom)) = (
                operand(card.y.and_then(cell)),
                operand(card.denominator.and_then(cell)),
            ) else {
                return false;
            };
            add_compensated(&mut self.value, &mut self.corrections[0], top);
            add_compensated(&mut self.denominator, &mut self.corrections[1], bottom);
        } else {
            let value = if card.aggregate == Aggregate::Count {
                1.
            } else if let Some(value) = number(card.y.and_then(cell)) {
                value
            } else {
                return false;
            };
            match card.aggregate {
                Aggregate::Sum | Aggregate::Avg => {
                    add_compensated(&mut self.value, &mut self.corrections[0], value)
                }
                Aggregate::Min if self.count > 0 => self.value = self.value.min(value),
                Aggregate::Max if self.count > 0 => self.value = self.value.max(value),
                _ => self.value += value,
            }
        }
        self.count += 1;
        true
    }

    fn denominator(&self) -> f64 {
        self.denominator + self.corrections[1]
    }

    fn result(&self, card: &Card) -> Option<f64> {
        if self.count == 0 && card.aggregate != Aggregate::Count {
            return None;
        }
        let top = self.value + self.corrections[0];
        match card.aggregate {
            Aggregate::Avg => Some(top / self.count as f64),
            Aggregate::Ratio => {
                let bottom = self.denominator();
                if bottom == 0. || !bottom.is_finite() || !top.is_finite() {
                    return None;
                }
                let ratio = top / bottom;
                (ratio.is_finite()
                    && (ratio != 0. || top == 0.)
                    && (card.format != visual::Format::Percent || (100. * ratio).is_finite()))
                .then_some(ratio)
            }
            _ => Some(top),
        }
    }
}

enum Content {
    Kpi(String, Option<f64>),
    Plot(Snapshot, Arc<Vec<Category>>),
    Ranking(rich::Ranking),
    Heatmap(rich::Heatmap),
    Table,
}
struct View {
    content: Content,
    caption: String,
}

fn caption(data: &db::QueryResult, card: &Card, skipped: usize) -> String {
    let mut caption = match card.aggregate {
        Aggregate::Count => "Row count",
        Aggregate::Ratio => "Ratio",
        Aggregate::Sum => "Sum",
        Aggregate::Avg => "Average",
        Aggregate::Min => "Minimum",
        Aggregate::Max => "Maximum",
        Aggregate::None => "Values",
    }
    .to_owned();
    if let Some(y) = card.y {
        caption.push_str(&format!(" · {}", short(&data.columns[y].name)));
    }
    if let Some(column) = card.denominator {
        caption.push_str(&format!(" / {}", short(&data.columns[column].name)));
    }
    if skipped > 0 {
        caption.push_str(&format!(" · {skipped} skipped"));
    }
    caption
}

fn kpi(card: &Card, value: Option<f64>) -> Content {
    Content::Kpi(
        value
            .map(|n| card.format.display(n))
            .unwrap_or_else(|| "—".into()),
        value,
    )
}

fn project(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    if card.kind == Kind::Table {
        return View {
            content: Content::Table,
            caption: String::new(),
        };
    }
    if card.kind == Kind::Heatmap {
        return rich::heatmap(data, card, rows);
    }
    let aggregate = card.aggregate;
    let (groups, slots) = card
        .x
        .map(|x| categories(data, rows, card.dataset, x, aggregate != Aggregate::None))
        .unwrap_or_default();
    let mut totals = vec![Measure::default(); groups.len().max(1)];
    let mut skipped = 0;
    for (i, &row) in rows.iter().enumerate() {
        if !totals[slots.get(i).copied().unwrap_or(0)].push(data, row, card) {
            skipped += 1;
        }
    }
    let mut caption = caption(data, card, skipped);
    let content = if card.kind == Kind::Kpi {
        let total = &totals[0];
        if aggregate == Aggregate::Ratio && total.count != 0 && total.denominator() == 0. {
            caption.push_str(" · Zero denominator");
        }
        kpi(card, total.result(card))
    } else if card.kind == Kind::Ranking {
        Content::Ranking(rich::Ranking::new(groups, totals, card, &mut caption))
    } else {
        let mut points = vec![];
        let mut choices = vec![];
        let mut omitted = 0;
        for (group, total) in groups.into_iter().zip(totals) {
            if let Some(v) = total.result(card) {
                if points.len() >= chart::LIMIT || !chart::plottable(v) {
                    omitted += 1;
                    continue;
                }
                points.push((group.label.clone(), v));
                choices.push(group);
            }
        }
        if omitted > 0 {
            caption.push_str(&format!(" · {omitted} points omitted"));
        }
        let kind = match card.kind {
            Kind::Bar => chart::Kind::Bar,
            Kind::Line => chart::Kind::Line,
            _ => chart::Kind::Area,
        };
        Content::Plot(
            Snapshot {
                kind,
                points,
                title: card.title.clone(),
                coverage: caption.clone(),
            },
            Arc::new(choices),
        )
    };
    View { content, caption }
}

struct Canvas {
    history: history::FilterHistory,
    motion: motion::Motion,
    board: Board,
    spec: visual::Board,
    filters: Arc<Vec<Category>>,
    selections: Vec<Selection>,
    range: Option<OrderedRange>,
    sets: Vec<Projection>,
    views: Vec<View>,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    View,
    Library,
    Edit,
    Save,
    Refresh,
    Remove(usize),
}

pub(super) struct Studio {
    library: Library,
    canvas: Option<Canvas>,
    editor: Option<Entity<TextareaState>>,
    page: Page,
    feedback: Option<Result<String, String>>,
    pending: Option<u64>,
    queries: Vec<Entity<TextareaState>>,
}

impl Studio {
    fn new(library: Library, canvas: Option<Canvas>) -> Self {
        let page = if canvas.is_some() {
            Page::View
        } else {
            Page::Library
        };
        Self {
            library,
            canvas,
            page,
            editor: None,
            feedback: None,
            pending: None,
            queries: vec![],
        }
    }
    fn from_bounded(
        profile: &Profile,
        data: Arc<db::QueryResult>,
        source: String,
        refresh: Option<Source>,
        extra: Vec<board_data::Dataset>,
    ) -> Result<Self, String> {
        let source = if source.is_empty() {
            starter(&data)
        } else {
            source
        };
        let mut canvas = Canvas::new(Board {
            name: String::new(),
            data,
            source,
            refresh,
            extra,
        })?;
        canvas.board.name = canvas.spec.title.trim().to_owned();
        Ok(Self::new(Library::load(profile)?, Some(canvas)))
    }

    fn apply(&mut self, cx: &App) -> Result<(), String> {
        let Some((canvas, editor)) = self.canvas.as_mut().zip(self.editor.as_ref()) else {
            return Ok(());
        };
        let mut next = canvas.board.clone();
        next.source = editor.read(cx).value().to_string();
        *canvas = Canvas::new(next)?;
        canvas.board.name = canvas.spec.title.trim().to_owned();
        self.editor = None;
        self.page = Page::View;
        Ok(())
    }
    fn save(&mut self, linked: bool) -> Result<(), String> {
        let Some(canvas) = self.canvas.as_mut() else {
            return Ok(());
        };
        let mut board = canvas.board.clone();
        if !linked {
            board.refresh = None;
            for dataset in &mut board.extra {
                dataset.refresh = None;
            }
        }
        self.library.save(board.clone())?;
        self.queries.clear();
        canvas.board = board;
        self.editor = None;
        self.page = Page::View;
        self.feedback = Some(Ok("Saved locally".into()));
        Ok(())
    }
}

impl Workspace {
    pub(super) fn open_board(
        &mut self,
        source: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(results) = profile.session.active_results() else {
            return;
        };
        let grid = results.read(cx).delegate();
        if grid.columns().is_empty() {
            return;
        }
        let studio = board_data::bounded(grid.result()).and_then(|data| {
            Studio::from_bounded(profile, data, source, Source::capture(profile, cx), vec![])
        });
        self.show_studio(studio, window, cx);
    }

    /// Recheck the target on click. Never fall back to a tab's data or SQL
    /// when a proposal names a specific MCP result.
    pub(super) fn open_agent_boards(
        &mut self,
        results: &[&chat_result::ResultSet],
        source: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.adopt_saved_visibility_for_read(cx) || self.agent_mark_state().is_none() {
            return;
        }
        let Some((&result, rest)) = results.split_first() else {
            return;
        };
        let Some(profile) = self.profile().filter(|p| {
            results.len() <= visual::MAX_DATASETS
                && results.iter().all(|r| r.matches(p))
                && self.sole_profile(&p.id).is_some()
        }) else {
            self.note(
                "Select the original shared connection to open this board.".into(),
                cx,
            );
            return;
        };
        // The receipt already passed board_data::bounded on the query worker.
        let mut refresh = Source::from_agent(profile, result);
        let mut extra: Vec<_> = rest
            .iter()
            .map(|read| board_data::Dataset {
                data: read.data.clone(),
                refresh: Source::from_agent(profile, read),
            })
            .collect();
        // Saving a partially refreshable set could blend old and new data.
        if refresh.is_none() || extra.iter().any(|d| d.refresh.is_none()) {
            refresh = None;
            for dataset in &mut extra {
                dataset.refresh = None;
            }
        }
        let studio = Studio::from_bounded(profile, result.data.clone(), source, refresh, extra);
        self.show_studio(studio, window, cx);
    }

    pub(super) fn open_board_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        self.show_studio(
            Library::load(profile).map(|l| Studio::new(l, None)),
            window,
            cx,
        );
    }
    fn show_studio(
        &mut self,
        board: Result<Studio, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match board {
            Ok(mut board) => {
                board.mount_range(cx);
                self.close_settings(window, cx);
                self.board = Some(board);
                cx.notify();
            }
            Err(error) => self.note(error, cx),
        }
    }
    pub(super) fn close_board(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(studio) = self.board.as_mut() else {
            return;
        };
        studio.feedback = None;
        match studio.page {
            Page::Remove(_) => studio.page = Page::Library,
            Page::View => self.board = None,
            Page::Library if studio.canvas.is_none() => self.board = None,
            _ => {
                studio.page = Page::View;
                studio.editor = None;
                studio.queries.clear();
                self.dialog_focus.focus(window, cx);
            }
        }
        cx.notify();
    }
    pub(super) fn board_refreshed(
        &mut self,
        revision: u64,
        data: Result<Vec<Arc<db::QueryResult>>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(studio) = self.board.as_mut().filter(|s| s.refreshing(revision)) else {
            return;
        };
        studio.pending = None;
        if let Some(canvas) = studio.canvas.as_mut() {
            studio.feedback = Some(data.and_then(|data| {
                let board = canvas.updated(data)?;
                *canvas = Canvas::new(board)?;
                Ok("Updated rows · Save to keep this refresh".into())
            }));
        }
        studio.mount_range(cx);
        cx.notify();
    }
    fn board_select(&mut self, choice: Option<Selection>, cx: &mut Context<Self>) {
        self.board_select_keys(choice.as_slice(), cx);
    }
    fn board_select_keys(&mut self, keys: &[Selection], cx: &mut Context<Self>) {
        if let Some(studio) = self.board.as_mut()
            && let Some(canvas) = studio.canvas.as_mut()
            && studio.page == Page::View
            && studio.pending.is_none()
            && (!keys.is_empty() || canvas.has_filters())
            && keys.iter().all(|s| {
                canvas.sets.get(s.dataset).is_some_and(|set| {
                    s.column < set.data.columns.len() && s.row < set.data.rows.len()
                })
            })
        {
            canvas.select_keys(keys);
            studio.mount_range(cx);
            studio.feedback = None;
            cx.notify();
        }
    }
    fn clear_board_column(&mut self, dataset: usize, column: usize, cx: &mut Context<Self>) {
        if let Some(studio) = self.board.as_mut()
            && studio.page == Page::View
            && studio.pending.is_none()
            && let Some(canvas) = studio.canvas.as_mut()
        {
            canvas.clear_column(dataset, column);
            studio.feedback = None;
            cx.notify();
        }
    }

    fn navigate_board(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(studio) = self.board.as_mut()
            && studio.page == Page::View
            && studio.pending.is_none()
            && let Some(canvas) = studio.canvas.as_mut()
            && canvas.navigate(forward)
        {
            studio.mount_range(cx);
            studio.feedback = None;
            cx.notify();
        }
    }

    fn board_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(studio) = self
            .board
            .as_mut()
            .filter(|studio| studio.pending.is_none())
        else {
            return;
        };
        studio.feedback = None;
        let result = (|| -> Result<(), String> {
            match action {
                Action::Page(page) => {
                    if page == Page::Edit
                        && let Some(canvas) = studio.canvas.as_ref()
                    {
                        let input = cx.new(|cx| {
                            TextareaState::new(window, cx)
                                .default_value(canvas.board.source.clone())
                        });
                        input.focus_handle(cx).focus(window, cx);
                        studio.editor = Some(input);
                    } else if matches!(page, Page::Save | Page::Refresh) {
                        studio.queries = studio
                            .canvas
                            .as_ref()
                            .and_then(|c| c.board.sources())
                            .unwrap_or_default()
                            .iter()
                            .map(|source| {
                                cx.new(|cx| {
                                    TextareaState::new(window, cx)
                                        .default_value(source.description())
                                })
                            })
                            .collect();
                    }
                    studio.page = page;
                }
                Action::Load(i) => {
                    if let Some(board) = studio.library.boards.get(i) {
                        studio.canvas = Some(Canvas::new(board.clone())?);
                        studio.page = Page::View;
                    }
                }
                Action::Remove(i) => {
                    if let Some(board) = studio.library.boards.get(i) {
                        let name = board.name.clone();
                        studio.library.remove(&name)?;
                        studio.page = Page::Library;
                    }
                }
                Action::Save(linked) => studio.save(linked)?,
                Action::Apply => {
                    studio.apply(cx)?;
                    self.dialog_focus.focus(window, cx);
                }
                Action::Sample => {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        visual::LUA_EXAMPLE.to_owned(),
                    ));
                    studio.feedback = Some(Ok("Luau example copied".into()));
                }
                Action::Columns(dataset, page) => {
                    if let Some(set) = studio.canvas.as_mut().and_then(|c| c.sets.get_mut(dataset))
                    {
                        set.column_page =
                            page.min(set.data.columns.len().saturating_sub(1) / TABLE_COLUMNS);
                    }
                }
                Action::Rows(dataset, page) => {
                    if let Some(set) = studio.canvas.as_mut().and_then(|c| c.sets.get_mut(dataset))
                    {
                        set.page = page.min(set.rows.len().saturating_sub(1) / PAGE);
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            studio.feedback = Some(Err(error));
        }
        studio.mount_range(cx);
        cx.notify();
    }
    fn start_board_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(studio) = self
            .board
            .as_mut()
            .filter(|s| s.page == Page::Refresh && s.pending.is_none())
        else {
            return;
        };
        let Some(source) = studio.canvas.as_ref().and_then(|c| c.board.sources()) else {
            return;
        };
        static REVISION: AtomicU64 = AtomicU64::new(1);
        let revision = REVISION.fetch_add(1, Ordering::Relaxed);
        studio.pending = Some(revision);
        studio.editor = None;
        studio.queries.clear();
        studio.page = Page::View;
        cx.notify();
        self.refresh_board(source, revision, cx);
    }
}

#[derive(Clone, Copy)]
enum Action {
    Page(Page),
    Load(usize),
    Remove(usize),
    Save(bool),
    Apply,
    Sample,
    Rows(usize, usize),
    Columns(usize, usize),
}

fn action(
    id: &'static str,
    label: &'static str,
    tone: Tone,
    action: Action,
    t: Theme,
    cx: &Context<Workspace>,
) -> gpui_component::button::Button {
    button(id, label, tone, Control::Standard, t)
        .debug_selector(move || id.into())
        .on_click(cx.listener(move |w, _, window, cx| w.board_action(action, window, cx)))
}

fn line(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.into())
}
fn panel(t: Theme) -> gpui::Div {
    div()
        .rounded(px(12.))
        .border_1()
        .border_color(t.border)
        .bg(t.bg)
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(8.))
}
fn strip() -> gpui::Div {
    div().flex().items_center().gap(px(8.))
}
fn title(text: impl Into<SharedString>) -> gpui::Div {
    line(text)
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(layout::chrome(18.)))
}

fn category_menu(
    trigger: gpui_component::button::Button,
    choices: &Arc<Vec<Category>>,
    busy: bool,
    cx: &Context<Workspace>,
) -> AnyElement {
    // The dropdown wrapper can open even when its button is disabled.
    if busy || choices.is_empty() {
        return trigger.disabled(true).into_any_element();
    }
    let choices = choices.clone();
    let workspace = cx.weak_entity();
    trigger
        .dropdown_menu(move |mut menu, _, _| {
            menu = menu.scrollable(true);
            for category in choices.iter() {
                let key = category.key;
                let workspace = workspace.clone();
                menu = menu.item(PopupMenuItem::new(category.label.clone()).on_click(
                    move |_, _, cx| {
                        _ = workspace.update(cx, |w, cx| w.board_select(Some(key), cx));
                    },
                ));
            }
            menu
        })
        .into_any_element()
}

impl Canvas {
    fn has_filters(&self) -> bool {
        !self.selections.is_empty() || self.range.as_ref().is_some_and(OrderedRange::active)
    }

    fn filters(&self, busy: bool, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let data = &self.board.data;
        let mut row = strip().flex_wrap();
        if let Some(column) = self.spec.filter {
            let all = !self
                .selections
                .iter()
                .any(|&s| self.primary_column(s) == Some(column));
            row = row
                .child(line(short(&data.columns[column].name)).font_weight(FontWeight::MEDIUM))
                .child(
                    choice_button("board-filter-all", "All", all, t, cx)
                        .debug_selector(|| "board-filter-all".into())
                        .disabled(busy)
                        .on_click(cx.listener(move |w, _, _, cx| {
                            if !all {
                                w.clear_board_column(0, column, cx);
                            }
                        })),
                );
        }
        let mut shown = false;
        for (i, category) in self.filters.iter().take(5).enumerate() {
            let key = category.key;
            let selected = self.selected(key);
            shown |= selected;
            row = row.child(
                choice_button(
                    ("board-filter", i),
                    if selected {
                        format!("{}   ×", category.label)
                    } else {
                        category.label.clone()
                    },
                    selected,
                    t,
                    cx,
                )
                .debug_selector(move || format!("board-filter-{i}"))
                .disabled(busy)
                .on_click(cx.listener(move |w, _, _, cx| {
                    if selected {
                        w.clear_board_column(key.dataset, key.column, cx)
                    } else {
                        w.board_select(Some(key), cx)
                    }
                })),
            );
        }
        if self.filters.len() > 5 {
            row = row.child(category_menu(
                choice_button("more-filter", "More  ▾", false, t, cx)
                    .debug_selector(|| "board-filter-more".into()),
                &self.filters,
                busy,
                cx,
            ));
        }
        for &s in &self.selections {
            if shown && self.primary_column(s) == self.spec.filter {
                continue;
            }
            let data = &self.sets[s.dataset].data;
            let selector = if self.sets.len() == 1 {
                format!("board-selection-{}", s.column)
            } else {
                format!("board-selection-{}-{}", s.dataset, s.column)
            };
            row = row.child(
                choice_button(
                    selector.clone(),
                    format!(
                        "{}  ·  {}   ×",
                        short(&data.columns[s.column].name),
                        data.rows[s.row]
                            .get(s.column)
                            .map(short)
                            .unwrap_or_else(|| "NULL".into())
                    ),
                    true,
                    t,
                    cx,
                )
                .debug_selector(move || selector.clone())
                .disabled(busy)
                .on_click(
                    cx.listener(move |w, _, _, cx| w.clear_board_column(s.dataset, s.column, cx)),
                ),
            );
        }
        if let Some(range) = &self.range {
            row = row.child(range.render(data, busy, t, cx));
        }
        row = row.child(div().flex_1());
        for (i, set) in self.sets.iter().enumerate() {
            let partial = if set.data.capped_from.is_some() || set.data.stopped.is_some() {
                " · Partial result"
            } else {
                ""
            };
            let shown = group_thousands(set.rows.len() as u64);
            let total = group_thousands(set.data.rows.len() as u64);
            let text = if self.sets.len() == 1 {
                format!("{shown} of {total} rows{partial}")
            } else {
                format!("D{i}  {shown}/{total}{partial}")
            };
            row = row.child(
                line(text)
                    .debug_selector(move || format!("board-count-{i}"))
                    .text_color(t.text_muted),
            );
        }
        row
    }

    fn grid(&self, busy: bool, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let mut body = div()
            .id("board-cards")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        let mut row = div().flex().flex_wrap().gap(px(14.));
        let mut last = None;
        for (i, (card, view)) in self.spec.cards.iter().zip(&self.views).enumerate() {
            let kpi = card.kind == Kind::Kpi;
            if last.is_some_and(|previous| previous != kpi) || card.wide {
                if last.is_some() {
                    body = body.child(row.mb(px(14.)));
                }
                row = div().flex().flex_wrap().gap(px(14.));
            }
            last = Some(kpi);
            let color = [t.accent, t.success, t.syntax_function][i % 3];
            let mut item = panel(t)
                .debug_selector(move || format!("board-card-{i}"))
                .min_w_0()
                .flex_grow(1.)
                .flex_basis(px(if kpi { 208. } else { 380. }))
                .when(card.wide, |d| d.flex_basis(gpui::relative(1.)));
            // Keep the dot with its title. On narrow cards the measure and
            // drill menu can wrap below the title without hiding the values.
            let heading = strip()
                .min_w_0()
                .max_w(gpui::relative(1.))
                .flex_grow(1.)
                .child(div().size(px(8.)).flex_shrink_0().rounded_full().bg(color))
                .child(
                    line(card.title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(layout::chrome(14.))),
                );
            let mut head = strip().flex_wrap().child(heading);
            if self.sets.len() > 1 {
                let dataset = card.dataset;
                head = head.child(
                    line(format!("D{dataset}"))
                        .debug_selector(move || format!("board-card-{i}-dataset-{dataset}"))
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .text_color(t.text_muted)
                        .bg(t.panel)
                        .font_weight(FontWeight::MEDIUM),
                );
            }
            if !kpi && !view.caption.is_empty() {
                head = head.child(
                    line(view.caption.clone())
                        .max_w(gpui::relative(1.))
                        .text_color(t.text_muted),
                );
            }
            match &view.content {
                Content::Kpi(value, _) => {
                    item = item
                        .child(head)
                        .child(self.motion.value(i, card, value))
                        .child(line(view.caption.clone()).text_color(t.text_muted));
                }
                Content::Plot(plot, choices) => {
                    head = head.child(category_menu(
                        choice_button(("board-drill", i), "Drill down  ▾", false, t, cx)
                            .debug_selector(move || format!("board-drill-{i}")),
                        choices,
                        busy,
                        cx,
                    ));
                    item = item
                        .child(head)
                        .child(div().h(px(190.)).child(plot.plot_in(i + 100, color.into())));
                }
                Content::Ranking(ranking) => {
                    item = item.child(head).child(ranking.render(i, color, t, cx));
                }
                Content::Heatmap(matrix) => {
                    head = head.children(matrix.legend(i, t));
                    item = item.child(head).child(matrix.render(i, t, cx));
                }
                Content::Table => {
                    item = item.child(head).child(self.sets[card.dataset].table(
                        card.dataset,
                        i,
                        t,
                        cx,
                    ))
                }
            }
            row = row.child(item);
        }
        body.child(row).into_any_element()
    }
}

impl Studio {
    pub(super) fn refreshing(&self, revision: u64) -> bool {
        self.pending == Some(revision)
    }

    #[cfg(test)]
    pub(super) fn hold_refresh(&mut self, revision: u64) {
        self.pending = Some(revision);
    }

    #[cfg(test)]
    pub(super) fn row_count(&self) -> usize {
        self.canvas
            .as_ref()
            .map_or(0, |canvas| canvas.board.data.rows.len())
    }
    #[cfg(test)]
    pub(super) fn visible_rows(&self) -> usize {
        self.visible_in(0)
    }
    #[cfg(test)]
    pub(super) fn visible_in(&self, dataset: usize) -> usize {
        self.canvas.as_ref().unwrap().sets[dataset].rows.len()
    }
    fn library(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let mut body = div()
            .id("board-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if self.library.boards.is_empty() {
            body = body.child(
                panel(t)
                    .child(title("No saved boards"))
                    .child("Choose New board in a chart to get started."),
            );
        }
        for (i, board) in self.library.boards.iter().enumerate() {
            let source = if board.refresh.is_some() {
                "Refreshable"
            } else {
                "Snapshot"
            };
            body = body.child(
                panel(t).mb(px(12.)).child(
                    strip()
                        .child(icon(icon::CHART).size(px(20.)).text_color(t.accent))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(title(board.name.clone()))
                                .child(
                                    line(format!("{source}   ·   {}", dataset_summary(board)))
                                        .text_color(t.text_muted),
                                ),
                        )
                        .child(
                            button(
                                ("remove-board", i),
                                "Remove…",
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .on_click(cx.listener(
                                move |w, _, window, cx| {
                                    w.board_action(Action::Page(Page::Remove(i)), window, cx)
                                },
                            )),
                        )
                        .child(
                            button(
                                ("board-load", i),
                                "Open",
                                Tone::Primary,
                                Control::Standard,
                                t,
                            )
                            .debug_selector(move || format!("board-load-{i}"))
                            .on_click(cx.listener(
                                move |w, _, window, cx| w.board_action(Action::Load(i), window, cx),
                            )),
                        ),
                ),
            );
        }
        body.into_any_element()
    }
    fn editor(&self, canvas: &Canvas, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let input = self.editor.as_ref().expect("editor page has input");
        let mut columns = div()
            .id("board-columns")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for (dataset, data) in canvas.board.datasets().enumerate() {
            if canvas.sets.len() > 1 {
                columns = columns.child(
                    line(format!("Dataset {dataset}  ·  {} rows", data.rows.len()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .py(px(6.))
                        .text_color(t.accent),
                );
            }
            for (i, column) in data.columns.iter().enumerate() {
                columns = columns.child(
                    strip()
                        .py(px(4.))
                        .child(line(format!("{i:02}")).text_color(t.text_faint))
                        .child(line(short(&column.name)).font_weight(FontWeight::MEDIUM)),
                );
            }
        }
        div().flex().flex_1().min_h_0().gap(px(14.))
            .child(panel(t).flex_1().min_w_0().child(strip().child(title("JSON or Luau").flex_1())
                .child(action("board-apply","Apply changes",Tone::Primary,Action::Apply,t,cx)))
                .child(div().debug_selector(||"board-editor".into()).min_h_0().flex_1().child(Textarea::new(input).h(gpui::relative(1.)).appearance(false).aria_label("Board source"))))
            .child(panel(t).w(px(290.)).child(title("Columns")).child(columns).when(canvas.sets.len()>1, |d| d.child("Set dataset on each card. Filters link unique, matching column names across reads."))
                .child("Use column numbers for x, y, filter and range. A range follows result order. A heatmap needs group. Change the title to save a separate board.")
                .child("Cards · kpi, bar, line, area, ranking, heatmap, table")
                .child("Aggregates · sum, avg, count, min, max, none. For KPI, ranking and heatmap, ratio divides the sum of y by the sum of denominator using complete pairs.")
                .child("KPI, ranking and heatmap formats · number, usd, eur, gbp, compact, percent")
                .child(action("board-example","Copy Luau example",Tone::Quiet,Action::Sample,t,cx))).into_any_element()
    }
}

impl Workspace {
    pub(super) fn render_boards(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let studio = self.board.as_ref()?;
        let t = *theme(cx);
        let current = studio.canvas.as_ref();
        let name = match studio.page {
            Page::Library => "Saved boards",
            Page::Remove(_) => "Remove board",
            Page::Edit => "Edit board",
            Page::Refresh => "Review refresh",
            Page::Save => "Save board",
            Page::View => current?.spec.title.as_str(),
        };
        let mut header = strip()
            .flex_wrap()
            .child(icon(icon::CHART).size(px(20.)).text_color(t.accent))
            .child(title(name.to_owned()).flex_1());
        if studio.page == Page::View {
            let canvas = current?;
            let linked = canvas.board.refresh.is_some();
            let busy = studio.pending.is_some();
            let filter_button = |id: &'static str, path, label: &'static str, available: bool| {
                let enabled = !busy && available;
                let ink = if enabled {
                    t.text.alpha(1.)
                } else {
                    t.text_faint.alpha(0.55)
                };
                ui::control(id, Tone::Quiet, Control::Standard)
                    .w(px(Control::Standard.height()))
                    .p_0()
                    .child(
                        icon(path)
                            .size(px(layout::chrome(layout::ICON_SIZE)))
                            .text_color(ink),
                    )
                    .debug_selector(move || id.into())
                    .tooltip(label)
                    .accessibility_label(label)
                    .disabled(!enabled)
            };
            let mut navigation = strip().gap(px(2.)).flex_none();
            for (id, path, label, forward) in [
                ("board-back", icon::CHEVRON_LEFT, "Previous filters", false),
                ("board-forward", icon::CHEVRON_RIGHT, "Next filters", true),
            ] {
                navigation = navigation.child(
                    filter_button(id, path, label, canvas.can_navigate(forward))
                        .on_click(cx.listener(move |w, _, _, cx| w.navigate_board(forward, cx))),
                );
            }
            navigation = navigation.child(
                filter_button(
                    "board-clear",
                    icon::CLEAR_FILTERS,
                    "Clear all filters",
                    canvas.has_filters(),
                )
                .on_click(cx.listener(|w, _, _, cx| w.board_select(None, cx))),
            );
            header = header.child(navigation);
            for (id, path, label, page) in [
                ("board-library", icon::FOLDER, "Saved boards", Page::Library),
                ("board-edit", icon::EDIT, "Edit", Page::Edit),
                ("board-refresh", icon::REFRESH, "Refresh", Page::Refresh),
                ("board-save", icon::SAVE, "Save", Page::Save),
            ] {
                let mut control = icon_label_button(
                    id,
                    path,
                    label,
                    if page == Page::Save {
                        Tone::Primary
                    } else {
                        Tone::Quiet
                    },
                    Control::Standard,
                    t,
                )
                .debug_selector(move || id.into())
                .disabled(busy || (page == Page::Refresh && !linked))
                .on_click(cx.listener(move |w, _, window, cx| {
                    w.board_action(Action::Page(page), window, cx)
                }));
                if page == Page::Refresh && !linked {
                    control = control.tooltip("This snapshot has no refresh query");
                }
                header = header.child(control);
            }
        }
        header = header.child(
            icon_button(
                "board-close",
                icon::CLOSE,
                Tone::Quiet,
                Control::Standard,
                t,
            )
            .debug_selector(|| "board-close".into())
            .tooltip("Close")
            .on_click(cx.listener(|w, _, window, cx| w.close_board(window, cx))),
        );
        let mut body = div()
            .absolute()
            .inset_0()
            .occlude()
            .debug_selector(|| "board".into())
            .bg(t.panel)
            .text_color(t.text)
            .flex()
            .flex_col()
            .gap(px(14.))
            .p(px(20.))
            .overflow_hidden()
            .child(header);
        if let Some(message) = &studio.feedback {
            let (text, color) = match message {
                Ok(s) => (s, t.success),
                Err(e) => (e, t.danger),
            };
            body = body.child(div().text_color(color).child(text.clone()));
        }
        if studio.pending.is_some() {
            body = body.child("Refreshing rows…");
        }
        let content = match studio.page {
            Page::View => {
                let canvas = current?;
                let busy = studio.pending.is_some();
                body = body.child(canvas.filters(busy, t, cx));
                canvas.grid(busy, t, cx)
            }
            Page::Edit => studio.editor(current?, t, cx),
            Page::Library => studio.library(t, cx),
            Page::Remove(i) => panel(t)
                .child(title(studio.library.boards.get(i)?.name.clone()))
                .child("Remove this board and its saved rows from this connection?")
                .child(strip().child(action(
                    "board-remove-confirm",
                    "Remove",
                    Tone::Danger,
                    Action::Remove(i),
                    t,
                    cx,
                )))
                .into_any_element(),
            Page::Save | Page::Refresh => {
                let board = &current?.board;
                let mut review = panel(t).max_h_full().child(title(board.name.clone()));
                let mut actions = strip();
                if studio.page == Page::Save {
                    if studio.library.boards.iter().any(|b| b.name == board.name) {
                        review = review.child(div().text_color(t.danger).child(
                            "This replaces the saved board with the same name. Edit the title to keep both.",
                        ));
                    }
                    review = review.child(format!(
                        "Save the definition and all {} locally on this connection, including filtered-out rows.",
                        dataset_summary(board)
                    ));
                    if board.refresh.is_some() {
                        review=review.child("Saving with refresh also stores this SQL locally. Check for sensitive values.");
                        actions = actions.child(action(
                            "board-save-snapshot",
                            "Save without SQL",
                            Tone::Quiet,
                            Action::Save(false),
                            t,
                            cx,
                        ));
                    }
                    actions = actions.child(action(
                        "board-save-confirm",
                        if board.refresh.is_some() {
                            "Save with refresh"
                        } else {
                            "Save locally"
                        },
                        Tone::Primary,
                        Action::Save(true),
                        t,
                        cx,
                    ));
                } else {
                    review = review.child(format!(
                        "Run {} on {}. Replace rows only if all reads succeed. The board holds up to {} rows across all reads.",
                        if board.extra.is_empty() {"this query".into()} else {format!("{} queries", board.extra.len()+1)}, self.profile()?.name, group_thousands(board_data::LIMIT as u64)
                    ));
                    actions = actions.child(
                        button(
                            "board-refresh-confirm",
                            if board.extra.is_empty() {
                                "Run query"
                            } else {
                                "Run all queries"
                            },
                            Tone::Primary,
                            Control::Standard,
                            t,
                        )
                        .debug_selector(|| "board-refresh-confirm".into())
                        .on_click(cx.listener(|w, _, _, cx| w.start_board_refresh(cx))),
                    );
                }
                for (index, sql) in studio.queries.iter().enumerate() {
                    if studio.queries.len() > 1 {
                        review = review.child(
                            line(format!("Dataset {index}")).font_weight(FontWeight::MEDIUM),
                        );
                    }
                    review = review.child(
                        div()
                            .id(("board-sql", index))
                            .debug_selector(move || format!("board-sql-{index}"))
                            .min_h_0()
                            .h(px(if studio.queries.len() > 1 { 130. } else { 260. }))
                            .p(px(12.))
                            .bg(t.panel)
                            .child(
                                Textarea::new(sql)
                                    .readonly(true)
                                    .h(gpui::relative(1.))
                                    .appearance(false)
                                    .aria_label("Refresh SQL"),
                            ),
                    );
                }
                review.child(actions).into_any_element()
            }
        };
        Some(body.child(content).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn example() -> Canvas {
        let data = Arc::new(db::result(
            &["month", "sales", "orders"],
            &[
                &[Some("Jan"), Some("1200"), Some("9")],
                &[Some("Feb"), Some("900"), Some("4")],
                &[Some("Jan"), Some("300"), Some("3")],
                &[Some("Jan"), None, Some("1")],
            ],
        ));
        Canvas::new(Board {
            extra: vec![],
            name: String::new(),
            source: starter(&data),
            data,
            refresh: None,
        })
        .unwrap()
    }
    #[test]
    fn starter_ignores_identifier_measures_and_preserves_small_contributions() {
        let data = db::result(
            &["id", "account_id", "kind", "amount"],
            &[
                &[Some("1"), Some("4"), Some("fee"), Some("1e20")],
                &[Some("2"), Some("4"), Some("fee"), Some("3")],
                &[Some("3"), Some("4"), Some("fee"), Some("-1e20")],
            ],
        );
        let board = visual::parse(&starter(&data), 4).unwrap();
        assert_eq!(board.filter, Some(2));
        for (card, expected) in board.cards[1..3].iter().zip([3., 1.]) {
            assert_eq!(card.y, Some(3));
            let Content::Kpi(_, value) = project(&data, card, &[0, 1, 2]).content else {
                panic!()
            };
            assert_eq!(value, Some(expected));
        }
        assert_eq!(number(Some("1e-500")), None);
        assert_eq!(number(Some("0e-500")), Some(0.));
    }

    #[test]
    fn ratios_never_turn_unrepresentable_values_into_measured_zero() {
        let spec = visual::parse(r#"{"title":"Rates","cards":[{"kind":"kpi","title":"Rate","y":0,"denominator":1,"aggregate":"ratio"}]}"#, 2).unwrap();
        let rate = |rows: &[&[Option<&str>]]| {
            let data = db::result(&["won", "attempted"], rows);
            let view = project(&data, &spec.cards[0], &(0..rows.len()).collect::<Vec<_>>());
            let Content::Kpi(_, value) = view.content else {
                panic!()
            };
            value
        };
        assert_eq!(rate(&[&[Some("1e300"), Some("2e300")]]), Some(0.5));
        assert_eq!(rate(&[&[Some("1e-300"), Some("1e300")]]), None);
        assert_eq!(rate(&[&[Some("1e300"), Some("1e-300")]]), None);
        assert_eq!(rate(&[&[Some("1e-500"), Some("1")]]), None);
        assert_eq!(rate(&[&[Some("0e-500"), Some("1")]]), Some(0.));
        assert_eq!(
            rate(&[&[Some("1"), Some("1e308")], &[Some("1"), Some("1e308")]]),
            None
        );
        assert_eq!(
            rate(&[
                &[Some("1e100"), Some("1")],
                &[Some("3"), Some("1")],
                &[Some("-1e100"), Some("1")],
            ]),
            Some(1.)
        );
    }

    #[test]
    fn linked_filter_recomputes_every_card_from_the_full_result() {
        let mut canvas = example();
        let Content::Plot(snapshot, choices) = &canvas.views[3].content else {
            panic!()
        };
        assert_eq!(
            snapshot.points,
            vec![("Jan".into(), 1500.), ("Feb".into(), 900.)]
        );
        canvas.select(Some(choices[0].key));
        assert_eq!(canvas.sets[0].rows, [0, 2, 3]);
        for (view, expected) in canvas.views.iter().zip(["3", "1,500", "750"]) {
            let Content::Kpi(value, _) = &view.content else {
                panic!()
            };
            assert_eq!(value, expected);
        }
        assert!(canvas.views[2].caption.contains("1 skipped"));
        let Content::Plot(orders, _) = &canvas.views[4].content else {
            panic!()
        };
        assert_eq!(orders.points, [("Jan".into(), 13.)]);
        canvas.select(None);
        assert_eq!(canvas.sets[0].rows, [0, 1, 2, 3]);
    }
    #[test]
    fn drill_down_keeps_other_filters_and_each_can_be_removed() {
        let data = Arc::new(db::result(
            &["month", "revenue", "region"],
            &[
                &[Some("Dec"), Some("50"), Some("Asia")],
                &[Some("Nov"), Some("70"), Some("Europe")],
                &[Some("Dec"), Some("90"), Some("Europe")],
            ],
        ));
        let mut spec = visual::parse(&starter(&data), 3).unwrap();
        spec.filter = Some(2);
        let mut canvas = Canvas::new(Board {
            extra: vec![],
            name: String::new(),
            source: serde_json::to_string(&spec).unwrap(),
            data,
            refresh: None,
        })
        .unwrap();
        canvas.select(Some(canvas.filters[1].key));
        let Content::Plot(_, choices) = &canvas.views[3].content else {
            panic!()
        };
        canvas.select(Some(choices[1].key));
        assert_eq!(canvas.sets[0].rows, [2]);
        assert!(canvas.selected(Selection {
            dataset: 0,
            column: 0,
            row: 0
        }));
        let Content::Kpi(total, _) = &canvas.views[1].content else {
            panic!()
        };
        assert_eq!(total, "90");
        canvas.select(Some(canvas.filters[0].key));
        assert_eq!(canvas.sets[0].rows, [0]);
        canvas.clear_column(0, 2);
        assert_eq!(canvas.sets[0].rows, [0, 2]);
        canvas.select(None);
        assert_eq!(canvas.sets[0].rows, [0, 1, 2]);
    }

    #[test]
    fn null_and_truncated_keys_stay_distinct_in_drill_down() {
        let data = Arc::new(db::result(
            &["category"],
            &[
                &[None],
                &[Some("NULL")],
                &[None],
                &[Some("01234567890123456789a")],
                &[Some("01234567890123456789b")],
            ],
        ));
        let mut canvas = Canvas::new(Board {
            extra: vec![],
            name: String::new(),
            source: starter(&data),
            data,
            refresh: None,
        })
        .unwrap();
        assert_eq!(
            canvas
                .filters
                .iter()
                .map(|f| &f.label)
                .collect::<HashSet<_>>()
                .len(),
            4
        );
        canvas.select(Some(canvas.filters[0].key));
        assert_eq!(canvas.sets[0].rows, [0, 2]);
        canvas.select(Some(canvas.filters[3].key));
        assert_eq!(canvas.sets[0].rows, [4]);
    }
    #[test]
    fn individual_values_do_not_collapse_or_include_invalid_cells() {
        let canvas = example();
        let mut card = canvas.spec.cards[3].clone();
        card.aggregate = Aggregate::None;
        let view = project(&canvas.board.data, &card, &canvas.sets[0].rows);
        let Content::Plot(snapshot, _) = view.content else {
            panic!()
        };
        assert_eq!(snapshot.points.len(), 3);
        assert_ne!(snapshot.points[0].0, snapshot.points[2].0);
        for (aggregate, expected) in [
            (Aggregate::Min, 300.),
            (Aggregate::Max, 1200.),
            (Aggregate::Avg, 750.),
        ] {
            card.aggregate = aggregate;
            let Content::Plot(snapshot, _) =
                project(&canvas.board.data, &card, &canvas.sets[0].rows).content
            else {
                panic!()
            };
            assert_eq!(snapshot.points[0].1, expected);
        }
    }
}
