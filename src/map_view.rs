//! A map of shapes, painted by hand: a graticule, the street map's tiles when
//! the user has allowed them, and the shapes on top. The model side
//! (projection, viewport, which tiles) is in `map`; this owns the pointer,
//! the paint and the consent question.
//!
//! One view draws a single value in the row panel and every row of a result
//! in its pane: a value is a one-row layer whose row is the selected one.
//!
//! Nothing here animates: a frame is drawn when a gesture, a new selection or
//! an arriving tile notifies the view (`docs/agents/ui.md`, "Animation"). It
//! takes no focus and binds no keys, so putting one on a panel leaves the
//! keyboard where it was.

use gpui::{
    App, BorderStyle, Bounds, Context, Corners, CursorStyle, DispatchPhase, Edges, Entity,
    EntityId, EventEmitter, FillOptions, FillRule, Hitbox, HitboxBehavior, Hsla,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Path, PathBuilder, PathStyle, PinchEvent, Pixels, Render, ScrollWheelEvent,
    Styled, Subscription, Window, canvas, div, point, prelude::FluentBuilder, px, quad, size,
};

use crate::map::{
    self, Crs, Layer, PlacedTile, Shape, Vec2, Viewport,
    tiles::{MapTiles, Tiles},
};
use crate::theme::{Appearance, Theme, layout, theme};
use crate::ui::{self, Control, Tone};

/// Tall enough to read a shape, short enough to leave the row panel's other
/// fields in view.
pub const MAP_HEIGHT: f32 = 200.0;
/// Clear space round a fitted shape.
const MARGIN: f64 = 24.0;
/// What a wheel's vertical pixels do to the zoom, as the diagram has it.
const WHEEL_ZOOM: f64 = 1.0 / 200.0;
const POINT_RADIUS: f32 = 5.0;
/// The selected row's point, a size up so it is found in a dense cloud.
const SELECTED_POINT_RADIUS: f32 = 7.0;
const STROKE: f32 = 2.0;
/// How far from a shape a click still picks it, in pixels.
const PICK_SLOP: f64 = POINT_RADIUS as f64 + 3.0;
/// How far the pointer may travel between press and release and still be a
/// click rather than a drag.
const CLICK_TRAVEL: f32 = 3.0;
/// How much of the accent a row other than the selected one keeps: present,
/// but quieter than the row the grid is on.
const QUIET: f32 = 0.55;
/// How much of the street map's brightness a dark theme keeps.
const DARK_TILE_DIM: f32 = 0.5;

/// Where a map sits, which decides its size and frame.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mount {
    /// A card of fixed height among the row panel's fields.
    Field,
    /// The whole of the result pane, in the grid's place.
    Pane,
}

/// A click landed on the value of this row.
pub struct Picked(pub usize);

impl EventEmitter<Picked> for MapView {}

/// Each feature's shapes thinned for `scale`, by index, filled in as
/// features come into view: a pan reuses them, a zoom starts over.
#[derive(Default)]
struct Thinned {
    scale: f64,
    features: Vec<Option<Vec<Shape>>>,
}

pub struct MapView {
    id: EntityId,
    layer: Layer,
    /// The grid's row, drawn in the accent and on top; every other row is
    /// drawn quieter.
    selected: Option<usize>,
    mount: Mount,
    accent: Option<Hsla>,
    /// The largest absolute coordinate in `layer`, which bounds the zoom.
    reach: f64,
    /// `None` until the pane has a size, and again after a double-click, so
    /// the next frame fits.
    viewport: Option<Viewport>,
    thinned: Thinned,
    bounds: Bounds<Pixels>,
    /// The street map's tiles under the pane as `place` last laid them out,
    /// which paint draws.
    placed: Vec<PlacedTile>,
    dragging: Option<gpui::Point<Pixels>>,
    /// Where the button went down, until the pointer travels far enough for
    /// the press to be a drag.
    pressed: Option<gpui::Point<Pixels>>,
    tiles: Entity<Tiles>,
    _tiles_changed: Subscription,
}

impl MapView {
    pub fn new(
        layer: Layer,
        selected: Option<usize>,
        mount: Mount,
        cx: &mut Context<Self>,
    ) -> Self {
        let tiles = map::tiles::shared(cx);
        cx.on_release(|map, cx| {
            let id = map.id;
            map.tiles.update(cx, |tiles, _| tiles.release(id));
        })
        .detach();
        Self {
            id: cx.entity_id(),
            reach: layer.reach(),
            layer,
            selected,
            mount,
            accent: None,
            viewport: None,
            thinned: Thinned::default(),
            bounds: Bounds::default(),
            placed: Vec::new(),
            dragging: None,
            pressed: None,
            _tiles_changed: cx.observe(&tiles, |_, _, cx| cx.notify()),
            tiles,
        }
    }

