//! One paint surface per drawing. Even dense paths share a single hit target
//! and don't create a UI element or retain a VM for each mark.
use super::*;
use crate::theme::color::Srgb;
use gpui::{Bounds, PathBuilder, Pixels, Point, TextAlign, TextRun, point, px, size};
use visual::drawing::{Geometry, Shape};

type Position = Point<Pixels>;

// Keep the last painted geometry with this projection. A replacement or
// off-screen card must never inherit a clean bill of health from another run.
#[derive(Default, Clone)]
pub(super) struct Measurements(Rc<std::cell::RefCell<Option<Painted>>>);

#[derive(Default)]
struct Painted {
    area: Bounds<Pixels>,
    labels: Vec<(usize, Bounds<Pixels>)>,
    tiny: Vec<usize>,
}

impl Measurements {
    pub(super) fn report(&self) -> serde_json::Value {
        use serde_json::json;
        let last = self.0.borrow();
        let Some(paint) = last.as_ref() else {
            return json!({"status":"unmeasured"});
        };
        // Inspect on request, never on pointer motion. Include axis labels,
        // and identify the original shape rather than each of its ticks.
        let mut overlaps = std::collections::BTreeSet::new();
        let mut clipped = std::collections::BTreeSet::new();
        for (i, (index, a)) in paint.labels.iter().enumerate() {
            if a.left() < paint.area.left()
                || a.right() > paint.area.right()
                || a.top() < paint.area.top()
                || a.bottom() > paint.area.bottom()
            {
                clipped.insert(*index);
            }
            for (other, b) in &paint.labels[..i] {
                if a.intersects(b) {
                    overlaps.extend([*index, *other]);
                }
            }
        }
        let mut report = json!({
            "status":"measured", "width":f32::from(paint.area.size.width),
            "height":f32::from(paint.area.size.height)
        });
        for (name, issues) in [
            ("overlapping_text", overlaps.into_iter().collect::<Vec<_>>()),
            ("clipped_text", clipped.into_iter().collect()),
            ("tiny_marks", paint.tiny.clone()),
        ] {
            let count = issues.len().min(16);
            report[name] = json!(&issues[..count]);
            if count < issues.len() {
                report["truncated"] = true.into();
            }
        }
        report
    }
}

#[derive(Default)]
struct Plot(Bounds<Pixels>, HashMap<usize, Bounds<Pixels>>);

impl Plot {
    fn at(&self, x: f32, y: f32) -> Position {
        point(
            self.0.left() + self.0.size.width * (x / 100.),
            self.0.top() + self.0.size.height * (y / 100.),
        )
    }

    fn radius(&self, r: f32) -> Pixels {
        self.0.size.width.min(self.0.size.height) * (r / 100.)
    }

