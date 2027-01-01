//! The result pane's Map view: every fetched row's value of one spatial
//! column on one map, in step with the grid's selected row.
//!
//! The rows are parsed and projected off the frame thread, once per grid,
//! column and fetched revision; the map then repaints only when a gesture, a
//! tile or the selection changes (`map_view`).

use gpui::{Div, EntityId, Subscription, Task};
use gpui_component::table::TableState;

use super::*;
use crate::map::{self, Layer};
use crate::map_view::{MapView, Mount, Picked};
use crate::session::ResultView;
use crate::theme::{Theme, layout};
use crate::ui::choice_button;

/// What the Map view keeps for one open tab.
#[derive(Default)]
pub(crate) struct ResultMap {
    /// The column the user picked; `None`, or a name the result no longer
    /// has, draws the first.
    chosen: Option<Chosen>,
    /// `None` until the first layer lands: an empty map would fit the whole
    /// world and ask for its tiles only to jump away a moment later.
    view: Option<Entity<MapView>>,
    /// What `view` draws, and how many of the result's rows it drew.
    drawn: Option<(Drawn, Count)>,
    /// What is being parsed. Replacing the task drops the one a newer result
    /// has made stale.
    asked: Option<(Drawn, Task<()>)>,
    _picked: Option<Subscription>,
}

#[cfg(test)]
impl ResultMap {
    pub(crate) fn view(&self) -> Option<&Entity<MapView>> {
        self.view.as_ref()
    }

    pub(crate) fn count(&self) -> Option<Count> {
        self.drawn.map(|(_, count)| count)
    }
}