    /// Draws `layer` in place of the one drawn. The pan and zoom stay where
    /// the user left them while it covers the same ground, as the same rows
    /// sorted do; any other layer is fitted afresh. A press begun on the old
    /// layer picks nothing: its rows are not this one's.
    pub fn show(&mut self, layer: Layer, cx: &mut Context<Self>) {
        if !layer.same_ground(&self.layer) {
            self.viewport = None;
        }
        self.pressed = None;
        self.dragging = None;
        // A planar layer never asks for tiles, so the old layer's would stay
        // wanted, and unevictable, for as long as this view lives.
        if !layer.crs.has_tiles() {
            self.placed.clear();
            let id = self.id;
            self.tiles.update(cx, |tiles, _| tiles.release(id));
        }
        self.reach = layer.reach();
        self.layer = layer;
        self.thinned = Thinned::default();
        cx.notify();
    }

    pub(crate) fn set_accent(&mut self, accent: Hsla, cx: &mut Context<Self>) {
        if self.accent != Some(accent) {
            self.accent = Some(accent);
            cx.notify();
        }
    }

    pub fn select(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        if self.selected != row {
            self.selected = row;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    fn pane(&self) -> Vec2 {
        vec2(point(self.bounds.size.width, self.bounds.size.height))
    }

    /// Where in the window `row`'s value starts, as last painted.
    #[cfg(test)]
    pub fn window_position_of(&self, row: usize) -> Option<gpui::Point<Pixels>> {
        let feature = self
            .layer
            .features
            .iter()
            .find(|feature| feature.row == row)?;
        let first = feature.shapes.first()?.coords().next()?;
        let at = self.viewport?.to_screen(first, self.pane());
        Some(self.bounds.origin + point(px(at.x as f32), px(at.y as f32)))
    }

    fn local(&self, position: gpui::Point<Pixels>) -> Vec2 {
        vec2(position - self.bounds.origin)
    }

    /// What the street map is, or `None` where it cannot be under the shapes.
    fn street_map(&self, cx: &App) -> Option<MapTiles> {
        self.layer
            .crs
            .has_tiles()
            .then(|| self.tiles.read(cx).consent())
    }

    /// Takes the canvas's bounds as laid out, fits on the first frame, and
    /// asks the cache for the tiles in view. `clipped` is the part of the
    /// window the canvas may paint in: a map scrolled out of the row panel is
    /// still laid out, and asks for nothing.
    fn place(&mut self, bounds: Bounds<Pixels>, clipped: Bounds<Pixels>, cx: &mut Context<Self>) {
        self.bounds = bounds;
        self.placed.clear();
        let pane = self.pane();
        if pane.x < 1.0 || pane.y < 1.0 {
            return;
        }
        let view = *self
            .viewport
            .get_or_insert_with(|| Viewport::fit(&self.layer, pane, MARGIN));
        if self.layer.crs.has_tiles() {
            if bounds.intersects(&clipped) {
                self.placed = map::visible_tiles(view, pane);
            }
            let (id, wanted) = (
                self.id,
                self.placed.iter().map(|placed| placed.tile).collect(),
            );
            self.tiles
                .update(cx, |tiles, cx| tiles.request(id, wanted, cx));
        }
    }

    fn press(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if event.click_count >= 2 {
            self.viewport = None;
            self.dragging = None;
            self.pressed = None;
        } else {
            self.dragging = Some(event.position);
            self.pressed = Some(event.position);
        }
        cx.notify();
    }

    fn drag(&mut self, to: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let (Some(from), Some(view)) = (self.dragging, self.viewport.as_mut()) else {
            return;
        };
        if self.pressed.is_some_and(|at| {
            let moved = to - at;
            f32::from(moved.x).hypot(f32::from(moved.y)) > CLICK_TRAVEL
        }) {
            self.pressed = None;
        }
        view.pan(vec2(to - from));
        self.dragging = Some(to);
        cx.notify();
    }

    /// The end of a drag, or of a click, which picks the row drawn under it.
    fn release(&mut self, cx: &mut Context<Self>) {
        let picked = self.pressed.take().and_then(|at| {
            let view = self.viewport?;
            map::hit(
                &self.layer,
                view,
                self.pane(),
                self.local(at),
                PICK_SLOP,
                self.selected,
            )
        });
        if self.dragging.take().is_some() {
            cx.notify();
        }
        if let Some(row) = picked {
            cx.emit(Picked(row));
        }
    }

    fn zoom(&mut self, at: gpui::Point<Pixels>, factor: f64, cx: &mut Context<Self>) {
        let (anchor, pane, crs, reach) = (self.local(at), self.pane(), self.layer.crs, self.reach);
        if let Some(view) = self.viewport.as_mut() {
            view.zoom_at(crs, anchor, pane, factor, reach);
            cx.notify();
        }
    }

    fn answer(&mut self, choice: MapTiles, cx: &mut Context<Self>) {
        self.tiles
            .update(cx, |tiles, cx| tiles.set_consent(choice, cx));
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(view), t) = (self.viewport, *theme(cx)) else {
            return;
        };
        let dark = t.appearance == Appearance::Dark;

        // A layer per stage: within one, gpui paints every quad before every
        // image, which would put the grid over the tiles and the veil under them.
        window.paint_layer(bounds, |window| {
            paint_grid(self.layer.crs, view, bounds, t, window)
        });
        let placed: Vec<_> = {
            let tiles = self.tiles.read(cx);
            self.placed
                .iter()
                .filter_map(|placed| {
                    Some((tile_bounds(*placed, bounds), tiles.image(placed.tile)?))
                })
                .collect()
        };
        if !placed.is_empty() {
            window.paint_layer(bounds, |window| {
                for (tile, image) in &placed {
                    _ = window.paint_image(
                        *tile,
                        *tile,
                        Corners::default(),
                        image.clone(),
                        0,
                        dark,
                    );
                }
            });
            // Street maps are drawn for daylight: a dark theme gets them without
            // their colour and under a veil of its own plane, so the map sits in
            // the window rather than glaring out of it.
            if dark {
                let veil = Hsla::from(t.panel.alpha(DARK_TILE_DIM));
                window.paint_layer(bounds, |window| {
                    for (tile, _) in &placed {
                        window.paint_quad(gpui::fill(*tile, veil));
                    }
                });
            }
        }
        // A beat of the panel's own tone under every stroke, so a line reads
        // against the street map as it does against the grid.
        let halo: Hsla = t.panel.alpha(0.7).into();
        let accent = self.accent.unwrap_or_else(|| t.accent.into());
        let inks = Inks {
            halo,
            selected: (accent, accent.opacity(layout::ACCENT_WASH)),
            quiet: (
                accent.opacity(QUIET),
                accent.opacity(layout::ACCENT_WASH * QUIET),
            ),
        };
        let drawn = self.thin_in_view(view);
        window.paint_layer(bounds, |window| {
            self.paint_shapes(view, &drawn, bounds.origin, inks, window)
        });
    }

    /// The features a frame of `view` draws, by index in drawing order, each
    /// thinned for its scale: only those that reach the pane.
    fn thin_in_view(&mut self, view: Viewport) -> Vec<usize> {
        let pane = self.pane();
        let clip = map::pane_clip(pane);
        let in_view = map::Bounds {
            min: view.to_world(clip.min, pane),
            max: view.to_world(clip.max, pane),
        };
        if self.thinned.scale != view.scale
            || self.thinned.features.len() != self.layer.features.len()
        {
            self.thinned = Thinned {
                scale: view.scale,
                features: vec![None; self.layer.features.len()],
            };
        }
        let drawn: Vec<usize> = self
            .layer
            .drawing_order(self.selected)
            .filter(|index| self.layer.features[*index].bounds.intersects(in_view))
            .collect();
        for &index in &drawn {
            self.thinned.features[index].get_or_insert_with(|| {
                self.layer.features[index]
                    .shapes
                    .iter()
                    .map(|shape| shape.drawn(view.scale))
                    .collect()
            });
        }
        drawn
    }

    /// `drawn` are the features in view, bottom first, already thinned.
    /// Every polygon is drawn before every line and every line before every
    /// point, so nothing small is buried under something large, and within a
    /// kind the selected row last; `map::hit` picks in the same order. Every
    /// shape is cut to the pane before it becomes a window position.
    fn paint_shapes(
        &self,
        view: Viewport,
        drawn: &[usize],
        origin: gpui::Point<Pixels>,
        inks: Inks,
        window: &mut Window,
    ) {
        let pane = self.pane();
        let clip = map::pane_clip(pane);
        let at = |local: Vec2| origin + point(px(local.x as f32), px(local.y as f32));
        let on_screen = |coords: &[Vec2]| {
            coords
                .iter()
                .map(|coord| view.to_screen(*coord, pane))
                .collect::<Vec<_>>()
        };
        let placed = |points: Vec<Vec2>| points.into_iter().map(at).collect::<Vec<_>>();
        let shapes = |selected: bool| {
            drawn
                .iter()
                .filter(move |&&index| {
                    (Some(self.layer.features[index].row) == self.selected) == selected
                })
                .filter_map(|&index| self.thinned.features[index].as_ref())
                .flatten()
        };
        let passes = [(false, inks.quiet), (true, inks.selected)];
        for (selected, (ink, wash)) in passes {
            let polygons: Vec<Pieces> = shapes(selected)
                .filter_map(|shape| match shape {
                    Shape::Polygon(rings) => Some(
                        rings
                            .iter()
                            .map(|ring| placed(map::clip_ring(&on_screen(ring), clip)))
                            .filter(|ring| ring.len() >= 3)
                            .collect(),
                    ),
                    _ => None,
                })
                .collect();
            for rings in &polygons {
                if let Some(path) = fill_path(rings) {
                    window.paint_path(path, wash);
                }
            }
            paint_strokes(&polygons, true, inks.halo(selected), ink, window);
        }
        for (selected, (ink, _)) in passes {
            let lines: Vec<Pieces> = shapes(selected)
                .filter_map(|shape| match shape {
                    Shape::Line(line) => Some(
                        map::clip_line(&on_screen(line), clip)
                            .into_iter()
                            .filter(|run| run.len() >= 2)
                            .map(placed)
                            .collect(),
                    ),
                    _ => None,
                })
                .collect();
            paint_strokes(&lines, false, inks.halo(selected), ink, window);
        }
        for (selected, (ink, wash)) in passes {
            let r = px(match selected {
                true => SELECTED_POINT_RADIUS,
                false => POINT_RADIUS,
            });
            for shape in shapes(selected) {
                let Shape::Point(coord) = shape else {
                    continue;
                };
                let local = view.to_screen(*coord, pane);
                if !clip.contains(local) {
                    continue;
                }
                let centre = at(local);
                let disc = |r: Pixels| Bounds::new(centre - point(r, r), size(r * 2.0, r * 2.0));
                // The halo a selected stroke gets, round the dot, so it
                // stands off the points under it.
                if let Some(halo) = inks.halo(selected) {
                    let outer = r + px(2.0);
                    window.paint_quad(gpui::fill(disc(outer), halo).corner_radii(outer));
                }
                // The selected point is filled in its ink: a solid dot among
                // rings is found at a glance however dense the layer.
                let fill = match selected {
                    true => ink,
                    false => wash,
                };
                window.paint_quad(quad(
                    disc(r),
                    Corners::all(r),
                    fill,
                    Edges::all(px(STROKE)),
                    ink,
                    BorderStyle::Solid,
                ));
            }
        }
    }

    fn canvas(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let placed = view.clone();
        canvas(
            move |bounds, window, cx| {
                let clipped = window.content_mask().bounds;
                placed.update(cx, |map, cx| map.place(bounds, clipped, cx));
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |bounds, hitbox: Hitbox, window, cx| {
                view.update(cx, |map, cx| map.paint(bounds, window, cx));
                let dragging = view.read(cx).dragging.is_some();
                match dragging {
                    true => window.set_window_cursor_style(CursorStyle::ClosedHand),
                    false => window.set_cursor_style(CursorStyle::OpenHand, &hitbox),
                }
                listen(&view, &hitbox, window);
            },
        )
        .size_full()
    }
}

fn listen(view: &Entity<MapView>, hitbox: &Hitbox, window: &mut Window) {
    window.on_mouse_event({
        let (view, hitbox) = (view.clone(), hitbox.clone());
        move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble
                && event.button == MouseButton::Left
                && hitbox.is_hovered(window)
            {
                view.update(cx, |map, cx| map.press(event, cx));
            }
        }
    });
    window.on_mouse_event({
        let view = view.clone();
        move |event: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |map, cx| map.drag(event.position, cx));
            }
        }
    });
    window.on_mouse_event({
        let view = view.clone();
        move |event: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                view.update(cx, |map, cx| map.release(cx));
            }
        }
    });
    // The wheel only zooms with the secondary key down, as the diagram's does:
    // a map in the row panel's list would otherwise swallow every scroll that
    // happens to cross it.
    window.on_mouse_event({
        let (view, hitbox) = (view.clone(), hitbox.clone());
        move |event: &ScrollWheelEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble
                && event.modifiers.secondary()
                && hitbox.should_handle_scroll(window)
            {
                cx.stop_propagation();
                let dy = f64::from(f32::from(event.delta.pixel_delta(window.line_height()).y));
                view.update(cx, |map, cx| {
                    map.zoom(event.position, (dy * WHEEL_ZOOM).exp(), cx)
                });
            }
        }
    });
    window.on_mouse_event({
        let (view, hitbox) = (view.clone(), hitbox.clone());
        move |event: &PinchEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                cx.stop_propagation();
                let factor = (1.0 + f64::from(event.delta)).max(0.1);
                view.update(cx, |map, cx| map.zoom(event.position, factor, cx));
            }
        }
    });
}

