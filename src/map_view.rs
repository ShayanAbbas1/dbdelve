//! A map of shapes, painted by hand: a graticule, the street map's tiles when
//! the user has allowed them, and the shapes on top. The model side
//! (projection, viewport, which tiles) is in `map`; this owns the pointer,
//! the paint and the consent question.
//!
//! Nothing here animates: a frame is drawn when a gesture or an arriving tile
//! notifies the view (`docs/agents/ui.md`, "Animation"). It takes no focus and
//! binds no keys, so putting one on a panel leaves the keyboard where it was.

use gpui::{
    App, BorderStyle, Bounds, Context, Corners, CursorStyle, DispatchPhase, Edges, Entity,
    EntityId, FillOptions, FillRule, Hitbox, HitboxBehavior, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Path, PathBuilder,
    PathStyle, PinchEvent, Pixels, Render, ScrollWheelEvent, Styled, Subscription, Window, canvas,
    div, point, prelude::FluentBuilder, px, quad, size,
};

use crate::map::{
    self, Crs, PlacedTile, Shape, Vec2, Viewport,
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
const STROKE: f32 = 2.0;
/// Screen points closer than this to the last kept are one point to the eye.
const MIN_POINT_GAP: f64 = 0.75;
/// How much of the street map's brightness a dark theme keeps.
const DARK_TILE_DIM: f32 = 0.5;

pub struct MapView {
    id: EntityId,
    shapes: Vec<Shape>,
    crs: Crs,
    /// The largest absolute coordinate in `shapes`, which bounds the zoom.
    reach: f64,
    /// `None` until the pane has a size, and again after a double-click, so
    /// the next frame fits.
    viewport: Option<Viewport>,
    bounds: Bounds<Pixels>,
    /// The street map's tiles under the pane as `place` last laid them out,
    /// which paint draws.
    placed: Vec<PlacedTile>,
    dragging: Option<gpui::Point<Pixels>>,
    tiles: Entity<Tiles>,
    _tiles_changed: Subscription,
}

impl MapView {
    pub fn new(shapes: Vec<Shape>, crs: Crs, cx: &mut Context<Self>) -> Self {
        let tiles = map::tiles::shared(cx);
        cx.on_release(|map, cx| {
            let id = map.id;
            map.tiles.update(cx, |tiles, _| tiles.release(id));
        })
        .detach();
        Self {
            id: cx.entity_id(),
            reach: map::reach(crs, &shapes),
            shapes,
            crs,
            viewport: None,
            bounds: Bounds::default(),
            placed: Vec::new(),
            dragging: None,
            _tiles_changed: cx.observe(&tiles, |_, _, cx| cx.notify()),
            tiles,
        }
    }

    fn pane(&self) -> Vec2 {
        vec2(point(self.bounds.size.width, self.bounds.size.height))
    }

    fn local(&self, position: gpui::Point<Pixels>) -> Vec2 {
        vec2(position - self.bounds.origin)
    }

    /// What the street map is, or `None` where it cannot be under the shapes.
    fn street_map(&self, cx: &App) -> Option<MapTiles> {
        self.crs.has_tiles().then(|| self.tiles.read(cx).consent())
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
            .get_or_insert_with(|| Viewport::fit(self.crs, &self.shapes, pane, MARGIN));
        if self.crs.has_tiles() {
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
        } else {
            self.dragging = Some(event.position);
        }
        cx.notify();
    }

    fn drag(&mut self, to: gpui::Point<Pixels>, cx: &mut Context<Self>) {
        let (Some(from), Some(view)) = (self.dragging, self.viewport.as_mut()) else {
            return;
        };
        view.pan(vec2(to - from));
        self.dragging = Some(to);
        cx.notify();
    }

    fn release(&mut self, cx: &mut Context<Self>) {
        if self.dragging.take().is_some() {
            cx.notify();
        }
    }

    fn zoom(&mut self, at: gpui::Point<Pixels>, factor: f64, cx: &mut Context<Self>) {
        let (anchor, pane, crs, reach) = (self.local(at), self.pane(), self.crs, self.reach);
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
        let pane = self.pane();
        let dark = t.appearance == Appearance::Dark;
        let crs = self.crs;
        let screen = |at: Vec2| view.to_screen(crs.project(at), pane);

        // A layer per stage: within one, gpui paints every quad before every
        // image, which would put the grid over the tiles and the veil under them.
        window.paint_layer(bounds, |window| {
            paint_grid(self.crs, view, bounds, t, window)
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
        let accent: Hsla = t.accent.into();
        let wash = accent.opacity(layout::ACCENT_WASH);
        window.paint_layer(bounds, |window| {
            self.paint_shapes(&screen, bounds.origin, halo, accent, wash, window)
        });
    }

    /// `screen` puts a coordinate in the pane, in pixels from its top left.
    /// Every shape is cut to the pane before it becomes a window position.
    fn paint_shapes(
        &self,
        screen: &impl Fn(Vec2) -> Vec2,
        origin: gpui::Point<Pixels>,
        halo: Hsla,
        accent: Hsla,
        wash: Hsla,
        window: &mut Window,
    ) {
        let clip = map::pane_clip(self.pane());
        let at = |local: Vec2| origin + point(px(local.x as f32), px(local.y as f32));
        let placed = |points: Vec<Vec2>| points.into_iter().map(at).collect::<Vec<_>>();
        let thinned = |coords: &[Vec2]| thin(coords.iter().map(|coord| screen(*coord)));
        for shape in &self.shapes {
            match shape {
                Shape::Polygon(rings) => {
                    let rings: Vec<_> = rings
                        .iter()
                        .map(|ring| placed(map::clip_ring(&thinned(ring), clip)))
                        .filter(|ring| ring.len() >= 3)
                        .collect();
                    if let Some(path) = fill_path(&rings) {
                        window.paint_path(path, wash);
                    }
                    for ring in &rings {
                        paint_stroke(ring, true, halo, accent, window);
                    }
                }
                Shape::Line(line) => {
                    for run in map::clip_line(&thinned(line), clip) {
                        paint_stroke(&placed(run), false, halo, accent, window);
                    }
                }
                Shape::Point(coord) => {
                    let local = screen(*coord);
                    if !clip.contains(local) {
                        continue;
                    }
                    let centre = at(local);
                    let r = px(POINT_RADIUS);
                    window.paint_quad(quad(
                        Bounds::new(centre - point(r, r), size(r * 2.0, r * 2.0)),
                        Corners::all(r),
                        wash,
                        Edges::all(px(STROKE)),
                        accent,
                        BorderStyle::Solid,
                    ));
                }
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

/// Screen points thinned to what the eye can tell apart, the last always
/// kept: a country's border has more vertices than the pane has pixels.
fn thin(points: impl ExactSizeIterator<Item = Vec2>) -> Vec<Vec2> {
    let count = points.len();
    let mut kept: Vec<Vec2> = Vec::with_capacity(count.min(4096));
    for (index, here) in points.enumerate() {
        let near = kept.last().is_some_and(|prev| {
            (here.x - prev.x).abs() < MIN_POINT_GAP && (here.y - prev.y).abs() < MIN_POINT_GAP
        });
        if !near || index + 1 == count {
            kept.push(here);
        }
    }
    kept
}

fn paint_stroke(
    points: &[gpui::Point<Pixels>],
    closed: bool,
    halo: Hsla,
    ink: Hsla,
    window: &mut Window,
) {
    if points.len() < 2 {
        return;
    }
    for (width, colour) in [(STROKE + 2.0, halo), (STROKE, ink)] {
        let mut stroke = PathBuilder::stroke(px(width));
        stroke.add_polygon(points, closed);
        if let Ok(path) = stroke.build() {
            window.paint_path(path, colour);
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
        let pane = div()
            .relative()
            .w_full()
            .h(px(MAP_HEIGHT))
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
            .flex_shrink_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(layout::RADIUS_CONTROL))
            .border_1()
            .border_color(t.border)
            .bg(t.panel_glass())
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
                                .child("Show the street map? Tiles load from openstreetmap.org"),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(layout::SPACE_XS))
                                .child(
                                    ui::button(
                                        "map-allow",
                                        "Allow",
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
                                        "No thanks",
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
