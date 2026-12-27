//! The VM has already bounded array sizes. Only typed, finite geometry and
//! resolved source cells cross into the UI. There are no script callbacks.
use super::*;
use serde::de::DeserializeOwned;

#[derive(Debug, Clone, PartialEq)]
pub(in crate::workspace) struct Shape {
    pub geometry: Geometry,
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
            Self::Rect { x, y, w, h } => inside(x, y) && w > 0. && h > 0. && inside(x + w, y + h),
            Self::Circle { x, y, r } => inside(x, y) && r > 0. && r <= 100.,
            Self::Line { x, y, x2, y2 } => inside(x, y) && inside(x2, y2) && (x, y) != (x2, y2),
            Self::Path { ref points } => {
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

fn decode(mut shape: Json, dataset: usize, inputs: &[script::Input]) -> Result<Shape, String> {
    if let Some(input) = inputs.get(dataset) {
        resolve_columns(&mut shape, &["filter"], &input.data.columns)?;
    }
    let fields = shape.as_object_mut().ok_or("Supply a shape object.")?;
    let tone = take(fields, "tone")?;
    let tooltip = take::<String>(fields, "tooltip")?;
    if tooltip.as_deref().is_some_and(|s| !label_ok(s)) {
        return Err("Use a nonempty single-line tooltip.".into());
    }
    let filter = match (
        take::<usize>(fields, "filter")?,
        take::<String>(fields, "value")?,
    ) {
        (None, None) => None,
        (Some(column), Some(value)) => {
            let input = inputs
                .get(dataset)
                .ok_or("Set a click filter on a source dataset.")?;
            if column >= input.data.columns.len() {
                return Err("Unknown click filter column.".into());
            }
            let row = input
                .rows
                .iter()
                .copied()
                .find(|&r| input.data.rows[r].get(column) == Some(value.as_str()))
                .ok_or("Click filters must match a visible source cell.")?;
            Some((column, row))
        }
        _ => return Err("Supply both filter and value for a clickable shape.".into()),
    };
    let geometry: Geometry = serde_json::from_value(shape).map_err(invalid_layout)?;
    if !geometry.valid() {
        return Err("Use coordinates in 0–100, positive sizes, single-line labels and horizontal or vertical axes.".into());
    }
    Ok(Shape {
        geometry,
        tooltip,
        tone,
        filter,
    })
}

pub(super) fn parse(
    shapes: Json,
    dataset: usize,
    inputs: &[script::Input],
) -> Result<Arc<[Shape]>, String> {
    let Json::Array(items) = shapes else {
        return Err("Supply shapes for a drawing.".into());
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| {
            decode(item, dataset, inputs).map_err(|e| format!("Shape {} · {e}", i + 1))
        })
        .collect()
}