fn vec2(at: gpui::Point<Pixels>) -> Vec2 {
    Vec2::new(f64::from(f32::from(at.x)), f64::from(f32::from(at.y)))
}

/// Whole pixels, so neighbouring tiles meet without a seam.
fn tile_bounds(placed: PlacedTile, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    let edge = |along: f64| px(along.round() as f32);
    let left = edge(placed.origin.x);
    let top = edge(placed.origin.y);
    Bounds::new(
        bounds.origin + point(left, top),
        size(
            edge(placed.origin.x + placed.size) - left,
            edge(placed.origin.y + placed.size) - top,
        ),
    )
}

/// Lines at round numbers, one pixel wide in the border's own tone.
fn paint_grid(crs: Crs, view: Viewport, bounds: Bounds<Pixels>, t: Theme, window: &mut Window) {
    let pane = vec2(point(bounds.size.width, bounds.size.height));
    let ink: Hsla = t.border.into();
    for line in map::grid_lines(crs, view, pane) {
        let at = px(line.at.floor() as f32);
        let rect = match line.vertical {
            true => Bounds::new(
                bounds.origin + point(at, px(0.)),
                size(px(1.), bounds.size.height),
            ),
            false => Bounds::new(
                bounds.origin + point(px(0.), at),
                size(bounds.size.width, px(1.)),
            ),
        };
        window.paint_quad(gpui::fill(rect, ink));
    }
}

