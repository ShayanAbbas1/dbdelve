//! A chart is a projection of fetched cells. Even an agent-supplied spec
//! cannot name SQL, a data source, an expression or a piece of executable UI.

use std::{cell::RefCell, path::PathBuf, rc::Rc};

use super::board_data::Owner;
use super::*;
use crate::ui::choice_button;
use gpui_component::chart::{AreaChart, BarChart, LineChart};
use serde::{Deserialize, Serialize};

pub(super) mod points;

// Keep pins compatible with the on-disk point limit even for larger samples.
pub(super) const LIMIT: usize = 256;
// Pinned charts share one sidebar and are loaded together.
const MAX_CARDS: usize = 24;
// Group on exact values, avoiding large keys in every bucket of a snapshot.
const MAX_KEY_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    #[default]
    Bar,
    Line,
    Area,
    Scatter,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    kind: Kind,
    #[serde(default)]
    tone: visual::Tone,
    x: usize,
    // None counts rows by category, including non-numeric data.
    y: Option<usize>,
}

impl Spec {
    pub(super) fn valid(self, columns: usize) -> bool {
        self.x < columns
            && (self.kind != Kind::Scatter || self.y.is_some())
            && self.y.is_none_or(|i| i < columns && i != self.x)
    }

    fn with_axis(self, horizontal: bool, column: usize) -> Self {
        // With exactly two numeric columns, users must be able to swap them
        // without ever entering an invalid intermediary state.
        if self.kind == Kind::Scatter
            && let Some(y) = self.y
            && column == if horizontal { y } else { self.x }
        {
            Self {
                x: y,
                y: Some(self.x),
                ..self
            }
        } else if horizontal {
            Self {
                x: column,
                y: self.y.filter(|&y| y != column),
                ..self
            }
        } else {
            Self {
                y: Some(column),
                ..self
            }
        }
    }

    fn with_kind(self, kind: Kind, result: &db::QueryResult) -> Self {
        let mut next = Self { kind, ..self };
        if kind == Kind::Scatter && self.kind != kind {
            // Scan on click, never on a pointer redraw. Preserve numeric
            // choices, replacing a categorical axis or row count where possible.
            let numeric = |i| {
                result
                    .rows
                    .iter()
                    .take(32)
                    .any(|r| number(r.get(i)).is_some())
            };
            let columns = 0..result.columns.len();
            if !numeric(self.x) {
                next.x = columns
                    .clone()
                    .find(|&i| Some(i) != self.y && numeric(i))
                    .unwrap_or(self.x);
            }
            if self.y.is_none_or(|i| !numeric(i)) {
                next.y = columns
                    .clone()
                    .find(|&i| i != next.x && numeric(i))
                    .or_else(|| (0..result.columns.len()).find(|&i| i != next.x));
            }
        }
        next
    }

    fn suggest(result: &db::QueryResult) -> Self {
        let (x, mut y, _) = suggested_columns(result);
        // Showing hundreds of individually numbered bars for a handful
        // of repeated categories obscures the distribution.
        let rows = &result.rows[..result.rows.len().min(LIMIT)];
        if y.is_some() && rows.len() > 32 {
            let keys = rows.iter().map(|row| row.get(x));
            if keys.clone().flatten().all(|k| k.len() <= MAX_KEY_BYTES)
                && keys.collect::<HashSet<_>>().len() <= 16
            {
                y = None;
            }
        }
        Self {
            kind: Kind::Bar,
            tone: Default::default(),
            x,
            y,
        }
    }
}

// The chart and starter board share dimensions and measures. Identifier
// columns can label rows, but summing them seldom makes sense.
pub(super) fn suggested_columns(result: &db::QueryResult) -> (usize, Option<usize>, Option<usize>) {
    let numeric = |i| {
        let mut values = result
            .rows
            .iter()
            .take(32)
            .filter_map(|r| r.get(i))
            .peekable();
        values.peek().is_some() && values.all(|v| number(Some(v)).is_some())
    };
    let identifier = |i: usize| {
        result.columns[i]
            .name
            .rsplit('_')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("id"))
    };
    let columns = 0..result.columns.len();
    let x = columns
        .clone()
        .find(|&i| !numeric(i))
        .or_else(|| columns.clone().find(|&i| identifier(i)))
        .unwrap_or(0);
    let mut measures = columns.filter(|&i| i != x && !identifier(i) && numeric(i));
    (x, measures.next(), measures.next())
}

pub(super) fn operand(value: Option<&str>) -> Option<f64> {
    let value = value?;
    if value.len() > 128 {
        return None;
    }
    amount(value)
}

// Callers cap the input before parsing. A comma by itself could be a
// decimal separator. Require both separators and validate every group.
pub(super) fn amount(value: &str) -> Option<f64> {
    let text = value.trim();
    if let Some(n) = finite_decimal(text) {
        return Some(n);
    }
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let percent = unsigned.ends_with('%');
    let body = if percent {
        unsigned.strip_suffix('%')?
    } else {
        unsigned.strip_prefix(['$', '£', '€']).unwrap_or(unsigned)
    };
    let (whole, fraction) = body
        .split_once('.')
        .map_or((body, None), |(a, b)| (a, Some(b)));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if fraction.is_some_and(|s| !digits(s)) {
        return None;
    }
    let mut groups = whole.split(',');
    let first = groups.next()?;
    if !digits(first)
        || (whole.contains(',') && (fraction.is_none() || first.len() > 3))
        || !groups.all(|g| g.len() == 3 && digits(g))
    {
        return None;
    }
    let mut n = finite_decimal(&body.replace(',', ""))?;
    if percent {
        if n != 0. && n / 100. == 0. {
            return None;
        }
        n /= 100.;
    }
    Some(if negative { -n } else { n })
}

fn finite_decimal(value: &str) -> Option<f64> {
    let text = value.trim();
    let value = text.parse::<f64>().ok()?;
    // An underflowed nonzero decimal isn't a measured zero.
    if !value.is_finite()
        || (value == 0.
            && text
                .split(['e', 'E'])
                .next()?
                .bytes()
                .any(|b| matches!(b, b'1'..=b'9')))
    {
        return None;
    }
    Some(value)
}

