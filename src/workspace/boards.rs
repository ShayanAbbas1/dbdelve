//! Interactive boards stay on a bounded copy of the fetched result. Selections
//! never touch SQL, a result tab's sort order or its pending edits.

use super::board_data::{self, Board, Library, Source};
use super::result_chart::{self as chart, Snapshot, number, short};
use super::visual::{self, Aggregate, Card, Kind};
use super::*;
use crate::ui::{choice_button, icon_label_button};
use gpui::SharedString;
use gpui_component::input::{Textarea, TextareaState};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

mod range;
mod rich;
use range::OrderedRange;

const PAGE: usize = 6;
const TABLE_COLUMNS: usize = 12;

fn starter(data: &db::QueryResult) -> String {
    let numeric = |i| {
        data.rows
            .iter()
            .take(32)
            .any(|r| number(r.get(i)).is_some())
    };
    let x = (0..data.columns.len()).find(|&i| !numeric(i)).unwrap_or(0);
    let mut measures = (0..data.columns.len()).filter(|&i| i != x && numeric(i));
    let y = measures.next();
    let second = measures.next();
    let name = |i: usize| short(&data.columns[i].name);
    let mut cards = vec![Card {
        group: None,
        denominator: None,
        format: Default::default(),
        title: "Rows".into(),
        kind: Kind::Kpi,
        x: None,
        y: None,
        aggregate: Aggregate::Count,
        wide: false,
    }];
    if let Some(i) = y {
        for (title, aggregate) in [("Total", Aggregate::Sum), ("Average", Aggregate::Avg)] {
            cards.push(Card {
                group: None,
                denominator: None,
                format: Default::default(),
                title: format!("{title} {}", name(i)),
                kind: Kind::Kpi,
                x: None,
                y: Some(i),
                aggregate,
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
        wide: y.is_none(),
    });
    if let Some(i) = y {
        cards.push(Card {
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
            wide: false,
        });
    }
    cards.push(Card {
        group: None,
        denominator: None,
        format: Default::default(),
        title: "Records".into(),
        kind: Kind::Table,
        x: None,
        y: None,
        aggregate: Aggregate::None,
        wide: true,
    });
    serde_json::to_string_pretty(&visual::Board {
        title: format!("{} overview", y.map(name).unwrap_or_else(|| name(x))),
        filter: Some(x),
        range: None,
        cards,
    })
    .expect("board fields are JSON values")
}

#[derive(Clone, Copy, PartialEq)]
struct Selection {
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
            key: Selection { column, row },
        });
    }
    (choices, slots)
}

#[derive(Clone, Default)]
struct Measure {
    value: f64,
    count: usize,
}
impl Measure {
    fn push(&mut self, aggregate: Aggregate, value: f64) {
        self.value = match aggregate {
            Aggregate::Min if self.count > 0 => self.value.min(value),
            Aggregate::Max if self.count > 0 => self.value.max(value),
            _ => self.value + value,
        };
        self.count += 1;
    }
    fn result(&self, aggregate: Aggregate) -> Option<f64> {
        if self.count == 0 && aggregate != Aggregate::Count {
            return None;
        }
        Some(if aggregate == Aggregate::Avg {
            self.value / self.count as f64
        } else {
            self.value
        })
    }
}

enum Content {
    Kpi(String),
    Plot(Snapshot, Arc<Vec<Category>>),
    Ranking(rich::Ranking),
    Heatmap(rich::Heatmap),
    Table,
}
struct View {
    content: Content,
    caption: String,
}