/// The colours a frame draws in: a stroke and a fill for the selected row,
/// and for every other.
#[derive(Clone, Copy)]
struct Inks {
    halo: Hsla,
    selected: (Hsla, Hsla),
    quiet: (Hsla, Hsla),
}

impl Inks {
    /// The halo goes under the selected row's strokes alone, so its ink reads
    /// against the street map as it does against the grid. Under every row
    /// it would double the cost of a frame's strokes and blur a dense layer
    /// into one outline.
    fn halo(self, selected: bool) -> Option<Hsla> {
        selected.then_some(self.halo)
    }
}

/// One shape's runs or rings, in window positions.
type Pieces = Vec<Vec<gpui::Point<Pixels>>>;

/// Input points one path takes before it is painted and the next begun: lyon
/// numbers a path's vertices in `u16`, and a stroke makes several of each.
const BATCH_POINTS: usize = 8_000;

/// The halo, where there is one, under every stroke, then the ink. Each in as
/// few paths as fit, each shape whole in one of them: a path apiece cost a
/// tessellation and a draw apiece, a quarter of a frame of three thousand
/// polygons. Fills stay a path apiece, since lyon fills one path of many
/// rings in more than linear time: five times slower, measured.
fn paint_strokes(
    shapes: &[Pieces],
    closed: bool,
    halo: Option<Hsla>,
    ink: Hsla,
    window: &mut Window,
) {
    let halo = halo.map(|halo| (STROKE + 2.0, halo));
    for (width, colour) in halo.into_iter().chain([(STROKE, ink)]) {
        let mut path = PathBuilder::stroke(px(width));
        let mut points = 0;
        for pieces in shapes {
            let more: usize = pieces.iter().map(Vec::len).sum();
            if points > 0 && points + more > BATCH_POINTS {
                let full = std::mem::replace(&mut path, PathBuilder::stroke(px(width)));
                if let Ok(built) = full.build() {
                    window.paint_path(built, colour);
                }
                points = 0;
            }
            for piece in pieces {
                path.add_polygon(piece, closed);
            }
            points += more;
        }
        if points > 0
            && let Ok(built) = path.build()
        {
            window.paint_path(built, colour);
        }
    }
}