pub(super) fn number(value: Option<&str>) -> Option<f64> {
    operand(value).filter(|n| plottable(*n))
}

// The plotting library maps a domain to f32 pixels. Leave enough range
// for its span, even for a series that crosses zero.
pub(super) fn plottable(n: f64) -> bool {
    n.is_finite()
        && n.abs() <= f32::MAX as f64 / 4.
        && (n == 0. || n.abs() >= f32::MIN_POSITIVE as f64)
}

#[derive(Default)]
pub(crate) struct Chart {
    choice: Option<((u64, u64), Spec)>,
    // GPUI redraws for every pointer move over the interactive plot. Don't
    // regroup text values or parse the same numbers on every frame.
    projected: RefCell<Option<Projection>>,
}

struct Projection {
    revision: (u64, u64),
    spec: Spec,
    snapshot: Rc<Snapshot>,
}

impl Chart {
    fn projection(&self, grid: &ResultGrid) -> (Spec, Rc<Snapshot>) {
        let revision = grid.fetched_revision();
        let mut cache = self.projected.borrow_mut();
        if let Some(projection) = cache.as_ref().filter(|p| p.revision == revision) {
            return (projection.spec, projection.snapshot.clone());
        }
        let result = grid.result();
        let spec = self
            .choice
            .filter(|(r, s)| *r == revision && s.valid(result.columns.len()))
            .map(|(_, s)| s)
            .unwrap_or_else(|| Spec::suggest(result));
        let snapshot = Rc::new(Snapshot::project(result, spec));
        *cache = Some(Projection {
            revision,
            spec,
            snapshot: snapshot.clone(),
        });
        (spec, snapshot)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub(super) kind: Kind,
    #[serde(default)]
    pub(super) tone: visual::Tone,
    pub(super) title: String,
    pub(super) coverage: String,
    pub(super) points: Vec<(String, f64)>,
    // Date parsing, sorting and numeric X conversion are independent of
    // window size, pointer position and theme. Cache negative results too.
    #[serde(skip)]
    pub(super) series: std::cell::OnceCell<Option<Rc<points::Data>>>,
}

// The conflict check for removing pins compares only persisted fields.
impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.tone == other.tone
            && self.title == other.title
            && self.coverage == other.coverage
            && self.points == other.points
    }
}

pub(super) fn short(text: &str) -> String {
    // Short labels keep axes and table cells readable. Selections use raw values.
    if text.len() <= 20 && !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic()) {
        return text.to_owned();
    }
    let mut label = text.chars().take(20).collect::<String>();
    if label.len() < text.len() {
        label.push('…');
    }
    let display = one_line(&label);
    if display.is_empty() {
        "(blank)".into()
    } else {
        display
    }
}

pub(super) fn grouped(value: f64, places: usize) -> String {
    let text = format!("{:.*}", places, value.abs());
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let fraction = fraction.trim_end_matches('0');
    let mut label = ui::group_digits(whole);
    if !fraction.is_empty() {
        label.push('.');
        label.push_str(fraction);
    }
    if value < 0. && label != "0" {
        label.insert(0, '-');
    }
    label
}

fn tooltip_number(value: f64) -> gpui::SharedString {
    if value != 0. && !(0.000001..1e12).contains(&value.abs()) {
        return format!("{value:e}").into();
    }
    let places = value
        .to_string()
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len());
    grouped(value, places).into()
}

#[derive(Clone, Copy, Debug)]
struct Axis {
    low: f64,
    high: f64,
    ticks: usize,
}

impl Axis {
    fn for_points(data: &[(String, f64)], kind: Kind) -> Self {
        Self::for_values(data.iter().map(|(_, v)| *v), kind)
    }

    fn for_values(values: impl Iterator<Item = f64>, kind: Kind) -> Self {
        let (low, high, whole) = values.fold((0.0_f64, 0.0_f64, true), |(a, b, whole), v| {
            (a.min(v), b.max(v), whole && v.fract() == 0.)
        });
        let span = high - low;
        if span == 0. {
            return Self {
                low: 0.,
                high: 1.,
                ticks: 2,
            };
        }
        if kind == Kind::Bar {
            // BarChart fits its own domain. Keep the ticks on actual data
            // coordinates, preferring intervals that divide an integer span.
            // The renderer multiplies the span by the tick index in
            // f32 before dividing. Keep that intermediate finite.
            let intervals = if span > f32::MAX as f64 / 6. {
                2.
            } else if whole {
                [4., 5., 3., 6., 2.]
                    .into_iter()
                    .find(|n| span % n == 0.)
                    .unwrap_or(if span < 5. { 1. } else { 4. })
            } else {
                4.
            };
            return Self {
                low,
                high,
                ticks: intervals as usize + 1,
            };
        }
        let ideal = span / 4.;
        let unit = 10f64.powf(ideal.log10().floor());
        let mut step = [1., 1.5, 2., 2.5, 5., 10.]
            .into_iter()
            .map(|n| n * unit)
            .find(|n| *n >= ideal)
            .unwrap_or(10. * unit);
        if whole {
            step = step.ceil();
        }
        let start = (low / step).floor();
        let end = (high / step).ceil();
        Self {
            low: start * step,
            high: end * step,
            ticks: (end - start) as usize + 1,
        }
    }

    fn label(self, value: f64) -> String {
        let spacing = (self.high - self.low) / (self.ticks - 1) as f64;
        // GPUI returns tick values in f32 pixels. Recover the tick from
        // its position, so 123,456,789 does not become 123,456,792.
        let tick = ((value - self.low) / spacing).round();
        let value = self.low + tick * spacing;
        if value.abs() < spacing * 1e-5 {
            return "0".into();
        }
        if !(0.0001..1e10).contains(&value.abs()) {
            return format!("{value:.2e}");
        }
        let places = (1. - spacing.log10().floor()).clamp(0., 6.) as usize;
        grouped(value, places)
    }
}

