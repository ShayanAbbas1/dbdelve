//! A query tab's pinned result stays in memory for the life of the tab.
//! Both sides are the fetched rows, independent of sorting and staged edits.

use super::*;
use crate::db::{QueryResult, Stopped};
use gpui_component::{
    FocusableExt, Sizable,
    table::{Column, DataTable, TableDelegate, TableState},
};

pub(crate) struct Comparison {
    pinned: Arc<QueryResult>,
    key: usize,
    grid: Option<Entity<TableState<Changes>>>,
}

#[cfg(test)]
impl Comparison {
    pub(super) fn grid_focus(&self, cx: &App) -> Option<gpui::FocusHandle> {
        self.grid.as_ref().map(|grid| grid.focus_handle(cx))
    }
}

#[derive(Debug, PartialEq)]
enum Change {
    Added(usize),
    Removed(usize),
    Changed(usize, usize),
}

#[derive(Default, Debug)]
struct Diff {
    rows: Vec<Change>,
    added: usize,
    removed: usize,
}

impl Diff {
    fn summary(&self) -> String {
        let changed = self.rows.len() - self.added - self.removed;
        crate::i18n::tf(
            "comparison.added_removed_changed",
            &[
                ("self_added", &self.added),
                ("self_removed", &self.removed),
                ("changed", &changed),
            ],
        )
    }
}

fn index<'a>(
    result: &'a QueryResult,
    key: usize,
    side: &str,
) -> Result<HashMap<&'a str, usize>, String> {
    let mut keys = HashMap::with_capacity(result.rows.len());
    for (i, row) in result.rows.iter().enumerate() {
        let Some(value) = row.get(key) else {
            return Err(crate::i18n::tf(
                "comparison.the_key_contains_null_choose_another_column",
                &[("side", &side)],
            ));
        };
        if keys.insert(value, i).is_some() {
            return Err(crate::i18n::tf(
                "comparison.the_key_has_duplicates_choose_a_unique",
                &[("side", &side)],
            ));
        }
    }
    Ok(keys)
}

/// Match by the exact text the grid received. Even repeated names are
/// unambiguous by position if the projections agree.
fn compare(before: &QueryResult, after: &QueryResult, key: usize) -> Result<Diff, String> {
    if before
        .columns
        .iter()
        .map(|c| &c.name)
        .ne(after.columns.iter().map(|c| &c.name))
    {
        return Err(crate::i18n::t("comparison.run_a_query_with_the_same_columns").into());
    }
    let pinned = index(before, key, "pinned")?;
    let current = index(after, key, "current")?;
    let mut diff = Diff::default();
    for (i, row) in after.rows.iter().enumerate() {
        match pinned.get(row.get(key).unwrap()) {
            None => {
                diff.rows.push(Change::Added(i));
                diff.added += 1;
            }
            Some(&j) if before.rows[j] != *row => diff.rows.push(Change::Changed(j, i)),
            _ => {}
        }
    }
    for (j, row) in before.rows.iter().enumerate() {
        if !current.contains_key(row.get(key).unwrap()) {
            diff.rows.push(Change::Removed(j));
            diff.removed += 1;
        }
    }
    Ok(diff)
}

struct Changes {
    before: Arc<QueryResult>,
    after: Arc<QueryResult>,
    diff: Option<Result<Diff, String>>,
    _task: gpui::Task<()>,
}