/// Every ring in one path, filled even-odd so a ring inside another is a hole.
fn fill_path(rings: &[Vec<gpui::Point<Pixels>>]) -> Option<Path<Pixels>> {
    if rings.is_empty() {
        return None;
    }
    let mut fill = PathBuilder::fill().with_style(PathStyle::Fill(
        FillOptions::default().with_fill_rule(FillRule::EvenOdd),
    ));
    for ring in rings {
        fill.add_polygon(ring, true);
    }
    fill.build().ok()
}

impl Render for MapView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *theme(cx);
        let street_map = self.street_map(cx);
        let small = px(layout::chrome(layout::TEXT_XS));
        // The question sits under the map rather than over it, so the shape it
        // is asked about stays in view however narrow the panel is.
        // Its own mask: the outer one also covers the consent strip, which a
        // point dragged past the pane's bottom edge would otherwise paint over.
        let field = self.mount == Mount::Field;
        let pane = div()
            .relative()
            .w_full()
            .map(|pane| match field {
                true => pane.h(px(MAP_HEIGHT)),
                false => pane.flex_1().min_h_0(),
            })
            .overflow_hidden()
            .child(self.canvas(cx))
            .when(street_map == Some(MapTiles::Allowed), |pane| {
                pane.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .right_0()
                        .px(px(layout::SPACE_XS))
                        .rounded_tl(px(layout::RADIUS_KEYCAP))
                        .bg(t.overlay.alpha(0.8))
                        .text_size(small)
                        .text_color(t.text_muted)
                        .child("© OpenStreetMap contributors"),
                )
            });
        div()
            .id("map")
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            // In the row panel a card among the fields; in the result pane
            // the grid's own plane, edge to edge as the grid is.
            .map(|map| match field {
                true => map
                    .flex_shrink_0()
                    .rounded(px(layout::RADIUS_CONTROL))
                    .border_1()
                    .border_color(t.border)
                    .bg(t.panel_glass()),
                false => map.size_full().min_h_0(),
            })
            .child(pane)
            .when(street_map == Some(MapTiles::Unasked), |map| {
                map.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(px(layout::SPACE_SM))
                        .gap_y(px(layout::SPACE_XS))
                        .px(px(layout::SPACE_SM))
                        .py(px(layout::SPACE_XS))
                        .border_t_1()
                        .border_color(t.border)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::t(
                                    "map_view.show_the_street_map_tiles_load_from",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(layout::SPACE_XS))
                                .child(
                                    ui::button(
                                        "map-allow",
                                        crate::i18n::t("map_view.allow"),
                                        Tone::Primary,
                                        Control::Inline,
                                        t,
                                    )
                                    .debug_selector(|| "map-allow".into())
                                    .on_click(cx.listener(
                                        |map, _, _, cx| map.answer(MapTiles::Allowed, cx),
                                    )),
                                )
                                .child(
                                    ui::button(
                                        "map-decline",
                                        crate::i18n::t("map_view.no_thanks"),
                                        Tone::Quiet,
                                        Control::Inline,
                                        t,
                                    )
                                    .debug_selector(|| "map-decline".into())
                                    .on_click(cx.listener(
                                        |map, _, _, cx| map.answer(MapTiles::Declined, cx),
                                    )),
                                ),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui::AppContext;

    use super::*;

    /// A view moved onto a plane lets go of the street map it showed, so the
    /// cache may evict those tiles.
    #[gpui::test]
    fn a_planar_layer_holds_no_tiles(cx: &mut gpui::TestAppContext) {
        let degrees = map::column_layer("geometry", [(0, "POINT (2.30 48.85)")]);
        let plane = map::column_layer("geometry", [(0, "SRID=27700;POINT (530000 180000)")]);
        let view = cx.new(|cx| MapView::new(degrees, None, Mount::Pane, cx));
        let tile = map::Tile { z: 5, x: 16, y: 11 };
        let tiles = cx.update(map::tiles::shared);
        tiles.update(cx, |tiles, _| tiles.hold(view.entity_id(), vec![tile]));
        view.update(cx, |view, cx| view.show(plane, cx));
        assert!(!tiles.read_with(cx, |tiles, _| tiles.is_shown(tile)));
    }
}