impl Snapshot {
    pub(super) fn project(result: &db::QueryResult, spec: Spec) -> Self {
        // Limit storage to plotted points, not the position of the last
        // usable measure. Row counts keep scanning for repeated categories.
        let mut inspected = 0;
        let mut dated = spec.kind == Kind::Line;
        let mut points = Vec::<(String, f64)>::new();
        let mut groups = HashMap::<_, usize>::new();
        let mut used = 0;
        let mut oversized = 0;
        let mut omitted = 0;
        for row in result.rows.iter().take(board_data::LIMIT) {
            if spec.y.is_some() && points.len() == LIMIT {
                break;
            }
            inspected += 1;
            let key = row.get(spec.x);
            let value = match spec.y {
                Some(y) => {
                    let Some(value) = number(row.get(y)) else {
                        continue;
                    };
                    value
                }
                None => {
                    if key.is_some_and(|s| s.len() > MAX_KEY_BYTES) {
                        oversized += 1;
                        continue;
                    }
                    if let Some(&slot) = groups.get(&key) {
                        points[slot].1 += 1.;
                        used += 1;
                        continue;
                    }
                    if points.len() == LIMIT {
                        omitted += 1;
                        continue;
                    }
                    groups.insert(key, points.len());
                    1.
                }
            };
            if spec.kind == Kind::Scatter {
                if let Some(x) = number(key) {
                    // The numeric axis must retain its full precision, including
                    // duplicate values, through the snapshot's text labels.
                    points.push((x.to_string(), value));
                    used += 1;
                }
                continue;
            }
            dated = dated && key.and_then(points::date).is_some();
            let label = match key {
                None => "NULL".into(),
                Some("") => "(empty)".into(),
                Some(text) => short(text),
            };
            points.push((label, value));
            used += 1;
        }
        // Only categorical axes need unique display labels. Decide after
        // filtering so a skipped measure can't spoil a calendar time axis.
        if !dated && spec.kind != Kind::Scatter {
            let mut labels = HashSet::with_capacity(points.len());
            let mut suffixes = HashMap::new();
            for (label, _) in &mut points {
                if labels.insert(label.clone()) {
                    continue;
                }
                let suffix = suffixes.entry(label.clone()).or_insert(1);
                loop {
                    *suffix += 1;
                    let next = format!("{label} · {suffix}");
                    if labels.insert(next.clone()) {
                        *label = next;
                        break;
                    }
                }
            }
        }
        let [x, y] = axis_names(result, spec);
        let title = crate::i18n::tf("result_chart.by", &[("y", &y), ("x", &x)]);
        let total = result.rows.len();
        let mut coverage = row_readout(used, inspected);
        if total > inspected {
            coverage.push_str(&crate::i18n::tf(
                "result_chart.first_of_fetched",
                &[
                    ("value1", &(group_thousands(inspected as u64))),
                    ("value2", &(group_thousands(total as u64))),
                ],
            ));
        }
        if omitted > 0 {
            coverage.push_str(&crate::i18n::tf(
                "result_chart.first_categories_skipped",
                &[("LIMIT", &LIMIT), ("omitted", &omitted)],
            ));
        }
        if oversized > 0 {
            coverage.push_str(&crate::i18n::tf(
                "result_chart.oversized_labels_skipped",
                &[("oversized", &oversized)],
            ));
        }
        if result.capped_from.is_some() || result.stopped.is_some() {
            coverage.push_str(crate::i18n::t("result_chart.partial_result"));
        }
        Self {
            kind: spec.kind,
            tone: spec.tone,
            title,
            coverage,
            points,
            series: Default::default(),
        }
    }

    pub(super) fn plot(&self, id: usize, t: Theme) -> AnyElement {
        self.plot_in(id, self.tone.apply(t))
    }

    fn prepared_series(&self) -> Option<&Rc<points::Data>> {
        self.series
            .get_or_init(|| {
                if self.kind == Kind::Scatter {
                    let numeric = self
                        .points
                        .iter()
                        .filter_map(|(x, y)| Some((number(Some(x))?, *y)));
                    return Some(Rc::new(points::Data::scatter(numeric)));
                }
                // Keep dense categories and marks off the per-frame allocation path.
                let dense = self.points.len() > board_data::LIMIT
                    && matches!(self.kind, Kind::Line | Kind::Area);
                let dates = self.kind == Kind::Line
                    && self
                        .points
                        .first()
                        .is_some_and(|(label, _)| matches!(label.len(), 7 | 10));
                if !dense && !dates {
                    return None;
                }
                let mut series = points::Data {
                    bands: self.points.iter().map(|(label, _)| label.clone()).collect(),
                    marks: self
                        .points
                        .iter()
                        .enumerate()
                        .map(|(i, (_, y))| points::Mark {
                            x: i as f64,
                            y: *y,
                            group: 0,
                        })
                        .collect(),
                    ..Default::default()
                };
                ((dates && series.use_time_axis()) || dense).then(|| Rc::new(series))
            })
            .as_ref()
    }

