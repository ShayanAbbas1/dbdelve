//! Geographic cards use the result map's projection, gestures, attribution
//! and shared tile consent. No street tiles are needed to draw the data.

use super::*;
use crate::map::{self, Crs, Layer, Shape, Vec2};
use crate::map_view::{MapView, Mount, Picked};
use gpui::{RenderOnce, Task};

#[derive(Clone, Copy)]
pub(super) struct Map {
    revision: u64,
    x: usize,
    y: Option<usize>,
}

pub(super) fn map(data: &db::QueryResult, card: &Card) -> View {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let x = card.x.expect("validated map x");
    let name = |i: usize| short(&data.columns[i].name);
    View {
        skipped: 0,
        content: Content::Map(Map {
            revision: NEXT.fetch_add(1, Ordering::Relaxed),
            x,
            y: card.y,
        }),
        caption: match card.y {
            Some(y) => crate::i18n::tf(
                "boards.geography.longitude_latitude",
                &[("name_x", &(name(x))), ("name_y", &(name(y)))],
            ),
            None => crate::i18n::tf("boards.geography.geometry", &[("name_x", &(name(x)))]),
        },
    }
}

impl Map {
    pub(super) fn layer(self, data: &db::QueryResult, rows: &[usize]) -> Layer {
        let cells = rows
            .iter()
            .filter_map(|&i| Some((i, data.rows[i].get(self.x)?)));
        if let Some(y) = self.y {
            let points = cells.filter_map(|(i, x)| {
                let lon = operand(Some(x))?;
                let lat = operand(data.rows[i].get(y))?;
                (lon.abs() <= 180. && lat.abs() <= 90.)
                    .then(|| (i, vec![Shape::Point(Vec2::new(lon, lat))]))
            });
            Layer::new(Crs::LonLat, points)
        } else {
            let ty = data.columns[self.x]
                .data_type
                .as_deref()
                .unwrap_or_default();
            map::column_layer(ty, cells)
        }
    }

    pub(super) fn render(&self, set: &Projection, t: Theme) -> impl IntoElement + use<> {
        MapCard {
            map: *self,
            data: set.data.clone(),
            rows: set.rows.clone(),
            theme: t,
        }
    }
}

#[derive(IntoElement)]
struct MapCard {
    map: Map,
    data: Arc<db::QueryResult>,
    rows: Arc<[usize]>,
    theme: Theme,
}

struct State {
    view: Option<Entity<MapView>>,
    drawn: Option<usize>,
    _load: Task<()>,
}

impl RenderOnce for MapCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let total = self.rows.len();
        let t = self.theme;
        // Reprojection creates a new key. A slow WKT parse cannot replace
        // the new filtered layer, even after changing tabs or editing a card.
        let state = window.use_keyed_state(
            ("board-map", self.map.revision),
            cx,
            |_, cx: &mut Context<State>| {
                let load = spawn_blocking(cx.background_executor(), move || {
                    self.map.layer(&self.data, &self.rows)
                });
                let task = cx.spawn(async move |state, cx| {
                    let layer = load.await;
                    _ = state.update(cx, |state, cx| {
                        state.drawn = Some(layer.features.len());
                        if !layer.features.is_empty() {
                            let view = cx.new(|cx| MapView::new(layer, None, Mount::Field, cx));
                            cx.subscribe(&view, |_, map, Picked(row), cx| {
                                map.update(cx, |map, cx| map.select(Some(*row), cx));
                            })
                            .detach();
                            state.view = Some(view);
                        }
                        cx.notify();
                    });
                });
                State {
                    view: None,
                    drawn: None,
                    _load: task,
                }
            },
        );
        let view = state.read(cx).view.clone();
        let label = match state.read(cx).drawn {
            None => crate::i18n::t("boards.geography.projecting_map").to_owned(),
            Some(0) if total == 0 => {
                crate::i18n::t("boards.geography.no_rows_to_display").to_owned()
            }
            Some(0) => {
                crate::i18n::t("boards.geography.no_valid_coordinates_or_geometries").to_owned()
            }
            Some(drawn) => crate::i18n::tf(
                "boards.geography.drag_to_pan_double_click_to_fit",
                &[("row_readout_drawn_total", &(row_readout(drawn, total)))],
            ),
        };
        if let Some(map) = &view {
            map.update(cx, |map, cx| map.set_accent(t.accent.into(), cx));
        }
        div().flex().flex_col().gap(px(6.)).children(view).child(
            line(label)
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_map_plots_only_valid_lon_lat_pairs_in_the_visible_rows() {
        let data = db::result(
            &["lon", "lat"],
            &[
                &[Some("-73.95"), Some("40.69")],
                &[Some("-120"), Some("29.3")],
                &[Some("200"), Some("60")],
                &[Some("NaN"), Some("20")],
                &[Some("2"), Some("-99")],
                &[None, Some("45")],
            ],
        );
        let map = Map {
            revision: 0,
            x: 0,
            y: Some(1),
        };
        let layer = map.layer(&data, &[1, 2, 3, 4, 5]);
        assert_eq!(layer.crs, Crs::LonLat);
        assert_eq!(layer.features.len(), 1);
        assert_eq!(layer.features[0].row, 1);
        assert_eq!(
            layer.features[0].shapes,
            [Shape::Point(Crs::LonLat.project(Vec2::new(-120., 29.3)))]
        );
    }

    #[test]
    fn wkt_maps_respect_the_projection_and_reject_empty_geometries() {
        let data = db::result(
            &["shape"],
            &[
                &[Some("POINT EMPTY")],
                &[Some("SRID=3857;LINESTRING(2 5, 3 6)")],
                &[Some("not a point")],
            ],
        );
        let map = Map {
            revision: 0,
            x: 0,
            y: None,
        };
        let layer = map.layer(&data, &[0, 1, 2]);
        assert_eq!(layer.crs, Crs::Planar);
        assert_eq!(layer.features.len(), 1);
        assert_eq!(layer.features[0].row, 1);
    }
}