impl Workspace {
    fn toggle_result_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.profile_mut().map(|p| &mut p.session) else {
            return;
        };
        if session.shown_view(cx) != ResultView::Compare {
            return;
        }
        let Some(results) = session.active_results() else {
            return;
        };
        // Unpin removes the table while Compare itself stays mounted.
        if session.comparison_focus.contains_focused(window, cx) {
            session.view_focus.focus(window, cx);
        }
        let pinned = results.read(cx).delegate().shared_result();
        if let Some(views) = session.result_views_mut(session.active) {
            views.comparison =
                (views.comparison.is_none() && !pinned.columns.is_empty()).then(|| {
                    Box::new(Comparison {
                        pinned,
                        key: 0,
                        grid: None,
                    })
                });
            cx.notify();
        }
    }

    fn choose_comparison_key(
        &mut self,
        source: &Arc<QueryResult>,
        key: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(pin) = self
            .profile_mut()
            .and_then(|p| p.session.result_views_mut(p.session.active))
            .and_then(|views| views.comparison.as_mut())
            .filter(|pin| Arc::ptr_eq(&pin.pinned, source) && pin.key != key)
        {
            pin.key = key;
            pin.grid = None;
            cx.notify();
        }
    }

    pub(crate) fn sync_comparison(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.profile_mut().map(|p| &mut p.session) else {
            return;
        };
        if session
            .result_views()
            .is_none_or(|v| v.comparison.is_none())
        {
            return;
        }
        let visible = session.shown_view(cx) == ResultView::Compare;
        let current = session
            .active_results()
            .map(|r| r.read(cx).delegate().shared_result());
        let Some(pin) = session
            .result_views_mut(session.active)
            .and_then(|v| v.comparison.as_mut())
        else {
            return;
        };
        let Some(after) = current.filter(|r| !Arc::ptr_eq(r, &pin.pinned)) else {
            pin.grid = None;
            return;
        };
        if pin
            .grid
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(&g.read(cx).delegate().after, &after))
        {
            return;
        }
        // Keep the scroll position across view switches, but release a
        // replaced result even if the user never returns to Compare.
        if !visible {
            pin.grid = None;
            return;
        }
        let before = pin.pinned.clone();
        let (a, b, key) = (before.clone(), after.clone(), pin.key);
        let work = spawn_blocking(cx.background_executor(), move || compare(&a, &b, key));
        // Each pair and key gets a new grid. A slow comparison can only
        // populate its own grid, even after another run or a tab switch.
        let workspace = cx.entity().downgrade();
        pin.grid = Some(cx.new(|cx: &mut Context<TableState<Changes>>| {
            let task = cx.spawn(async move |grid, cx| {
                let diff = work.await;
                _ = grid.update(cx, |table, cx| {
                    table.delegate_mut().diff = Some(diff);
                    table.refresh(cx);
                });
                _ = workspace.update(cx, |_, cx| cx.notify());
            });
            TableState::new(
                Changes {
                    before,
                    after,
                    diff: None,
                    _task: task,
                },
                window,
                cx,
            )
            .col_movable(false)
            .col_resizable(true)
            .sortable(false)
            .row_selectable(false)
            .col_selectable(false)
            .cell_selectable(false)
            .row_header(false)
        }));
    }
}

fn count(result: &QueryResult) -> String {
    let n = group_thousands(result.rows.len() as u64);
    match (result.capped_from, result.stopped) {
        (_, Some(Stopped::Cancelled)) => crate::i18n::tf("comparison.cancelled", &[("n", &n)]),
        (Some(total), _) => crate::i18n::tf(
            "comparison.of_capped",
            &[("n", &n), ("value1", &(group_thousands(total as u64)))],
        ),
        (_, Some(Stopped::AtLimit)) => crate::i18n::tf("comparison.capped", &[("n", &n)]),
        _ => n,
    }
}