    pub(super) fn plot_in(&self, id: usize, t: Theme) -> AnyElement {
        if self.points.is_empty() {
            return div()
                .child(if self.kind == Kind::Scatter {
                    crate::i18n::t("result_chart.no_numeric_pairs_to_plot_choose_two")
                } else {
                    crate::i18n::t("result_chart.no_rows_to_plot_choose_another_column")
                })
                .into_any_element();
        }
        if let Some(series) = self.prepared_series() {
            let plot = series.series_plot(id, t, None, self.kind == Kind::Area);
            return if self.kind == Kind::Scatter {
                div()
                    .size_full()
                    .pt(px(layout::SPACE_SM))
                    .child(plot)
                    .into_any_element()
            } else {
                plot
            };
        }
        let color = gpui::Hsla::from(t.accent);
        // The chart reads the x scale in layout, paint and hover. Avoid
        // allocating a fresh String for each label on every pass.
        let data = self
            .points
            .iter()
            .map(|(label, value)| (gpui::SharedString::from(label), *value))
            .collect::<Vec<_>>();
        let ticks = if data.iter().any(|(x, _)| x.chars().count() > 10) {
            2
        } else if id == 0 {
            8
        } else {
            4
        };
        let main = id == 0;
        let plot_id = ("result-plot", id);
        // A filter can leave one category. An area with no segment would
        // vanish, so give that point the same marker as the line chart.
        let kind = if self.kind == Kind::Area && data.len() == 1 {
            Kind::Line
        } else {
            self.kind
        };
        let axis = Axis::for_points(&self.points, kind);
        let show_values =
            main && data.len() <= 8 && data.iter().all(|(_, v)| v.fract() == 0. && v.abs() < 1e6);
        let plot = match kind {
            Kind::Scatter => unreachable!("scatter points use the numeric series renderer"),
            Kind::Bar => {
                let bars = BarChart::new(data)
                    .id(plot_id)
                    .appear(false)
                    .band(|p| p.0.clone())
                    .value(|p| p.1)
                    .value_axis(self.points.iter().any(|p| p.1 != 0.))
                    .band_tick_count(ticks)
                    .value_tick_count(axis.ticks)
                    .value_tick_format(move |v| axis.label(v))
                    .max_band_width(px(62.))
                    .corner_radii(px(4.))
                    .tooltip_value(|p, _| tooltip_number(p.1))
                    .fill_gradient(move |_, _, _| {
                        [
                            gpui::linear_color_stop(color.opacity(0.65), 0.),
                            gpui::linear_color_stop(color, 1.),
                        ]
                    });
                if show_values {
                    bars.label(|p| grouped(p.1, 0)).into_any_element()
                } else {
                    bars.into_any_element()
                }
            }
            Kind::Line => LineChart::new(data)
                .id(plot_id)
                .appear(false)
                .x(|p| p.0.clone())
                .y(|p| p.1)
                .linear()
                // Keep every observation and its hover target. On long
                // dashboard series, overlapping dots obscure the line.
                .when(self.points.len() <= LIMIT, LineChart::dot)
                .tooltip_value(|p, _| tooltip_number(p.1))
                .y_axis(true)
                .x_tick_count(ticks)
                .y_domain(axis.low, axis.high)
                .y_padding(0., 0.)
                .y_tick_count(axis.ticks)
                .y_tick_format(move |v| axis.label(v))
                .stroke(color)
                .into_any_element(),
            Kind::Area => AreaChart::new(data)
                .id(plot_id)
                .appear(false)
                .x(|p| p.0.clone())
                .y(|p| p.1)
                .linear()
                .y_axis(true)
                .x_tick_count(ticks)
                .y_domain(axis.low, axis.high)
                .y_padding(0., 0.)
                .y_tick_count(axis.ticks)
                .y_tick_format(move |v| axis.label(v))
                .stroke(color)
                .tooltip_value(|p, _, _| tooltip_number(p.1))
                .fill(gpui::linear_gradient(
                    180.,
                    gpui::linear_color_stop(color.opacity(0.36), 0.),
                    gpui::linear_color_stop(color.opacity(0.035), 1.),
                ))
                .into_any_element(),
        };
        div()
            .size_full()
            .pt(px(layout::SPACE_SM))
            .child(plot)
            .into_any_element()
    }
}

fn axis_names(result: &db::QueryResult, spec: Spec) -> [String; 2] {
    let name = |i: usize| short(&result.columns[i].name);
    let mut x = name(spec.x);
    let mut y = spec
        .y
        .map(name)
        .unwrap_or_else(|| crate::i18n::t("boards.row_count").into());
    if x == y {
        x = format!("{} · {x}", spec.x + 1);
        if let Some(i) = spec.y {
            y = format!("{} · {y}", i + 1);
        }
    }
    [x, y]
}

impl Workspace {
    pub(super) fn choose_chart(
        &mut self,
        revision: (u64, u64),
        spec: Spec,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.profile_mut().map(|p| &mut p.session) else {
            return;
        };
        let Some(results) = session.active_results() else {
            return;
        };
        let grid = results.read(cx).delegate();
        if grid.fetched_revision() != revision || !spec.valid(grid.columns().len()) {
            return;
        }
        if let Some(views) = session.result_views_mut(session.active) {
            let chart = views.chart.get_or_insert_default();
            chart.choice = Some((revision, spec));
            chart.projected.take();
            cx.notify();
        }
    }
}