/// Where a layer comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Drawn {
    grid: EntityId,
    column: usize,
    /// The grid's fetched revision.
    revision: (u64, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Count {
    pub(crate) drawn: usize,
    pub(crate) rows: usize,
}

impl Count {
    /// "812 of 1,000 rows", or "1,000 rows" when every row drew.
    pub(crate) fn label(self) -> String {
        let rows = match self.rows {
            1 => crate::i18n::t("palette.1_row").to_string(),
            rows => format!("{} rows", crate::ui::group_thousands(rows as u64)),
        };
        match self.drawn == self.rows {
            true => rows,
            false => crate::i18n::tf(
                "result_map.of",
                &[
                    ("value1", &(crate::ui::group_thousands(self.drawn as u64))),
                    ("rows", &rows),
                ],
            ),
        }
    }
}

/// A spatial column the user picked: by place, since two can share a name
/// (`select a.geom, b.geom`), and by name, so a run that moves it keeps it.
#[derive(Clone)]
struct Chosen {
    index: usize,
    name: String,
}

/// The column a map of `grid` draws: the chosen one where it still is, else
/// the first spatial column of its name, else the first spatial column.
fn drawn_column(grid: &ResultGrid, chosen: Option<&Chosen>) -> Option<usize> {
    let spatial: Vec<usize> = grid.spatial_columns().collect();
    let first = *spatial.first()?;
    let Some(chosen) = chosen else {
        return Some(first);
    };
    let named = |col: &&usize| grid.columns()[**col].name == chosen.name;
    let in_place = spatial
        .iter()
        .filter(named)
        .find(|col| **col == chosen.index);
    Some(
        *in_place
            .or_else(|| spatial.iter().find(named))
            .unwrap_or(&first),
    )
}

/// What the map of the result in front should draw now.
fn wanted(session: &Session, cx: &App) -> Option<Drawn> {
    let results = session.active_results()?;
    let grid = results.read(cx).delegate();
    let chosen = session
        .result_views()
        .and_then(|views| views.map.as_ref())
        .and_then(|map| map.chosen.as_ref());
    Some(Drawn {
        grid: results.entity_id(),
        column: drawn_column(grid, chosen)?,
        revision: grid.fetched_revision(),
    })
}

impl Workspace {
    /// Give the Map view in front the layer of its result, before the frame
    /// so render only reads it, and keep its selection on the grid's row.
    pub(crate) fn sync_result_map(&mut self, cx: &mut Context<Self>) {
        let Some((owner, session)) = self
            .profile()
            .map(|profile| (profile.id.clone(), &profile.session))
        else {
            return;
        };
        if session.shown_view(cx) != ResultView::Map {
            return;
        }
        let (Some(results), Some(source)) =
            (session.active_results().cloned(), wanted(session, cx))
        else {
            return;
        };
        let tab = session.active;
        let col = source.column;
        let grid = results.read(cx).delegate();
        let selected = grid.selected_row();
        let data_type = grid.columns()[col].data_type.clone().unwrap_or_default();
        let result = grid.shared_result();
        let Some(views) = self
            .profile_mut()
            .and_then(|profile| profile.session.result_views_mut(tab))
        else {
            return;
        };
        let map = views.map.get_or_insert_default();
        if let Some(view) = &map.view
            && map.drawn.is_some_and(|(drawn, _)| drawn == source)
        {
            // Back on the column drawn before another's parse landed: that
            // parse is for a column no longer wanted.
            map.asked = None;
            view.update(cx, |view, cx| view.select(selected, cx));
            return;
        }
        if map
            .asked
            .as_ref()
            .is_some_and(|(asked, _)| *asked == source)
        {
            return;
        }
        let parse = spawn_blocking(cx.background_executor(), move || {
            let cells = result
                .rows
                .iter()
                .enumerate()
                .filter_map(|(row, cells)| Some((row, cells.get(col)?)));
            let layer = map::column_layer(&data_type, cells);
            let count = Count {
                drawn: layer.features.len(),
                rows: result.rows.len(),
            };
            (layer, count)
        });
        let task = cx.spawn(async move |workspace, cx| {
            let (layer, count) = parse.await;
            workspace
                .update(cx, |workspace, cx| {
                    workspace.land_result_map(&owner, tab, source, layer, count, cx)
                })
                .ok();
        });
        map.asked = Some((source, task));
    }

    fn land_result_map(
        &mut self,
        owner: &str,
        tab: Tab,
        source: Drawn,
        layer: Layer,
        count: Count,
        cx: &mut Context<Self>,
    ) {
        // The profile that asked, not the one in front: a parse that lands
        // after a switch must still clear its request, or that map waits on
        // it for good once the user comes back.
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == owner) else {
            return;
        };
        // A choice made since the parse was asked for, before a sync could
        // replace it, wants another layer.
        let still_wanted =
            profile.session.active == tab && wanted(&profile.session, cx) == Some(source);
        let Some(map) = profile
            .session
            .result_views_mut(tab)
            .and_then(|views| views.map.as_mut())
            .filter(|map| {
                map.asked
                    .as_ref()
                    .is_some_and(|(asked, _)| *asked == source)
            })
        else {
            return;
        };
        map.asked = None;
        if !still_wanted {
            return;
        }
        map.drawn = Some((source, count));
        match &map.view {
            Some(view) => view.update(cx, |view, cx| view.show(layer, cx)),
            None => {
                let view = cx.new(|cx| MapView::new(layer, None, Mount::Pane, cx));
                map._picked = Some(cx.subscribe(&view, |workspace, _, Picked(row), cx| {
                    workspace.select_map_row(*row, cx)
                }));
                map.view = Some(view);
            }
        }
        cx.notify();
    }

    /// A click on the map selects its row in the grid, as a click on the
    /// row would: the row panel, Copy Row and the gutter follow.
    fn select_map_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(session) = self.profile().map(|profile| &profile.session) else {
            return;
        };
        let Some(results) = session.active_results().cloned() else {
            return;
        };
        // A pick on a layer a newer result or another column has outdated
        // names a row of another layer.
        let current = session
            .result_views()
            .and_then(|views| views.map.as_ref())
            .and_then(|map| map.drawn)
            .is_some_and(|(drawn, _)| Some(drawn) == wanted(session, cx));
        if current {
            results.update(cx, |table, cx| table.set_selected_row(row, cx));
        }
    }

    /// Draw the result in front's column at `index`, named `name`, on its map.
    fn choose_map_column(&mut self, index: usize, name: String, cx: &mut Context<Self>) {
        let Some(session) = self.profile_mut().map(|profile| &mut profile.session) else {
            return;
        };
        let Some(views) = session.result_views_mut(session.active) else {
            return;
        };
        views.map.get_or_insert_default().chosen = Some(Chosen { index, name });
        cx.notify();
    }
}