    fn hit<'a>(&self, cursor: Position, shapes: &'a [Shape]) -> Option<&'a Shape> {
        if !self.0.contains(&cursor) {
            return None;
        }
        let near = |a: Position, b: Position| {
            let (dx, dy) = (f32::from(b.x - a.x), f32::from(b.y - a.y));
            let (x, y) = (f32::from(cursor.x - a.x), f32::from(cursor.y - a.y));
            let amount = ((x * dx + y * dy) / (dx * dx + dy * dy).max(f32::EPSILON)).clamp(0., 1.);
            (x - dx * amount).hypot(y - dy * amount) <= 5.
        };
        shapes
            .iter()
            .enumerate()
            .rev()
            .find(|(i, s)| {
                (s.tooltip.is_some() || s.filter.is_some())
                    && match s.geometry {
                        Geometry::Rect { x, y, w, h } => {
                            Bounds::from_corners(self.at(x, y), self.at(x + w, y + h))
                                .contains(&cursor)
                        }
                        Geometry::Circle { x, y, r } => {
                            let c = self.at(x, y);
                            f32::from(cursor.x - c.x).hypot(f32::from(cursor.y - c.y))
                                <= f32::from(self.radius(r))
                        }
                        Geometry::Line { x, y, x2, y2 } | Geometry::Axis { x, y, x2, y2, .. } => {
                            near(self.at(x, y), self.at(x2, y2))
                        }
                        Geometry::Path { ref points } => points
                            .windows(2)
                            .any(|p| near(self.at(p[0][0], p[0][1]), self.at(p[1][0], p[1][1]))),
                        Geometry::Text { .. } => {
                            self.1.get(i).is_some_and(|bounds| bounds.contains(&cursor))
                        }
                    }
            })
            .map(|(_, s)| s)
    }

    fn paint(
        &mut self,
        shapes: &[Shape],
        measurements: &Measurements,
        t: Theme,
        window: &mut Window,
        cx: &mut App,
    ) {
        let stroke = |vertices: &[Position], ink: Srgb, window: &mut Window| {
            let mut path = PathBuilder::stroke(px(2.));
            path.add_polygon(vertices, false);
            if let Ok(path) = path.build() {
                window.paint_path(path, gpui::Hsla::from(ink));
            }
        };
        let text = |pos: Position,
                    label: &str,
                    ink: Srgb,
                    tooltip: bool,
                    window: &mut Window,
                    cx: &mut App| {
            let line = window.text_system().shape_line(
                label.to_owned().into(),
                px(layout::chrome(12.)),
                &[TextRun {
                    len: label.len(),
                    font: window.text_style().font(),
                    color: ink.into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            );
            let height = px(layout::chrome(18.));
            let pos = point(
                pos.x
                    .min(self.0.right() - line.width - px(4.))
                    .max(self.0.left() + px(4.)),
                pos.y
                    .min(self.0.bottom() - height - px(3.))
                    .max(self.0.top() + px(3.)),
            );
            if tooltip {
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(pos, size(line.width, height)).dilate(px(3.)),
                        gpui::Hsla::from(t.panel),
                    )
                    .corner_radii(px(4.)),
                );
            }
            let _ = line.paint(pos, height, TextAlign::Left, None, window, cx);
            Bounds::new(pos, size(line.width, height))
        };
        let mut painted = Painted {
            area: self.0,
            ..Default::default()
        };
        self.1.clear();
        for (index, shape) in shapes.iter().enumerate() {
            let ink = shape.tone.map_or(t.accent, |tone| tone.apply(t).accent);
            let tiny = match shape.geometry {
                Geometry::Rect { w, h, .. } => {
                    self.0.size.width * (w / 100.) < px(2.)
                        || self.0.size.height * (h / 100.) < px(2.)
                }
                Geometry::Circle { r, .. } => self.radius(r) < px(1.),
                Geometry::Line { x, y, x2, y2 } | Geometry::Axis { x, y, x2, y2, .. } => {
                    let d = self.at(x, y) - self.at(x2, y2);
                    f32::from(d.x).hypot(f32::from(d.y)) < 2.
                }
                Geometry::Path { ref points } => {
                    let first = self.at(points[0][0], points[0][1]);
                    points.iter().all(|[x, y]| {
                        let d = first - self.at(*x, *y);
                        f32::from(d.x).hypot(f32::from(d.y)) < 2.
                    })
                }
                Geometry::Text { .. } => false,
            };
            if tiny {
                painted.tiny.push(index);
            }
            match shape.geometry {
                Geometry::Rect { x, y, w, h } => window.paint_quad(gpui::fill(
                    Bounds::from_corners(self.at(x, y), self.at(x + w, y + h)),
                    gpui::Hsla::from(ink),
                )),
                Geometry::Circle { x, y, r } => {
                    let radius = self.radius(r);
                    window.paint_quad(
                        gpui::fill(
                            Bounds::new(
                                self.at(x, y) - point(radius, radius),
                                size(radius * 2., radius * 2.),
                            ),
                            gpui::Hsla::from(ink),
                        )
                        .corner_radii(radius),
                    );
                }
                Geometry::Line { x, y, x2, y2 } => {
                    stroke(&[self.at(x, y), self.at(x2, y2)], ink, window)
                }
                Geometry::Path { ref points } => {
                    let vertices: Vec<_> = points.iter().map(|[x, y]| self.at(*x, *y)).collect();
                    stroke(&vertices, ink, window);
                }
                Geometry::Text { x, y, ref label } => {
                    let bounds = text(self.at(x, y), label, ink, false, window, cx);
                    painted.labels.push((index, bounds));
                    if shape.filter.is_some() || shape.tooltip.is_some() {
                        self.1.insert(index, bounds);
                    }
                }
                Geometry::Axis {
                    x,
                    y,
                    x2,
                    y2,
                    start,
                    finish,
                } => {
                    stroke(&[self.at(x, y), self.at(x2, y2)], ink, window);
                    for i in 0..=4 {
                        let p = i as f32 / 4.;
                        let at = self.at(x + (x2 - x) * p, y + (y2 - y) * p);
                        let offset = if x == x2 {
                            point(px(5.), px(0.))
                        } else {
                            point(px(0.), px(5.))
                        };
                        stroke(&[at, at + offset], ink, window);
                        let label = visual::Format::Compact
                            .display(start + (finish - start) * f64::from(p));
                        let bounds = text(at + offset, &label, t.text_muted, false, window, cx);
                        painted.labels.push((index, bounds));
                    }
                }
            }
        }
        *measurements.0.borrow_mut() = Some(painted);
        let cursor = window.mouse_position();
        if let Some(tip) = self.hit(cursor, shapes).and_then(|s| s.tooltip.as_deref()) {
            text(
                cursor + point(px(8.), px(8.)),
                tip,
                t.text,
                true,
                window,
                cx,
            );
        }
    }
}