pub(crate) fn render_chart(
    session: &Session,
    grid: &ResultGrid,
    t: Theme,
    cx: &Context<Workspace>,
) -> AnyElement {
    let result = grid.result();
    if result.columns.is_empty() {
        return div()
            .child(crate::i18n::t("result_chart.this_result_has_no_columns"))
            .into_any_element();
    }
    let revision = grid.fetched_revision();
    let (spec, snapshot) = session
        .result_views()
        .and_then(|v| v.chart.as_deref())
        .unwrap_or(&Chart::default())
        .projection(grid);
    let mut kinds = ui::segmented(t);
    for (kind, label, id) in [
        (Kind::Bar, crate::i18n::t("result_chart.bar"), "chart-bar"),
        (
            Kind::Line,
            crate::i18n::t("import_dialog.line"),
            "chart-line",
        ),
        (
            Kind::Area,
            crate::i18n::t("result_chart.area"),
            "chart-area",
        ),
        (
            Kind::Scatter,
            crate::i18n::t("result_chart.scatter"),
            "chart-scatter",
        ),
    ] {
        let source = grid.shared_result();
        kinds = kinds.child(
            segmented_choice(
                id,
                label,
                spec.kind == kind,
                kind != Kind::Scatter || result.columns.len() >= 2,
                t,
            )
            .debug_selector(move || id.into())
            .on_click(cx.listener(move |w, _, _, cx| {
                w.choose_chart(revision, spec.with_kind(kind, &source), cx)
            })),
        );
    }
    let mut controls = div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .flex_wrap()
        .child(kinds);
    let [x, y] = axis_names(result, spec);
    for (axis, header) in [("X", x), ("Y", y)] {
        let workspace = cx.weak_entity();
        let source = grid.shared_result();
        controls = controls.child(
            choice_button(axis, format!("{axis}  ·  {header}  ▾"), false, t, cx).dropdown_menu(
                move |mut menu, _, _| {
                    menu = menu.scrollable(true);
                    let item = |label: String, choice: Spec| {
                        let workspace = workspace.clone();
                        PopupMenuItem::new(label)
                            .checked(choice == spec)
                            .disabled(!choice.valid(source.columns.len()))
                            .on_click(move |_, _, cx| {
                                _ = workspace
                                    .update(cx, |w, cx| w.choose_chart(revision, choice, cx));
                            })
                    };
                    if axis == "Y" && spec.kind != Kind::Scatter {
                        menu = menu.item(item(
                            crate::i18n::t("boards.row_count").into(),
                            Spec { y: None, ..spec },
                        ));
                    }
                    for (i, col) in source.columns.iter().enumerate() {
                        let choice = spec.with_axis(axis == "X", i);
                        menu = menu.item(item(format!("{} · {}", i + 1, short(&col.name)), choice));
                    }
                    menu
                },
            ),
        );
    }
    let plot = snapshot.plot(0, t);
    let range = snapshot
        .points
        .iter()
        .map(|p| p.1)
        .fold(None, |range: Option<(f64, f64)>, value| {
            Some(range.map_or((value, value), |(lo, hi)| (lo.min(value), hi.max(value))))
        })
        .filter(|(lo, hi)| lo < hi)
        .map(|(lo, hi)| {
            crate::i18n::tf(
                "result_chart.min_max",
                &[
                    ("tooltip_number_lo", &(tooltip_number(lo))),
                    ("tooltip_number_hi", &(tooltip_number(hi))),
                ],
            )
        })
        .filter(|label| label.len() <= 38);
    let title = snapshot.title.clone();
    let coverage = snapshot.coverage.clone();
    controls = controls
        .child(div().flex_1())
        .child(
            ui::icon_label_button(
                "new-board",
                icon::PLUS,
                crate::i18n::t("result_chart.new_board"),
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .debug_selector(|| "new-board".into())
            .tooltip(crate::i18n::t(
                "result_chart.build_a_dashboard_from_these_rows_edit",
            ))
            .on_click(cx.listener(move |w, _, window, cx| {
                if w.profile()
                    .and_then(|p| p.session.active_results())
                    .is_some_and(|g| g.read(cx).delegate().fetched_revision() == revision)
                {
                    w.open_board(String::new(), window, cx);
                }
            })),
        )
        .child(
            ui::icon_label_button(
                "pin-chart",
                icon::PIN,
                crate::i18n::t("forms.save_snapshot"),
                Tone::Primary,
                Control::Compact,
                t,
            )
            .debug_selector(|| "pin-chart".into())
            .disabled(snapshot.points.is_empty())
            .tooltip(crate::i18n::t(
                "result_chart.save_plotted_labels_and_values_locally_on",
            ))
            .on_click(cx.listener(move |w, _, window, cx| {
                if w.profile()
                    .and_then(|p| p.session.active_results())
                    .is_some_and(|g| g.read(cx).delegate().fetched_revision() == revision)
                {
                    w.dashboard(Some((*snapshot).clone()), window, cx);
                }
            })),
        );
    div()
        .size_full()
        .flex()
        .flex_col()
        .p(px(layout::SPACE_MD))
        .gap(px(layout::SPACE_MD))
        .overflow_hidden()
        .child(controls)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .child(
                    div()
                        .flex_grow(1.)
                        .flex_basis(px(160.))
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(layout::chrome(layout::TEXT_LG)))
                        .child(title),
                )
                .children(range.map(|range| {
                    div()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text)
                        .child(range)
                }))
                .child(
                    div()
                        .min_w_0()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(coverage),
                ),
        )
        .child(div().flex_1().min_h_0().child(plot))
        .into_any_element()
}

pub(super) struct Dashboard {
    owner: Owner,
    path: PathBuf,
    cards: Vec<Snapshot>,
    entrance: chart_motion::Entrance,
    removing: Option<usize>,
}

impl Dashboard {
    fn load(owner: Owner, path: PathBuf, add: Option<Snapshot>) -> Result<Self, String> {
        // A second window can pin to this same board. Read its latest
        // revision under the same lock we hold through atomic replacement.
        let _lock = add.as_ref().map(|_| owner.lock()).transpose()?;
        let mut cards = read_cards(&path)?;
        if let Some(card) = add {
            if cards.len() >= MAX_CARDS {
                return Err(crate::i18n::tf(
                    "result_chart.this_dashboard_holds_snapshots_remove_one_to",
                    &[("MAX_CARDS", &MAX_CARDS)],
                ));
            }
            cards.insert(0, card);
            save_cards(&path, &cards)?;
        }
        Ok(Self {
            owner,
            path,
            entrance: chart_motion::Entrance::new(cards.len(), true),
            cards,
            removing: None,
        })
    }

    fn remove(&mut self, index: usize) -> Result<(), String> {
        if index >= self.cards.len() {
            return Ok(());
        }
        let _lock = self.owner.lock()?;
        let mut saved = read_cards(&self.path)?;
        if saved != self.cards {
            return Err(crate::i18n::t(
                "result_chart.dashboard_changed_reopen_it_before_removing_a",
            )
            .into());
        }
        saved.remove(index);
        save_cards(&self.path, &saved)?;
        self.cards = saved;
        self.removing = None;
        Ok(())
    }
}