fn amount(data: &db::QueryResult, row: usize, card: &Card) -> Option<f64> {
    if card.aggregate == Aggregate::Count {
        Some(1.)
    } else {
        card.y.and_then(|y| number(data.rows[row].get(y)))
    }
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

// Only complete numeric pairs contribute. A conversion rate is total
// conversions divided by total opportunities, not an average of row rates.
fn ratio(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    let denominator = card.denominator.expect("validated ratio denominator");
    let (mut top, mut bottom, mut skipped) = (0., 0., 0);
    for &row in rows {
        match (
            amount(data, row, card),
            number(data.rows[row].get(denominator)),
        ) {
            (Some(n), Some(d)) => {
                top += n;
                bottom += d;
            }
            _ => skipped += 1,
        }
    }
    let mut caption = caption(data, card, skipped);
    let value = if bottom == 0. {
        if rows.len() != skipped {
            caption.push_str(" · Zero denominator");
        }
        "—".to_owned()
    } else {
        card.format.display(top / bottom)
    };
    View {
        content: Content::Kpi(value),
        caption,
    }
}

fn project(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    if card.kind == Kind::Table {
        return View {
            content: Content::Table,
            caption: String::new(),
        };
    }
    if card.aggregate == Aggregate::Ratio {
        return ratio(data, card, rows);
    }
    if card.kind == Kind::Heatmap {
        return rich::heatmap(data, card, rows);
    }
    let aggregate = card.aggregate;
    let (groups, slots) = card
        .x
        .map(|x| categories(data, rows, x, aggregate != Aggregate::None))
        .unwrap_or_default();
    let mut totals = vec![Measure::default(); groups.len().max(1)];
    let mut skipped = 0;
    for (i, &row) in rows.iter().enumerate() {
        if let Some(value) = amount(data, row, card) {
            totals[slots.get(i).copied().unwrap_or(0)].push(aggregate, value);
        } else {
            skipped += 1;
        }
    }
    let mut caption = caption(data, card, skipped);
    let content = if card.kind == Kind::Kpi {
        Content::Kpi(
            totals[0]
                .result(aggregate)
                .map(|v| card.format.display(v))
                .unwrap_or_else(|| "—".into()),
        )
    } else if card.kind == Kind::Ranking {
        Content::Ranking(rich::Ranking::new(groups, totals, card, &mut caption))
    } else {
        let mut points = vec![];
        let mut choices = vec![];
        let mut omitted = 0;
        for (group, total) in groups.into_iter().zip(totals) {
            if let Some(v) = total.result(aggregate) {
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
    board: Board,
    spec: visual::Board,
    filters: Arc<Vec<Category>>,
    selections: Vec<Selection>,
    range: Option<OrderedRange>,
    rows: Vec<usize>,
    views: Vec<View>,
    page: usize,
    column_page: usize,
}

impl Canvas {
    fn new(board: Board) -> Result<Self, String> {
        let spec = visual::parse(&board.source, board.data.columns.len())?;
        let all: Vec<_> = (0..board.data.rows.len()).collect();
        let filters = Arc::new(
            spec.filter
                .map(|x| categories(&board.data, &all, x, true).0)
                .unwrap_or_default(),
        );
        let range = spec
            .range
            .and_then(|column| OrderedRange::new(&board.data, &all, column));
        let mut canvas = Self {
            range,
            board,
            spec,
            filters,
            selections: vec![],
            rows: vec![],
            views: vec![],
            page: 0,
            column_page: 0,
        };
        canvas.select(None);
        Ok(canvas)
    }
    fn selected(&self, key: Selection) -> bool {
        let rows = &self.board.data.rows;
        self.selections.iter().any(|s| {
            s.column == key.column && rows[s.row].get(s.column) == rows[key.row].get(key.column)
        })
    }

    fn select(&mut self, selection: Option<Selection>) {
        self.select_keys(selection.as_slice());
    }

    fn select_keys(&mut self, keys: &[Selection]) {
        if keys.is_empty() {
            self.selections.clear();
            if let Some(range) = self.range.as_mut() {
                range.reset();
            }
        }
        for &key in keys {
            self.selections.retain(|s| s.column != key.column);
            self.selections.push(key);
        }
        self.recompute();
    }

    fn clear_column(&mut self, column: usize) {
        self.selections.retain(|s| s.column != column);
        self.recompute();
    }

    fn recompute(&mut self) {
        let data = &self.board.data;
        self.rows = (0..data.rows.len())
            .filter(|&i| {
                self.range.as_ref().is_none_or(|r| r.contains(i))
                    && self
                        .selections
                        .iter()
                        .all(|s| data.rows[i].get(s.column) == data.rows[s.row].get(s.column))
            })
            .collect();
        self.views = self
            .spec
            .cards
            .iter()
            .map(|card| project(data, card, &self.rows))
            .collect();
        self.page = 0;
    }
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
        }
    }
    fn from_bounded(
        profile: &Profile,
        data: Arc<db::QueryResult>,
        source: String,
        refresh: Option<Source>,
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
        }
        self.library.save(board.clone())?;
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
            Studio::from_bounded(profile, data, source, Source::capture(profile, cx))
        });
        self.show_studio(studio, window, cx);
    }

    /// Recheck the target on click. Never fall back to a tab's data or SQL
    /// when a proposal names a specific MCP result.
    pub(super) fn open_agent_board(
        &mut self,
        result: &chat_result::ResultSet,
        source: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.adopt_saved_visibility_for_read(cx) || self.agent_mark_state().is_none() {
            return;
        }
        let Some(profile) = self
            .profile()
            .filter(|p| result.matches(p) && self.sole_profile(&p.id).is_some())
        else {
            self.note(
                "Select the original shared connection to open this board.".into(),
                cx,
            );
            return;
        };
        // The receipt already passed board_data::bounded on the query worker.
        let studio = Studio::from_bounded(
            profile,
            result.data.clone(),
            source,
            Source::from_agent(profile, result),
        );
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
                self.dialog_focus.focus(window, cx);
            }
        }
        cx.notify();
    }
    pub(super) fn board_refreshed(
        &mut self,
        revision: u64,
        data: Result<Arc<db::QueryResult>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(studio) = self.board.as_mut().filter(|s| s.refreshing(revision)) else {
            return;
        };
        studio.pending = None;
        if let Some(canvas) = studio.canvas.as_mut() {
            studio.feedback = Some(data.and_then(|data| {
                if !data.columns.iter().map(|c| &c.name).eq(canvas
                    .board
                    .data
                    .columns
                    .iter()
                    .map(|c| &c.name))
                {
                    return Err("Columns changed. Start a new board from the latest result.".into());
                }
                let mut board = canvas.board.clone();
                board.data = data;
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
            && keys.iter().all(|s| {
                s.column < canvas.board.data.columns.len() && s.row < canvas.board.data.rows.len()
            })
        {
            canvas.select_keys(keys);
            studio.mount_range(cx);
            studio.feedback = None;
            cx.notify();
        }
    }
    fn clear_board_column(&mut self, column: usize, cx: &mut Context<Self>) {
        if let Some(studio) = self.board.as_mut()
            && let Some(canvas) = studio.canvas.as_mut()
        {
            canvas.clear_column(column);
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
                        studio.editor = studio
                            .canvas
                            .as_ref()
                            .and_then(|c| c.board.refresh.as_ref())
                            .map(|source| {
                                cx.new(|cx| {
                                    TextareaState::new(window, cx)
                                        .default_value(source.description())
                                })
                            });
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
                Action::Columns(page) => {
                    if let Some(canvas) = studio.canvas.as_mut() {
                        canvas.column_page = page
                            .min(canvas.board.data.columns.len().saturating_sub(1) / TABLE_COLUMNS);
                    }
                }
                Action::Rows(page) => {
                    if let Some(canvas) = studio.canvas.as_mut() {
                        canvas.page = page.min(canvas.rows.len().saturating_sub(1) / PAGE);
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
        let Some(source) = studio.canvas.as_ref().and_then(|c| c.board.refresh.clone()) else {
            return;
        };
        static REVISION: AtomicU64 = AtomicU64::new(1);
        let revision = REVISION.fetch_add(1, Ordering::Relaxed);
        studio.pending = Some(revision);
        studio.editor = None;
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
    Rows(usize),
    Columns(usize),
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

fn menu_choices(
    choices: Arc<Vec<Category>>,
    workspace: gpui::WeakEntity<Workspace>,
    mut menu: PopupMenu,
) -> PopupMenu {
    for category in choices.iter() {
        let key = category.key;
        let workspace = workspace.clone();
        menu = menu.item(
            PopupMenuItem::new(category.label.clone()).on_click(move |_, _, cx| {
                _ = workspace.update(cx, |w, cx| w.board_select(Some(key), cx));
            }),
        );
    }
    menu
}

impl Canvas {
    fn filters(&self, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let data = &self.board.data;
        let mut row = strip().flex_wrap();
        if let Some(column) = self.spec.filter {
            row =
                row.child(line(short(&data.columns[column].name)).font_weight(FontWeight::MEDIUM));
        }
        let limited = self.range.as_ref().is_some_and(OrderedRange::active);
        if self.spec.filter.is_some() || !self.selections.is_empty() {
            row = row.child(
                choice_button(
                    "board-clear",
                    "All",
                    self.selections.is_empty() && !limited,
                    t,
                    cx,
                )
                .debug_selector(|| "board-clear".into())
                .on_click(cx.listener(|w, _, _, cx| w.board_select(None, cx))),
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
                .on_click(cx.listener(move |w, _, _, cx| {
                    if selected {
                        w.clear_board_column(key.column, cx)
                    } else {
                        w.board_select(Some(key), cx)
                    }
                })),
            );
        }
        if self.filters.len() > 5 {
            let choices = self.filters.clone();
            let workspace = cx.weak_entity();
            row = row.child(
                choice_button("more-filter", "More  ▾", false, t, cx).dropdown_menu(
                    move |menu, _, _| menu_choices(choices.clone(), workspace.clone(), menu),
                ),
            );
        }
        for &s in &self.selections {
            if shown && Some(s.column) == self.spec.filter {
                continue;
            }
            row = row.child(
                choice_button(
                    ("board-selection", s.column),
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
                .debug_selector(move || format!("board-selection-{}", s.column))
                .on_click(cx.listener(move |w, _, _, cx| w.clear_board_column(s.column, cx))),
            );
        }
        if let Some(range) = &self.range {
            row = row.child(range.render(data, t, cx));
        }
        let partial = if data.capped_from.is_some() || data.stopped.is_some() {
            " · Partial result"
        } else {
            ""
        };
        row.child(div().flex_1()).child(
            line(format!(
                "{} of {} rows{partial}",
                group_thousands(self.rows.len() as u64),
                group_thousands(data.rows.len() as u64)
            ))
            .text_color(t.text_muted),
        )
    }

    // Bound the number of mounted cells even for a 512-column result.
    // A new page gets its own scroll context, starting at its first column.
    fn column_range(&self) -> std::ops::Range<usize> {
        let start = self.column_page * TABLE_COLUMNS;
        start..(start + TABLE_COLUMNS).min(self.board.data.columns.len())
    }

    fn table(&self, id: usize, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let data = &self.board.data;
        let columns = self.column_range();
        let mut body = div()
            .id(format!("board-table-{id}-{}", self.column_page))
            .overflow_x_scroll()
            .w_full();
        let start = self.page * PAGE;
        let end = (start + PAGE).min(self.rows.len());
        for index in std::iter::once(None).chain(self.rows[start..end].iter().copied().map(Some)) {
            let mut row = div()
                .flex()
                .items_center()
                .min_w(px(140. * columns.len() as f32))
                .h(px(layout::chrome(30.)))
                .when(index.is_none(), |d| {
                    d.bg(t.panel)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text_muted)
                })
                .when(index.is_some(), |d| {
                    d.border_b_1()
                        .border_color(t.border)
                        .hover(|d| d.bg(t.element_hover))
                });
            for j in columns.clone() {
                let text = match index {
                    None => data.columns[j].name.as_str(),
                    Some(i) => data.rows[i].get(j).unwrap_or("NULL"),
                };
                row = row.child(
                    line(short(text))
                        .flex_1()
                        .px(px(8.))
                        .when(index.is_none(), |header| {
                            header.debug_selector(move || format!("board-column-{id}-{j}"))
                        }),
                );
            }
            body = body.child(row);
        }
        let mut footer = strip().flex_wrap();
        if data.columns.len() > TABLE_COLUMNS {
            footer = footer.child(
                line(format!(
                    "Columns {}–{} of {}",
                    columns.start + 1,
                    columns.end,
                    data.columns.len()
                ))
                .text_color(t.text_muted),
            );
            for (name, path, tip, disabled, page) in [
                (
                    "prev-columns",
                    icon::CHEVRON_LEFT,
                    "Previous columns",
                    columns.start == 0,
                    self.column_page.saturating_sub(1),
                ),
                (
                    "next-columns",
                    icon::CHEVRON_RIGHT,
                    "Next columns",
                    columns.end == data.columns.len(),
                    self.column_page + 1,
                ),
            ] {
                footer = footer.child(
                    icon_button((name, id), path, Tone::Quiet, Control::Compact, t)
                        .debug_selector(move || format!("board-{name}-{id}"))
                        .tooltip(tip)
                        .accessibility_label(tip)
                        .disabled(disabled)
                        .on_click(cx.listener(move |w, _, window, cx| {
                            w.board_action(Action::Columns(page), window, cx)
                        })),
                );
            }
        }
        div().flex().flex_col().gap(px(8.)).child(body).child(
            footer
                .child(div().flex_1())
                .child(
                    line(format!(
                        "Rows {}–{} of {}",
                        usize::from(end > 0) + start,
                        end,
                        self.rows.len()
                    ))
                    .text_color(t.text_muted),
                )
                .child(
                    icon_button(
                        ("prev", id),
                        icon::CHEVRON_LEFT,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip("Previous rows")
                    .disabled(start == 0)
                    .on_click(cx.listener({
                        let page = self.page.saturating_sub(1);
                        move |w, _, window, cx| w.board_action(Action::Rows(page), window, cx)
                    })),
                )
                .child(
                    icon_button(
                        ("next", id),
                        icon::CHEVRON_RIGHT,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip("Next rows")
                    .disabled(end >= self.rows.len())
                    .on_click(cx.listener({
                        let page = self.page + 1;
                        move |w, _, window, cx| w.board_action(Action::Rows(page), window, cx)
                    })),
                ),
        )
    }

    fn grid(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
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
            if !kpi && !view.caption.is_empty() {
                head = head.child(
                    line(view.caption.clone())
                        .max_w(gpui::relative(1.))
                        .text_color(t.text_muted),
                );
            }
            match &view.content {
                Content::Kpi(value) => {
                    item = item
                        .child(head)
                        .child(
                            line(value.clone())
                                .text_size(px(layout::chrome(27.)))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(line(view.caption.clone()).text_color(t.text_muted));
                }
                Content::Plot(plot, choices) => {
                    let choices = choices.clone();
                    let workspace = cx.weak_entity();
                    head = head.child(
                        choice_button(("board-drill", i), "Drill down  ▾", false, t, cx)
                            .debug_selector(move || format!("board-drill-{i}"))
                            .disabled(choices.is_empty())
                            .dropdown_menu(move |menu, _, _| {
                                menu_choices(choices.clone(), workspace.clone(), menu)
                            }),
                    );
                    item = item
                        .child(head)
                        .child(div().h(px(190.)).child(plot.plot_in(i + 100, color.into())));
                }
                Content::Ranking(ranking) => {
                    item = item.child(head).child(ranking.render(i, color, t, cx));
                }
                Content::Heatmap(matrix) => {
                    item = item.child(head).child(matrix.render(i, t, cx));
                }
                Content::Table => item = item.child(head).child(self.table(i, t, cx)),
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
    pub(super) fn row_count(&self) -> usize {
        self.canvas
            .as_ref()
            .map_or(0, |canvas| canvas.board.data.rows.len())
    }
    #[cfg(test)]
    pub(super) fn visible_rows(&self) -> usize {
        self.canvas.as_ref().unwrap().rows.len()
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
                                    line(format!("{source}   ·   {} rows", board.data.rows.len()))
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
        for (i, column) in canvas.board.data.columns.iter().enumerate() {
            columns = columns.child(
                strip()
                    .py(px(4.))
                    .child(line(format!("{i:02}")).text_color(t.text_faint))
                    .child(line(short(&column.name)).font_weight(FontWeight::MEDIUM)),
            );
        }
        div().flex().flex_1().min_h_0().gap(px(14.))
            .child(panel(t).flex_1().min_w_0().child(strip().child(title("JSON or Luau").flex_1())
                .child(action("board-apply","Apply changes",Tone::Primary,Action::Apply,t,cx)))
                .child(div().debug_selector(||"board-editor".into()).min_h_0().flex_1().child(Textarea::new(input).h(gpui::relative(1.)).appearance(false).aria_label("Board source"))))
            .child(panel(t).w(px(290.)).child(title("Columns")).child(columns)
                .child("Use column numbers for x, y, filter and range. A range follows result order. A heatmap needs group. Change the title to save a separate board.")
                .child("Cards · kpi, bar, line, area, ranking, heatmap, table")
                .child("Aggregates · sum, avg, count, min, max, none. A ratio KPI divides the sum of y by the sum of denominator.")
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
            let linked = current?.board.refresh.is_some();
            let busy = studio.pending.is_some();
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
                body = body.child(canvas.filters(t, cx));
                canvas.grid(t, cx)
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
                        "Save the definition and all {} board rows locally on this connection, including filtered-out rows.",
                        board.data.rows.len()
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
                        "Run this query on {} and replace the board’s rows in memory. The board keeps up to {} rows.",
                        self.profile()?.name, group_thousands(board_data::LIMIT as u64)
                    ));
                    actions = actions.child(
                        button(
                            "board-refresh-confirm",
                            "Run query",
                            Tone::Primary,
                            Control::Standard,
                            t,
                        )
                        .debug_selector(|| "board-refresh-confirm".into())
                        .on_click(cx.listener(|w, _, _, cx| w.start_board_refresh(cx))),
                    );
                }
                if let Some(sql) = &studio.editor {
                    review = review.child(
                        div()
                            .id("board-sql")
                            .min_h_0()
                            .h(px(260.))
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
            name: String::new(),
            source: starter(&data),
            data,
            refresh: None,
        })
        .unwrap()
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
        assert_eq!(canvas.rows, [0, 2, 3]);
        for (view, expected) in canvas.views.iter().zip(["3", "1,500", "750"]) {
            let Content::Kpi(value) = &view.content else {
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
        assert_eq!(canvas.rows, [0, 1, 2, 3]);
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
        assert_eq!(canvas.rows, [2]);
        assert!(canvas.selected(Selection { column: 0, row: 0 }));
        let Content::Kpi(total) = &canvas.views[1].content else {
            panic!()
        };
        assert_eq!(total, "90");
        canvas.select(Some(canvas.filters[0].key));
        assert_eq!(canvas.rows, [0]);
        canvas.clear_column(2);
        assert_eq!(canvas.rows, [0, 2]);
        canvas.select(None);
        assert_eq!(canvas.rows, [0, 1, 2]);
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
        assert_eq!(canvas.rows, [0, 2]);
        canvas.select(Some(canvas.filters[3].key));
        assert_eq!(canvas.rows, [4]);
    }
    #[test]
    fn individual_values_do_not_collapse_or_include_invalid_cells() {
        let canvas = example();
        let mut card = canvas.spec.cards[3].clone();
        card.aggregate = Aggregate::None;
        let view = project(&canvas.board.data, &card, &canvas.rows);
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
                project(&canvas.board.data, &card, &canvas.rows).content
            else {
                panic!()
            };
            assert_eq!(snapshot.points[0].1, expected);
        }
    }
}