pub(super) fn choices(card: &Card, data: &db::QueryResult) -> Vec<Category> {
    let mut seen = HashSet::new();
    card.shapes
        .iter()
        .flat_map(|s| s.iter())
        .enumerate()
        .filter_map(|(i, shape)| {
            let (column, row) = shape.filter?;
            let key = Selection {
                dataset: card.dataset,
                column,
                row,
            };
            if !seen.insert(key) {
                return None;
            }
            let name = short(&data.columns[column].name);
            let value = short(data.rows[row].get(column)?);
            Some(Category {
                key,
                second: None,
                label: format!("{} · {name} · {value}", i + 1),
            })
        })
        .collect()
}

pub(super) fn render(
    id: usize,
    card: &Card,
    measurements: Measurements,
    height: f32,
    t: Theme,
    cx: &Context<Workspace>,
) -> impl IntoElement + use<> {
    let shapes = card.shapes.clone().unwrap_or_default();
    let data = shapes.clone();
    let dataset = card.dataset;
    let placed = Rc::new(std::cell::RefCell::new(Plot::default()));
    let bounds = placed.clone();
    div()
        .id(("board-drawing", id))
        .debug_selector(move || format!("board-drawing-{id}"))
        .h(px(height))
        .w_full()
        .overflow_hidden()
        .when(shapes.iter().any(|s| s.tooltip.is_some()), |d| {
            d.on_mouse_move(|_, window, _| window.refresh())
                .on_hover(|_, window, _| window.refresh())
        })
        .on_click(cx.listener(move |w, event: &gpui::ClickEvent, _, cx| {
            // Late events must still target the exact shapes the user saw.
            if w.board()
                .and_then(|s| s.canvas.as_ref())
                .filter(|c| c.program.ready())
                .and_then(|c| c.spec.cards.get(id))
                .and_then(|c| c.shapes.as_ref())
                .is_some_and(|current| Arc::ptr_eq(current, &data))
                && let Some((column, row)) = placed
                    .borrow()
                    .hit(event.position(), &data)
                    .and_then(|s| s.filter)
            {
                w.board_select(
                    Some(Selection {
                        dataset,
                        column,
                        row,
                    }),
                    cx,
                );
            }
        }))
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |area, _, window, cx| {
                    let mut plot = bounds.borrow_mut();
                    plot.0 = area;
                    plot.paint(&shapes, &measurements, t, window, cx);
                },
            )
            .size_full(),
        )
}