impl Workspace {
    pub(super) fn dashboard(
        &mut self,
        add: Option<Snapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let owner = Owner::new(&profile.id, &profile.config);
        let result = store::dashboard_path(&profile.id, &profile.config)
            .and_then(|path| Dashboard::load(owner, path, add));
        match result {
            Ok(board) => {
                self.close_settings(window, cx);
                self.chat_slide = None;
                if self.chat_open {
                    self.chat_open = false;
                    self.refocus_front();
                }
                self.dashboard = Some(board);
                cx.notify();
            }
            Err(error) => self.note(error, cx),
        }
    }

    pub(super) fn render_dashboard(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let board = self.dashboard.as_ref()?;
        let profile = self.profile()?;
        if board.owner.id != profile.id
            || board.path != store::dashboard_path(&profile.id, &profile.config).ok()?
        {
            return None;
        }
        let t = *theme(cx);
        let mut list = div()
            .id("dashboard-cards")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if board.cards.is_empty() {
            list = list.child(
                div()
                    .p(px(layout::SPACE_LG))
                    .text_color(t.text_muted)
                    .child(crate::i18n::t(
                        "result_chart.open_chart_on_a_table_or_query",
                    )),
            );
        }
        let frame = board.entrance.sample(window, cx);
        for (i, card) in board.cards.iter().enumerate() {
            let removing = board.removing == Some(i);
            let header = div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .font_weight(FontWeight::MEDIUM)
                        .child(card.title.clone()),
                )
                .when(removing, |bar| {
                    bar.child(
                        button(
                            ("confirm-remove-card", i),
                            crate::i18n::t("palette.verb.remove"),
                            Tone::Danger,
                            Control::Compact,
                            t,
                        )
                        .on_click(cx.listener(move |w, _, _, cx| {
                            if let Some(board) = &mut w.dashboard
                                && board.removing == Some(i)
                                && let Err(error) = board.remove(i)
                            {
                                w.note(error, cx);
                            }
                            cx.notify();
                        })),
                    )
                })
                .child(
                    icon_button(
                        ("remove-card", i),
                        if removing { icon::CLOSE } else { icon::DELETE },
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip(if removing {
                        crate::i18n::t("menu.cancel")
                    } else {
                        crate::i18n::t("result_chart.remove_snapshot")
                    })
                    .on_click(cx.listener(move |w, _, _, cx| {
                        if let Some(board) = &mut w.dashboard {
                            board.removing = (!removing).then_some(i);
                            cx.notify();
                        }
                    })),
                );
            let panel = div()
                .debug_selector(move || format!("dashboard-card-{i}"))
                .p(px(layout::SPACE_MD))
                .mb(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_PANEL))
                .border_1()
                .border_color(t.border)
                .bg(t.data_glass())
                .child(header)
                .child(
                    div()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(card.coverage.clone()),
                )
                .child(
                    div()
                        .mt(px(layout::SPACE_MD))
                        .h(px(188.))
                        .child(card.plot(i + 1, t)),
                );
            list = list.child(frame.apply(i, panel));
        }
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .p(px(layout::SPACE_MD))
                .gap(px(layout::SPACE_SM))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(layout::chrome(layout::TEXT_LG)))
                                .font_weight(FontWeight::MEDIUM)
                                .child(crate::i18n::t("chat.answer.dashboard")),
                        )
                        .child(
                            icon_button(
                                "dashboard-close",
                                icon::CLOSE,
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(|| "dashboard-close".into())
                            .tooltip(crate::i18n::t("result_chart.close_dashboard"))
                            .on_click(cx.listener(|w, _, _, cx| {
                                w.dashboard = None;
                                cx.notify();
                            })),
                        ),
                )
                .child(
                    div()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(crate::i18n::tf(
                            "result_chart.local_snapshots_no_auto_refresh",
                            &[("short_profile_name", &(short(&profile.name)))],
                        )),
                )
                .child(
                    ui::icon_label_button(
                        "open-boards",
                        icon::FOLDER,
                        crate::i18n::t("result_chart.interactive_boards"),
                        Tone::Quiet,
                        Control::Standard,
                        t,
                    )
                    .debug_selector(|| "open-boards".into())
                    .on_click(cx.listener(|w, _, window, cx| w.open_board_library(window, cx))),
                )
                .child(list)
                .into_any_element(),
        )
    }
}

fn read_cards(path: &std::path::Path) -> Result<Vec<Snapshot>, String> {
    let invalid = crate::i18n::t("result_chart.could_not_read_this_dashboard_its_file");
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 2 * 1024 * 1024) {
        return Err(invalid.into());
    }
    let Some(data) = store::read_file(path)? else {
        return Ok(vec![]);
    };
    let cards: Vec<Snapshot> = serde_json::from_str(&data).map_err(|_| invalid)?;
    if cards.len() > MAX_CARDS
        || cards.iter().any(|card| {
            card.title.len() > 256
                || card.coverage.len() > 256
                || card.points.is_empty()
                || card.points.len() > LIMIT
                || card.points.iter().any(|(label, value)| {
                    label.len() > 128
                        || !plottable(*value)
                        || (card.kind == Kind::Scatter && number(Some(label)).is_none())
                })
        })
    {
        return Err(invalid.into());
    }
    Ok(cards)
}