/// The Map view's controls, drawn beside the result view switch, and the
/// pane it draws in the grid's place.
pub(crate) fn render_result_map(
    session: &Session,
    results: &Entity<TableState<ResultGrid>>,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> (Div, Div) {
    let map = session.result_views().and_then(|views| views.map.as_ref());
    let source = wanted(session, cx);
    // Only a layer of what is wanted now is shown or counted; until it lands
    // the view is kept, for `show` to hold its place over the same ground.
    let current = map
        .and_then(|map| map.drawn)
        .filter(|(drawn, _)| Some(*drawn) == source)
        .and_then(|(_, count)| Some((map?.view.as_ref()?, count)));
    let grid = results.read(cx).delegate();
    let spatial: Vec<(usize, String)> = grid
        .spatial_columns()
        .map(|col| (col, grid.columns()[col].name.clone()))
        .collect();
    let pane = render_pane(grid, source, current, t);
    let count = current.map(|(_, count)| count);
    (
        render_chrome(spatial, source.map(|source| source.column), count, t, cx),
        pane,
    )
}

/// Which spatial column the map draws, where there is more than one, and
/// how many rows drew.
fn render_chrome(
    spatial: Vec<(usize, String)>,
    drawn: Option<usize>,
    count: Option<Count>,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> Div {
    let picker = (spatial.len() > 1).then(|| {
        div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .children(spatial.into_iter().map(|(col, name)| {
                let selector = format!("map-column-{col}");
                choice_button(("map-column", col), name.clone(), drawn == Some(col), t, cx)
                    .accessibility_label(crate::i18n::tf(
                        "result_map.draw_on_the_map",
                        &[("name", &name)],
                    ))
                    .debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |workspace, _, _, cx| {
                        workspace.choose_map_column(col, name.clone(), cx);
                    }))
            }))
    });
    let count = count.map(|count| {
        div()
            .text_color(t.text_faint)
            .debug_selector(|| "map-count".into())
            .child(count.label())
    });
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_MD))
        .children(picker)
        .children(count)
}

/// The map itself, or why there is nothing on it. Blank while the wanted
/// layer is read, which takes a moment only on a very large result.
fn render_pane(
    grid: &ResultGrid,
    source: Option<Drawn>,
    current: Option<(&Entity<MapView>, Count)>,
    t: Theme,
) -> Div {
    let pane = div().size_full().min_h_0().min_w_0().flex().flex_col();
    match (source, current) {
        (Some(source), Some((_, count))) if count.drawn == 0 => pane
            .items_center()
            .justify_center()
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_muted)
            .child(crate::i18n::tf(
                "result_map.no_value_of_has_a_shape_to",
                &[(
                    "value1",
                    &(grid
                        .columns()
                        .get(source.column)
                        .map_or("", |column| column.name.as_str())),
                )],
            )),
        (_, Some((view, _))) => pane
            .debug_selector(|| "map-pane".into())
            .child(view.clone()),
        (Some(_), None) => pane.debug_selector(|| "map-loading".into()),
        (None, None) => pane,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_says_how_many_rows_drew_only_when_some_did_not() {
        let label = |drawn, rows| Count { drawn, rows }.label();
        assert_eq!(label(812, 1000), "812 of 1,000 rows");
        assert_eq!(label(1000, 1000), "1,000 rows");
        assert_eq!(label(1, 1), "1 row");
        assert_eq!(label(0, 1), "0 of 1 row");
    }
}
