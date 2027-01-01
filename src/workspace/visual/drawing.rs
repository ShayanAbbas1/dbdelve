//! The VM has already bounded array sizes. Only typed, finite geometry and
//! resolved source cells cross into the UI. There are no script callbacks.
use super::*;
use serde::de::DeserializeOwned;

#[derive(Debug, Clone, PartialEq)]
pub(in crate::workspace) struct Shape {
    pub geometry: Geometry,
    pub fill: bool,
    pub stroke: f32,
    pub stroke_tone: Option<Tone>,
    pub opacity: f32,
    pub tooltip: Option<String>,
    pub tone: Option<Tone>,
    pub filter: Option<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(in crate::workspace) enum Geometry {
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    Circle {
        x: f32,
        y: f32,
        r: f32,
    },
    Line {
        x: f32,
        y: f32,
        x2: f32,
        y2: f32,
    },
    Path {
        points: Vec<[f32; 2]>,
    },
    Polygon {
        points: Vec<[f32; 2]>,
    },
    Diamond {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    Ellipse {
        x: f32,
        y: f32,
        rx: f32,
        ry: f32,
    },
    Arc {
        x: f32,
        y: f32,
        r: f32,
        start: f32,
        finish: f32,
    },
    Sector {
        x: f32,
        y: f32,
        r: f32,
        #[serde(default)]
        inner: f32,
        start: f32,
        finish: f32,
    },
    Text {
        x: f32,
        y: f32,
        label: String,
    },
    Axis {
        x: f32,
        y: f32,
        x2: f32,
        y2: f32,
        start: f64,
        finish: f64,
    },
}

fn label_ok(label: &str) -> bool {
    !label.trim().is_empty() && !label.contains(char::is_control)
}

impl Geometry {
    fn valid(&self) -> bool {
        // Keep coordinates normalized, including sums and radii, before
        // converting to screen pixels. No unbounded path tessellation.
        let inside = |x: f32, y: f32| (0.0..=100.).contains(&x) && (0.0..=100.).contains(&y);
        match *self {
            Self::Rect { x, y, w, h } | Self::Diamond { x, y, w, h } => {
                inside(x, y) && w > 0. && h > 0. && inside(x + w, y + h)
            }
            Self::Circle { x, y, r } => inside(x, y) && r > 0. && r <= 100.,
            Self::Ellipse { x, y, rx, ry } => inside(x, y) && inside(rx, ry) && rx > 0. && ry > 0.,
            Self::Arc {
                x,
                y,
                r,
                start,
                finish,
            }
            | Self::Sector {
                x,
                y,
                r,
                start,
                finish,
                ..
            } => {
                inside(x, y)
                    && r > 0.
                    && r <= 100.
                    && start != finish
                    && (finish - start).abs() <= 360.
                    && !matches!(*self, Self::Sector {inner,..} if !(0.0..r).contains(&inner))
            }
            Self::Line { x, y, x2, y2 } => inside(x, y) && inside(x2, y2) && (x, y) != (x2, y2),
            Self::Path { ref points } | Self::Polygon { ref points } => {
                points.len() >= 2 && points.iter().all(|&[x, y]| inside(x, y))
            }
            Self::Text { x, y, ref label } => inside(x, y) && label_ok(label),
            Self::Axis {
                x,
                y,
                x2,
                y2,
                start,
                finish,
            } => {
                inside(x, y)
                    && inside(x2, y2)
                    && ((x == x2) != (y == y2))
                    && start != finish
                    && (finish - start).is_finite()
            }
        }
    }
}

pub(super) const FULL_TURN: usize = 72;

pub(super) fn arc_steps(start: f32, finish: f32) -> usize {
    ((finish - start).abs() / (360. / FULL_TURN as f32))
        .ceil()
        .clamp(1., FULL_TURN as f32) as usize
}

// The fill tessellator splits edges at crossings. Even a short zigzag
// can create quadratically many pieces on every repaint. Count those on
// the worker, allowing ordinary crossings without a smaller vertex cap.
fn bounded_fill(points: &[[f32; 2]]) -> bool {
    let side = |[x, y]: [f32; 2], [u, v]: [f32; 2], [a, b]: [f32; 2]| {
        f64::from(u - x) * f64::from(b - y) - f64::from(v - y) * f64::from(a - x)
    };
    let n = points.len();
    let mut crossings = 0;
    for i in 0..n {
        let (a, b) = (points[i], points[(i + 1) % n]);
        for j in i + 2..n {
            let (c, d) = (points[j], points[(j + 1) % n]);
            if side(a, b, c) * side(a, b, d) < 0. && side(c, d, a) * side(c, d, b) < 0. {
                crossings += 1;
                if crossings > n {
                    return false;
                }
            }
        }
    }
    true
}

// Sample curves in display space so rings stay circular on wide cards.
// Use the very same edges for paint, hit testing and portable exports.
impl Shape {
    pub fn closed(&self) -> bool {
        self.fill
            || !matches!(
                self.geometry,
                Geometry::Path { .. }
                    | Geometry::Arc { .. }
                    | Geometry::Line { .. }
                    | Geometry::Axis { .. }
            )
    }

    // A full sector uses a bridge between its contours for the even–odd
    // fill. That bridge isn't part of the outline or its pointer target.
    pub fn outlines<'a, T>(&self, vertices: &'a [T]) -> impl Iterator<Item = &'a [T]> + use<'a, T> {
        let (outer, inner) = match self.geometry {
            Geometry::Sector {
                start,
                finish,
                inner,
                ..
            } if (finish - start).abs() == 360. => {
                let outer = &vertices[..FULL_TURN];
                let inner = (inner > 0.).then(|| &vertices[FULL_TURN + 1..vertices.len() - 1]);
                (outer, inner)
            }
            _ => (vertices, None),
        };
        std::iter::once(outer).chain(inner)
    }

    pub fn vertices(&self, width: f32, height: f32) -> Vec<[f32; 2]> {
        let at = |x: f32, y: f32| [x * width / 100., y * height / 100.];
        match self.geometry {
            Geometry::Path { ref points } | Geometry::Polygon { ref points } => {
                points.iter().map(|&[x, y]| at(x, y)).collect()
            }
            Geometry::Diamond { x, y, w, h } => vec![
                at(x + w / 2., y),
                at(x + w, y + h / 2.),
                at(x + w / 2., y + h),
                at(x, y + h / 2.),
            ],
            Geometry::Ellipse { x, y, rx, ry } => (0..FULL_TURN)
                .map(|i| {
                    let (sin, cos) =
                        (i as f32 * std::f32::consts::TAU / FULL_TURN as f32).sin_cos();
                    at(x + rx * cos, y + ry * sin)
                })
                .collect(),
            Geometry::Arc {
                x,
                y,
                r,
                start,
                finish,
            }
            | Geometry::Sector {
                x,
                y,
                r,
                start,
                finish,
                ..
            } => {
                let [cx, cy] = at(x, y);
                let steps = arc_steps(start, finish);
                let edge = |i: usize, radius: f32| {
                    let i = if i == steps && (finish - start).abs() == 360. {
                        0
                    } else {
                        i
                    };
                    let angle =
                        start.rem_euclid(360.) + (finish - start) * (i as f32 / steps as f32);
                    let (sin, cos) = angle.to_radians().sin_cos();
                    let length = radius * width.min(height) / 100.;
                    [cx + length * cos, cy + length * sin]
                };
                let mut vertices: Vec<_> = (0..=steps).map(|i| edge(i, r)).collect();
                if let Geometry::Sector { inner, .. } = self.geometry {
                    if inner == 0. {
                        vertices.push([cx, cy]);
                    } else {
                        vertices.extend((0..=steps).rev().map(|i| edge(i, inner)));
                    }
                }
                vertices
            }
            _ => unreachable!("Only curves and polygonal shapes need a contour"),
        }
    }
}

fn take<T: DeserializeOwned>(
    fields: &mut Map<String, Json>,
    key: &str,
) -> Result<Option<T>, String> {
    fields
        .remove(key)
        .map(serde_json::from_value)
        .transpose()
        .map_err(invalid_layout)
}

struct Parsed {
    shape: Shape,
    click: Option<(usize, String)>,
}
fn decode(mut shape: Json, dataset: usize, inputs: &[script::Input]) -> Result<Parsed, String> {
    if let Some(input) = inputs.get(dataset) {
        resolve_columns(&mut shape, &["filter"], &input.data.columns)?;
    }
    let fields = shape
        .as_object_mut()
        .ok_or(crate::i18n::t("visual.drawing.supply_a_shape_object"))?;
    let tone = take(fields, "tone")?;
    let fill = take::<bool>(fields, "fill")?;
    let stroke = take::<f32>(fields, "stroke")?;
    let stroke_tone = take(fields, "stroke_tone")?;
    let opacity = take::<f32>(fields, "opacity")?.unwrap_or(1.);
    let tooltip = take::<String>(fields, "tooltip")?;
    if tooltip.as_deref().is_some_and(|s| !label_ok(s)) {
        return Err(crate::i18n::t("visual.drawing.use_a_nonempty_single_line_tooltip").into());
    }
    let filter = match (
        take::<usize>(fields, "filter")?,
        take::<String>(fields, "value")?,
    ) {
        (None, None) => None,
        (Some(column), Some(value)) => {
            let input = inputs.get(dataset).ok_or(crate::i18n::t(
                "visual.drawing.set_a_click_filter_on_a_source",
            ))?;
            if column >= input.data.columns.len() {
                return Err(crate::i18n::t("visual.drawing.unknown_click_filter_column").into());
            }
            Some((column, value))
        }
        _ => {
            return Err(crate::i18n::t("visual.drawing.supply_both_filter_and_value_for_a").into());
        }
    };
    let geometry: Geometry = serde_json::from_value(shape).map_err(invalid_layout)?;
    if !geometry.valid() {
        return Err(
            crate::i18n::t("visual.drawing.use_coordinates_in_0_100_positive_sizes").into(),
        );
    }
    let open = matches!(
        geometry,
        Geometry::Line { .. } | Geometry::Axis { .. } | Geometry::Arc { .. }
    );
    let text = matches!(geometry, Geometry::Text { .. });
    if (open || text) && fill.is_some() || text && (stroke.is_some() || stroke_tone.is_some()) {
        return Err(crate::i18n::t("visual.drawing.use_fill_on_areas_and_stroke_on").into());
    }
    let fill = fill.unwrap_or(!open && !matches!(geometry, Geometry::Path { .. }));
    if let Geometry::Polygon { points } | Geometry::Path { points } = &geometry
        && (fill || matches!(geometry, Geometry::Polygon { .. }))
    {
        if points.len() < 3 {
            return Err(crate::i18n::t("visual.drawing.a_closed_path_needs_at_least_three").into());
        }
        if fill && !bounded_fill(points) {
            return Err(
                crate::i18n::t("visual.drawing.too_many_crossing_edges_to_fill_simplify").into(),
            );
        }
    }
    if !(0.0..=1.).contains(&opacity)
        || opacity == 0.
        || stroke.is_some_and(|n| !(0.0..=24.).contains(&n) || n == 0.)
    {
        return Err(crate::i18n::t("visual.drawing.use_positive_opacity_up_to_1_and").into());
    }
    Ok(Parsed {
        click: filter,
        shape: Shape {
            fill,
            stroke: stroke.unwrap_or(if fill && stroke_tone.is_none() {
                0.
            } else {
                2.
            }),
            stroke_tone,
            opacity,
            geometry,
            tooltip,
            tone,
            filter: None,
        },
    })
}

pub(super) fn parse(
    shapes: Json,
    dataset: usize,
    inputs: &[script::Input],
) -> Result<Arc<[Shape]>, String> {
    let Json::Array(items) = shapes else {
        return Err(crate::i18n::t("visual.drawing.supply_shapes_for_a_drawing").into());
    };
    // Many marks can target the same value. Resolve the requested values
    // together in one pass per column, preserving first-visible-row order.
    // Only the bounded shape list contributes keys to this index.
    use std::collections::HashMap;
    let mut clicks = HashMap::<usize, HashMap<String, Vec<usize>>>::new();
    let mut shapes = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        let Parsed { shape, click } = decode(item, dataset, inputs).map_err(|e| {
            crate::i18n::tf("visual.drawing.shape", &[("i_1", &(i + 1)), ("e", &e)])
        })?;
        if let Some((column, value)) = click {
            clicks
                .entry(column)
                .or_default()
                .entry(value)
                .or_default()
                .push(i);
        }
        shapes.push(shape);
    }
    let mut missing = None;
    for (column, mut wanted) in clicks {
        let input = &inputs[dataset];
        for &row in input.rows.iter() {
            if let Some(value) = input.data.rows[row].get(column)
                && let Some(indices) = wanted.remove(value)
            {
                for i in indices {
                    shapes[i].filter = Some((column, row));
                }
                if wanted.is_empty() {
                    break;
                }
            }
        }
        missing = missing
            .into_iter()
            .chain(wanted.values().map(|v| v[0]))
            .min();
    }
    if let Some(i) = missing {
        return Err(crate::i18n::tf(
            "visual.drawing.shape_click_filters_must_match_a_visible",
            &[("i_1", &(i + 1))],
        ));
    }
    Ok(shapes.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawing_clicks_resolve_duplicates_in_visible_order_and_reject_missing_cells() {
        let input = script::Input {
            data: Arc::new(db::result(
                &["name", "key"],
                &[
                    &[Some("A"), Some("0")],
                    &[Some("A"), Some("1")],
                    &[Some("B"), None],
                ],
            )),
            rows: Arc::from([1, 0, 2]),
        };
        let circle = |name: &str, value: &str| serde_json::json!({"kind":"circle","x":10,"y":10,"r":5,"filter":name,"value":value});
        let shapes = parse(
            Json::Array(vec![
                circle("name", "A"),
                circle("key", "0"),
                circle("name", "A"),
            ]),
            0,
            std::slice::from_ref(&input),
        )
        .unwrap();
        assert_eq!(shapes[0].filter, Some((0, 1)));
        assert_eq!(shapes[1].filter, Some((1, 0)));
        assert_eq!(shapes[2].filter, Some((0, 1)));
        let err = parse(
            Json::Array(vec![
                circle("name", "B"),
                circle("key", "bad"),
                circle("name", "bad"),
            ]),
            0,
            &[input],
        )
        .unwrap_err();
        assert!(err.starts_with("Shape 2"), "{err}");
    }

    #[test]
    fn fill_work_is_bounded_even_for_crossing_edges() {
        let bow = [[0., 0.], [1., 1.], [1., 0.], [0., 1.]];
        assert!(bounded_fill(&bow));
        assert!(!bounded_fill(&bow.repeat(12)));
        let trend: Vec<_> = (0..500).map(|i| [i as f32 / 5., (i % 10) as f32]).collect();
        assert!(bounded_fill(&trend));
    }
}