pub(crate) fn render_comparison(
    session: &Session,
    current: Arc<QueryResult>,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> gpui::Div {
    let pin = session.result_views().and_then(|v| v.comparison.as_ref());
    let pinned = pin.is_some();
    let partial = |r: &QueryResult| r.capped_from.is_some() || r.stopped.is_some();
    let incomplete = partial(&current) || pin.is_some_and(|pin| partial(&pin.pinned));
    let mut bar = views::control_row()
        .border_b_1()
        .border_color(t.border)
        .child(
            button(
                "pin-result",
                if pinned {
                    crate::i18n::t("comparison.unpin")
                } else {
                    crate::i18n::t("comparison.pin_result")
                },
                if pinned { Tone::Quiet } else { Tone::Primary },
                Control::Compact,
                t,
            )
            .debug_selector(|| "pin-result".into())
            .disabled(!pinned && current.columns.is_empty())
            .on_click(
                cx.listener(|workspace, _, window, cx| workspace.toggle_result_pin(window, cx)),
            ),
        );
    let mut message =
        crate::i18n::t("comparison.pin_these_fetched_rows_then_run_another").to_string();
    let mut table = None;
    if let Some(pin) = pin {
        let source = pin.pinned.clone();
        let workspace = cx.entity().downgrade();
        let key = pin.key;
        let name = &source.columns[key].name;
        let label = if name.chars().count() > 20 {
            format!("{}…", name.chars().take(19).collect::<String>())
        } else {
            name.clone()
        };
        let picker = button(
            "compare-key",
            crate::i18n::tf(
                "comparison.key",
                &[("key_1", &(key + 1)), ("label", &label)],
            ),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .debug_selector(|| "compare-key".into())
        .tooltip(crate::i18n::t(
            "comparison.match_fetched_text_by_a_unique_non",
        ))
        .dropdown_menu(move |menu, _, _| {
            let mut menu = menu.scrollable(true).max_h(px(layout::MENU_MAX_HEIGHT));
            for (i, column) in source.columns.iter().enumerate() {
                let workspace = workspace.clone();
                let source = source.clone();
                let item = PopupMenuItem::new(format!("{}. {}", i + 1, column.name))
                    .checked(i == key)
                    .on_click(move |_, _, cx| {
                        _ = workspace.update(cx, |workspace, cx| {
                            workspace.choose_comparison_key(&source, i, cx)
                        });
                    });
                menu = menu.item(item);
            }
            menu
        });
        bar = bar.child(picker).child(crate::i18n::tf(
            "comparison.pinned_current",
            &[
                ("count_pin_pinned", &(count(&pin.pinned))),
                ("count_current", &(count(&current))),
            ],
        ));
        message = crate::i18n::t("comparison.pinned_run_another_query_in_this_tab").into();
        if let Some(entity) = &pin.grid {
            match &entity.read(cx).delegate().diff {
                None => message = crate::i18n::t("comparison.comparing_fetched_rows").into(),
                Some(Err(why)) => message = why.clone(),
                Some(Ok(diff)) => {
                    bar = bar.child(div().flex_1()).child(diff.summary());
                    if diff.rows.is_empty() {
                        message =
                            crate::i18n::t("comparison.no_differences_in_the_fetched_rows").into();
                    } else {
                        table = Some(entity);
                    }
                }
            }
        }
    }
    let body = match table {
        Some(table) => div()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .font_family(fonts(cx).grid.clone())
            .text_size(px(layout::grid(layout::BODY_FONT_SIZE)))
            .debug_selector(|| "comparison-grid".into())
            .child(
                DataTable::new(table)
                    .focus_ring(false)
                    .bordered(false)
                    .stripe(false)
                    .with_size(gpui_component::Size::Size(px(layout::grid(
                        gpui_component::Size::Medium.table_row_height().into(),
                    )))),
            ),
        None => div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_3()
            .child(message),
    };
    div()
        .track_focus(&session.comparison_focus)
        .size_full()
        .flex()
        .flex_col()
        .text_color(t.text_muted)
        .child(bar)
        .when(incomplete, |pane| {
            pane.child(
                div()
                    .debug_selector(|| "comparison-partial".into())
                    .bg(t.accent.alpha(0.10))
                    .text_color(t.text)
                    .px(px(layout::SPACE_SM))
                    .py(px(layout::SPACE_XS))
                    .child(crate::i18n::t(
                        "comparison.partial_results_a_row_missing_from_either",
                    )),
            )
        })
        .child(body)
}

fn value(cell: Option<&str>) -> String {
    match cell {
        None => "NULL".into(),
        Some("") => "\"\"".into(),
        Some("NULL") => "\"NULL\"".into(),
        Some(text) => {
            let end = text.floor_char_boundary(2048);
            let mut shown = text[..end].replace('\n', "↵").replace('\r', "␍");
            if end < text.len() {
                shown.push('…');
            }
            shown
        }
    }
}

fn compared_value(before: Option<&str>, after: Option<&str>) -> String {
    if before == after {
        return value(after);
    }
    let (left, right) = (value(before), value(after));
    if left == right {
        // The cue must fit even when the preview itself is ellipsized.
        crate::i18n::tf("comparison.values_differ", &[("right", &right)])
    } else {
        format!("{left} → {right}")
    }
}

impl TableDelegate for Changes {
    fn columns_count(&self, _: &App) -> usize {
        self.before.columns.len() + 1
    }
    fn rows_count(&self, _: &App) -> usize {
        match &self.diff {
            Some(Ok(diff)) => diff.rows.len(),
            _ => 0,
        }
    }
    fn column(&self, col: usize, _: &App) -> Column {
        if col == 0 {
            Column::new("change", crate::i18n::t("comparison.change"))
                .fixed_left()
                .width(px(110.))
                .movable(false)
        } else {
            Column::new(
                format!("field-{col}"),
                self.before.columns[col - 1].name.clone(),
            )
            .width(px(180.))
            .min_width(px(64.))
            .max_width(px(f32::MAX))
            .resizable(true)
            .movable(false)
        }
    }
    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let Some(Ok(diff)) = &self.diff else {
            return div();
        };
        let field = col.checked_sub(1);
        let (status, ink, text, highlight) = match diff.rows[row] {
            Change::Added(i) => (
                crate::i18n::t("comparison.added"),
                t.success,
                field.map(|c| value(self.after.rows[i].get(c))),
                true,
            ),
            Change::Removed(j) => (
                crate::i18n::t("comparison.removed"),
                t.danger,
                field.map(|c| value(self.before.rows[j].get(c))),
                true,
            ),
            Change::Changed(j, i) => {
                let before = field.and_then(|c| self.before.rows[j].get(c));
                let after = field.and_then(|c| self.after.rows[i].get(c));
                let text = field.map(|_| compared_value(before, after));
                (
                    crate::i18n::t("comparison.changed"),
                    t.accent,
                    text,
                    before != after,
                )
            }
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .whitespace_nowrap()
            .overflow_hidden()
            .when(highlight || col == 0, |cell| cell.bg(ink.alpha(0.10)))
            .text_color(if col == 0 { ink } else { t.text })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .child(text.unwrap_or_else(|| status.into())),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(rows: Vec<[Option<&str>; 2]>) -> QueryResult {
        QueryResult {
            columns: ["value", "key"]
                .map(|name| db::Column {
                    name: name.into(),
                    data_type: None,
                })
                .into(),
            rows: rows.into_iter().map(|r| db::Row::new(r).unwrap()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn comparison_matches_by_chosen_key_and_distinguishes_null_from_empty() {
        let before = sample(vec![
            [None, Some("1")],
            [Some("x"), Some("2")],
            [Some("y"), Some("3")],
        ]);
        let after = sample(vec![
            [Some("y"), Some("3")],
            [Some(""), Some("1")],
            [None, Some("4")],
        ]);
        let diff = compare(&before, &after, 1).unwrap();
        assert_eq!(
            diff.rows,
            [Change::Changed(0, 1), Change::Added(2), Change::Removed(1)]
        );
        assert_eq!(diff.summary(), "1 added   1 removed   1 changed");
    }

    #[test]
    fn comparison_refuses_ambiguous_keys_and_mismatched_projections() {
        let mut empty = sample(vec![]);
        let duplicates = sample(vec![[None, Some("a")], [None, Some("a")]]);
        assert!(
            compare(&duplicates, &empty, 1)
                .unwrap_err()
                .contains("pinned")
        );
        assert!(
            compare(&empty, &duplicates, 1)
                .unwrap_err()
                .contains("current")
        );
        assert!(
            compare(&empty, &duplicates, 0)
                .unwrap_err()
                .contains("NULL")
        );
        empty.columns.swap(0, 1);
        assert!(
            compare(&empty, &duplicates, 1)
                .unwrap_err()
                .contains("same columns")
        );
    }

    #[test]
    fn comparison_marks_different_values_with_the_same_preview() {
        assert_eq!(
            compared_value(Some("x\ny"), Some("x↵y")),
            "Values differ · x↵y"
        );
        let prefix = "a".repeat(2048);
        assert!(
            compared_value(Some(&format!("{prefix}1")), Some(&format!("{prefix}2")))
                .starts_with("Values differ")
        );
        assert_eq!(compared_value(Some("x"), Some("x")), "x");
        assert_eq!(compared_value(Some("x"), Some("y")), "x → y");
    }

    #[test]
    fn comparison_reports_both_kinds_of_cap_and_cancellation() {
        let mut rows = sample(vec![[None, Some("a")]]);
        rows.capped_from = Some(1000);
        assert_eq!(count(&rows), "1 of 1,000 (capped)");
        rows.capped_from = None;
        rows.stopped = Some(Stopped::AtLimit);
        assert_eq!(count(&rows), "1 (capped)");
        rows.stopped = Some(Stopped::Cancelled);
        assert_eq!(count(&rows), "1 (cancelled)");
    }
}