fn save_cards(path: &std::path::Path, cards: &[Snapshot]) -> Result<(), String> {
    store::write_file(
        path,
        &serde_json::to_string(cards).map_err(|e| e.to_string())?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::e2e::save_dashboard_profile;

    fn project(rows: &[&[Option<&str>]], y: Option<usize>) -> Snapshot {
        Snapshot::project(
            &db::result(&["department", "orders"], rows),
            Spec {
                kind: Kind::Bar,
                tone: Default::default(),
                x: 0,
                y,
            },
        )
    }

    #[test]
    fn formatted_amounts_need_unambiguous_grouping_and_percent_is_a_fraction() {
        for (s, expected) in [
            ("$1,234.56", 1234.56),
            ("1,234.56", 1234.56),
            ("12%", 0.12),
            ("-$15.50", -15.5),
        ] {
            assert_eq!(operand(Some(s)), Some(expected), "{s}");
        }
        for s in [
            "1,234",
            "1,23",
            "1.234,56",
            "1,23.4",
            "5%%",
            "1,234.5.0",
            "$1e3",
            "1e-400",
            "$NaN",
        ] {
            assert_eq!(operand(Some(s)), None, "{s}");
        }
    }

    #[test]
    fn chart_defaults_count_repeated_categories_instead_of_plotting_identifiers() {
        let columns = ["id", "account_ID", "kind", "amount", "occurred_at"];
        let click = &[
            Some("1"),
            Some("4"),
            Some("click"),
            Some("1.20"),
            Some("2026-01-01"),
        ][..];
        let view = &[
            Some("2"),
            Some("3"),
            Some("view"),
            Some("2.30"),
            Some("2026-01-02"),
        ][..];
        let result = db::result(&columns, &[click, view]);
        assert_eq!(suggested_columns(&result), (2, Some(3), None));
        let chart = Spec::suggest(&result);
        assert_eq!(chart.y, Some(3));
        let result = db::result(&columns, &[click, view].repeat(128));
        let counts = Snapshot::project(&result, Spec::suggest(&result));
        assert_eq!(counts.title, "Row count by kind");
        assert_eq!(
            counts.points,
            [("click".into(), 128.), ("view".into(), 128.)]
        );
        assert_eq!(Snapshot::project(&result, chart).points.len(), LIMIT);
    }

    #[test]
    fn axes_cannot_name_the_same_column_and_identical_headers_keep_their_ordinals() {
        let single = db::result(&["amount"], &[&[Some("2")]]);
        let spec = Spec::suggest(&single);
        assert_eq!(spec.y, None);
        assert!(spec.valid(1));
        assert!(
            !Spec {
                y: Some(spec.x),
                ..spec
            }
            .valid(1)
        );
        let result = db::result(&["amount", "amount"], &[&[Some("1"), Some("2")]]);
        assert_eq!(
            axis_names(&result, Spec::suggest(&result)),
            ["1 · amount", "2 · amount"]
        );
    }

    #[test]
    fn chart_ticks_use_round_steps_and_keep_precise_tooltips() {
        for (kind, max, step, expected) in [
            (Kind::Line, 583., 150., "150"),
            (Kind::Area, 52400., 15000., "15,000"),
            (Kind::Bar, 52400., 13100., "13,100"),
        ] {
            let axis = Axis::for_points(&[("Dec".into(), max)], kind);
            assert_eq!((axis.high - axis.low) / (axis.ticks - 1) as f64, step);
            assert_eq!(axis.label(step + 1e-5), expected);
            assert!(axis.high >= max);
        }
        let large = Axis::for_points(&[("A".into(), 123_456_789.)], Kind::Bar);
        assert_eq!(large.label(f64::from(large.high as f32)), "123,456,789");
        let extremes = Axis::for_points(&[("A".into(), -8e37), ("B".into(), 8e37)], Kind::Bar);
        assert!(((extremes.high - extremes.low) as f32 * (extremes.ticks - 1) as f32).is_finite());
        let axis = Axis::for_points(&[("A".into(), -0.025), ("B".into(), 0.025)], Kind::Line);
        assert!(axis.low <= -0.025 && axis.high >= 0.025);
        assert_eq!(axis.label(-0.015000001), "-0.015");
        assert_eq!(axis.label(-1e-9), "0");
        assert_eq!(tooltip_number(-12345.6789).to_string(), "-12,345.6789");
    }

    #[test]
    fn scatter_keeps_numeric_x_and_semantic_tones_in_snapshots() {
        let result = db::result(
            &["label", "reading", "day"],
            &[
                &[Some("A"), Some("4"), Some("12345678901.23456")],
                &[Some("B"), Some("5"), Some("12345678901.23456")],
                &[Some("C"), Some("6"), Some("NaN")],
            ],
        );
        let base = Spec::suggest(&result);
        let spec = Spec {
            tone: visual::Tone::Warning,
            ..base.with_kind(Kind::Scatter, &result)
        };
        assert_eq!((spec.x, spec.y), (2, Some(1)));
        assert!(!Spec { y: None, ..spec }.valid(3));
        let swapped = spec.with_axis(true, 1);
        assert_eq!((swapped.x, swapped.y), (1, Some(2)));
        assert_eq!(spec.with_axis(false, 2), swapped);
        assert_eq!(swapped.with_axis(false, 1), spec);
        let saved = Snapshot::project(&result, spec);
        assert_eq!(
            saved.points,
            [
                ("12345678901.23456".into(), 4.),
                ("12345678901.23456".into(), 5.)
            ]
        );
        let encoded = serde_json::to_string(&saved).unwrap();
        let cached = saved.prepared_series().unwrap();
        assert_eq!(cached.marks.len(), 2);
        assert!(Rc::ptr_eq(cached, saved.prepared_series().unwrap()));
        assert_eq!(serde_json::to_string(&saved).unwrap(), encoded);
        let restored: Snapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(saved, restored);
        assert_eq!(restored.tone, visual::Tone::Warning);
        assert_ne!(
            restored.tone.apply(Theme::light()).accent,
            restored.tone.apply(Theme::dark()).accent
        );
        assert!(
            serde_json::from_str::<Spec>(r##"{"kind":"line","x":0,"y":1,"tone":"#ff8800"}"##)
                .is_err()
        );
        let legacy: Snapshot = serde_json::from_str(
            r#"{"kind":"bar","title":"t","coverage":"ok","points":[["old",5]]}"#,
        )
        .unwrap();
        assert_eq!(legacy.tone, visual::Tone::Accent);
    }

    #[test]
    fn a_chart_preserves_duplicate_labels_and_skips_invalid_measures() {
        let snapshot = project(
            &[
                &[Some("East"), Some("2")],
                &[Some("West"), Some("-1")],
                &[Some("East"), Some("5")],
                &[None, Some("NaN")],
                &[None, None],
                &[None, Some("Infinity")],
                &[None, Some("1e300")],
                &[None, Some("bad")],
            ],
            Some(1),
        );
        assert_eq!(
            snapshot.points,
            vec![
                ("East".into(), 2.),
                ("West".into(), -1.),
                ("East · 2".into(), 5.)
            ]
        );
        assert_eq!(snapshot.coverage, "3 of 8 rows");
    }

    #[test]
    fn grouped_counts_preserve_nulls_and_distinguish_truncated_labels() {
        let long = "x".repeat(MAX_KEY_BYTES + 1);
        let card = project(
            &[
                &[None, None],
                &[Some("NULL"), None],
                &[None, None],
                &[Some("01234567890123456789a"), None],
                &[Some("01234567890123456789b"), None],
                &[Some(&long), None],
            ],
            None,
        );
        assert_eq!(card.points.len(), 4);
        assert_eq!(card.points[0].1, 2.);
        assert_ne!(card.points[0].0, card.points[1].0);
        assert_ne!(card.points[2].0, card.points[3].0);
        assert!(card.coverage.contains("oversized"));
    }

    #[test]
    fn raw_charts_fill_their_point_budget_after_leading_gaps() {
        let gap = [Some("1"), None];
        let point = [Some("2"), Some("42")];
        let mut rows = vec![gap.as_slice(); LIMIT];
        rows.extend(vec![point.as_slice(); LIMIT + 1]);
        let data = db::result(&["x", "y"], &rows);
        for kind in [Kind::Bar, Kind::Area, Kind::Line, Kind::Scatter] {
            let spec = Spec {
                x: 0,
                y: Some(1),
                kind,
                tone: Default::default(),
            };
            let card = Snapshot::project(&data, spec);
            assert_eq!(card.points.len(), LIMIT);
            assert_eq!(card.points[0], ("2".into(), 42.));
            assert_eq!(card.coverage, "256 of 512 rows · first 512 of 513 fetched");
            let last = if kind == Kind::Scatter {
                "2"
            } else {
                "2 · 256"
            };
            assert_eq!(card.points[LIMIT - 1].0, last);
        }
    }

    #[test]
    fn unused_dates_do_not_force_a_categorical_axis() {
        let data = db::result(
            &["date", "amount"],
            &[
                &[Some("unknown"), None],
                &[Some("2025-05"), Some("1")],
                &[Some("2025-05"), Some("2")],
            ],
        );
        let spec = Spec {
            x: 0,
            y: Some(1),
            kind: Kind::Line,
            tone: Default::default(),
        };
        let card = Snapshot::project(&data, spec);
        assert_eq!(card.points[0].0, card.points[1].0);
        let cached = card.prepared_series().unwrap();
        assert_eq!(cached.marks[0].x, cached.marks[1].x);
        assert!(Rc::ptr_eq(cached, card.prepared_series().unwrap()));
    }

    #[test]
    fn row_counts_continue_after_the_last_displayed_category() {
        let names = (0..=LIMIT)
            .map(|i| format!("region-{i}"))
            .collect::<Vec<_>>();
        let mut rows = names.iter().map(|s| [Some(s.as_str())]).collect::<Vec<_>>();
        rows.push(rows[0]);
        let result = db::result(
            &["region"],
            &rows.iter().map(|r| r.as_slice()).collect::<Vec<_>>(),
        );
        let card = Snapshot::project(&result, Spec::suggest(&result));
        assert_eq!(card.points.len(), LIMIT);
        assert_eq!(card.points[0].1, 2.);
        assert!(card.coverage.contains("257 of 258 rows"));
        assert!(card.coverage.contains("first 256 categories · 1 skipped"));
    }

    #[test]
    fn coverage_distinguishes_the_plot_bound_from_a_partial_fetch() {
        let row = [Some("APAC"), Some("42")];
        let mut result = db::result(
            &["region", "orders"],
            &vec![row.as_slice(); board_data::LIMIT + 1],
        );
        result.capped_from = Some(10000);
        let card = Snapshot::project(&result, Spec::suggest(&result));
        assert_eq!(card.points, [("APAC".into(), board_data::LIMIT as f64)]);
        assert!(card.coverage.contains("first 2,000 of 2,001 fetched"));
        assert!(card.coverage.contains("partial result"));
    }

    #[test]
    fn a_malformed_dashboard_is_never_overwritten() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("test", "sales.sqlite");
            let path = store::query_directory("test").unwrap().join("board.json");
            let card = project(&[&[Some(" "), Some("2")]], Some(1));
            assert_eq!(card.points[0].0, "(blank)");
            for invalid in [
                "[",
                r#"[{"kind":"bar","title":"X","coverage":"Y","points":[["a",1e300]]}]"#,
            ] {
                store::write_file(&path, invalid).unwrap();
                let owner = Owner::new("test", &config);
                assert!(Dashboard::load(owner, path.clone(), Some(card.clone())).is_err());
                assert_eq!(store::read_file(&path).unwrap().as_deref(), Some(invalid));
            }
        })
    }

    #[test]
    fn dashboard_files_follow_the_connection_and_protect_concurrent_changes() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("sales", "first");
            let owner = || Owner::new("sales", &config);
            let path = |name: &str| {
                store::dashboard_path(
                    "sales",
                    &ConnectionConfig::Sqlite {
                        path: name.into(),
                        statement_timeout: 0,
                    },
                )
                .unwrap()
            };
            let first = path("first");
            let second = path("second");
            let card = project(&[&[Some("A"), Some("2")]], Some(1));
            let mut stale = Dashboard::load(owner(), first.clone(), Some(card.clone())).unwrap();
            assert!(read_cards(&second).unwrap().is_empty());
            let mut current = Dashboard::load(owner(), first.clone(), Some(card.clone())).unwrap();
            assert!(stale.remove(0).is_err());
            assert_eq!(read_cards(&first).unwrap().len(), 2);
            current.remove(0).unwrap();
            assert_eq!(read_cards(&first).unwrap(), vec![card]);
            store::delete_queries("sales").unwrap();
            assert!(read_cards(&first).unwrap().is_empty());
        })
    }
}
