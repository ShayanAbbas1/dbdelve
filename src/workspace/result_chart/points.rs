//! Scatter, lines and bars share the plot, axes and hover treatment. Project
//! in f64 before converting to pixels so a tight cluster at a large offset
//! (timestamps, for example) doesn't collapse into one point.

use std::rc::Rc;

use super::tooltip_number;
use crate::theme::{
    Theme,
    color::{Srgb, contrast_ratio},
    layout,
};
use gpui::{
    AnyElement, App, Bounds, ElementId, IntoElement, ParentElement, Pixels, Point, SharedString,
    Styled, TextAlign, Window, div, point, px, size,
};
use gpui_component::plot::{
    AxisLabelSide, AxisText, Curve, Grid, Plot, PlotAxis, PlotElement, TooltipState, axis_gutter,
    label::{measure_text_width, truncate_text_to_width},
    shape::{Area, Line},
    tooltip::{Dot, Tooltip},
};

// Keep the legend readable with a distinct thematic color per series.
pub(in crate::workspace) const SERIES: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::workspace) struct Mark {
    pub x: f64,
    pub y: f64,
    pub group: usize,
}

#[derive(Clone, Debug, Default)]
pub(in crate::workspace) struct Data {
    pub marks: Vec<Mark>,
    // Empty on a numeric scatter plot. Grouped lines use shared categorical
    // positions so missing observations leave a gap instead of shifting a line.
    pub bands: Vec<String>,
    pub groups: Vec<String>,
    pub cadence: Option<Cadence>,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::workspace) enum Cadence {
    Day,
    Month,
}

// Accept canonical calendar dates only. Never guess whether the first
// number is a month or day or reinterpret arbitrary numeric identifiers.
pub(in crate::workspace) fn date(label: &str) -> Option<time::Date> {
    let bytes = label.as_bytes();
    if !matches!(bytes.len(), 7 | 10)
        || bytes[4] != b'-'
        || (bytes.len() == 10 && bytes[7] != b'-')
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7) || c.is_ascii_digit())
    {
        return None;
    }
    let year = label[..4].parse().ok()?;
    let month = label[5..7].parse::<u8>().ok()?.try_into().ok()?;
    let day = label.get(8..).unwrap_or("01").parse().ok()?;
    time::Date::from_calendar_date(year, month, day).ok()
}

// Imported themes may reuse several syntax colors. Pick the most distinct
// remaining ink for each series, starting with the card's semantic accent.
pub(in crate::workspace) fn palette(t: Theme) -> [Srgb; SERIES] {
    let mut colors = [t.accent; SERIES];
    let choices = [
        t.success,
        t.danger,
        t.syntax_number,
        t.syntax_keyword,
        t.syntax_function,
        t.syntax_type,
        t.syntax_string,
        t.syntax_variable,
        t.text_muted,
        t.text,
    ];
    for i in 1..SERIES {
        let distance = |ink: &Srgb| {
            colors[..i]
                .iter()
                .map(|c| ink.distance(*c))
                .fold(f32::INFINITY, f32::min)
        };
        colors[i] = choices
            .iter()
            .filter(|&&ink| contrast_ratio(ink, t.bg) >= 3.)
            .max_by(|a, b| distance(a).total_cmp(&distance(b)))
            .copied()
            .unwrap_or(t.text);
    }
    colors
}

impl Data {
    // Keep only observed dates. Even a gap of several centuries costs
    // one comparison and allocates no intermediate buckets.
    pub(in crate::workspace) fn use_time_axis(&mut self) -> bool {
        if self.bands.is_empty() || self.marks.is_empty() {
            return false;
        }
        // A label with no plottable observation must not turn a date
        // series into categories or change its daily/monthly cadence.
        let Some(dates) = self
            .marks
            .iter()
            .map(|mark| date(&self.bands[mark.x as usize]))
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        self.cadence = Some(if dates.iter().all(|d| d.day() == 1) {
            Cadence::Month
        } else {
            Cadence::Day
        });
        for (mark, date) in self.marks.iter_mut().zip(dates) {
            mark.x = date.to_julian_day() as f64;
        }
        self.marks
            .sort_by(|a, b| a.group.cmp(&b.group).then_with(|| a.x.total_cmp(&b.x)));
        true
    }

    pub(in crate::workspace) fn connects(&self, a: &Mark, b: &Mark) -> bool {
        a.group == b.group
            && (b.x - a.x <= 1.
                || (matches!(self.cadence, Some(Cadence::Month)) && b.x - a.x <= 31.))
    }

    pub(in crate::workspace) fn scatter(pairs: impl Iterator<Item = (f64, f64)>) -> Self {
        Self {
            marks: pairs.map(|(x, y)| Mark { x, y, group: 0 }).collect(),
            ..Default::default()
        }
    }

    // Empty categories still occupy time on a line. A numeric or calendar
    // axis instead takes its coordinates directly from the observations.
    pub(in crate::workspace) fn x_domain(&self) -> Domain {
        if self.cadence.is_some() || self.bands.is_empty() {
            Domain::of(self.marks.iter().map(|p| p.x))
        } else {
            Domain(0., (self.bands.len() - 1) as f64)
        }
    }

    // Raw categorical lines and areas use the same zero-based axis both
    // sides of the dense renderer threshold, including in exported panels.
    pub(in crate::workspace) fn y_domain(&self, bars: Option<&Bars>) -> Domain {
        if let Some(bars) = bars {
            return bars.y;
        }
        let values = self.marks.iter().map(|p| p.y);
        if self.groups.is_empty() && self.cadence.is_none() && !self.bands.is_empty() {
            let axis = super::Axis::for_values(values, super::Kind::Line);
            Domain(axis.low, axis.high)
        } else {
            Domain::of(values)
        }
    }

    // Keep long series and their labels in the projection across pointer redraws.
    pub(in crate::workspace) fn series_plot(
        self: &Rc<Self>,
        id: usize,
        t: Theme,
        bars: Option<Rc<Bars>>,
        filled: bool,
    ) -> AnyElement {
        if self.marks.is_empty() {
            return div()
                .text_color(t.text_muted)
                .child(crate::i18n::t(
                    "result_chart.points.no_numeric_points_to_plot",
                ))
                .into_any_element();
        }
        let y = self.y_domain(bars.as_deref());
        Points {
            id,
            x: self.x_domain(),
            y,
            filled,
            bars,
            data: self.clone(),
            inks: if self.groups.is_empty() {
                [t.accent; SERIES]
            } else {
                palette(t)
            },
            theme: t,
            area: Bounds::default(),
            axis: PlotAxis::new(),
            grid: Grid::new(),
        }
        .into_any_element()
    }
}

#[derive(Clone, Copy)]
pub(in crate::workspace) struct Domain(pub f64, pub f64);

impl Domain {
    pub(in crate::workspace) fn of(values: impl Iterator<Item = f64>) -> Self {
        values.fold(
            Self(f64::INFINITY, f64::NEG_INFINITY),
            |Self(low, high), n| Self(low.min(n), high.max(n)),
        )
    }

    pub(in crate::workspace) fn position(self, n: f64) -> f32 {
        if self.0 == self.1 {
            0.5
        } else {
            ((n - self.0) / (self.1 - self.0)) as f32
        }
    }

    // Categorical ticks must land on real bands. Keep both ends and
    // distribute the intermediate labels across the available width.
    pub(in crate::workspace) fn band_ticks(
        self,
        labels: &[String],
        width: f32,
        font: f32,
    ) -> Vec<f64> {
        if self.1 - self.0 < 1. {
            return vec![self.0];
        }
        // Inspect short lists only. For dense plots reserve room for a
        // truncated label without scanning every band on each hover.
        let chars = if labels.len() <= 32 {
            labels
                .iter()
                .map(|s| s.chars().take(12).count())
                .max()
                .unwrap_or(0)
        } else {
            12
        };
        let spacing = (chars.max(3) as f32 * 0.6 + 1.2) * font;
        let slots = (width / spacing).floor().max(2.) as usize;
        let span = (self.1 - self.0) as usize;
        let intervals = span / span.div_ceil(slots - 1);
        (0..=intervals)
            .map(|i| self.0 + ((i * span + intervals / 2) / intervals) as f64)
            .collect()
    }

    // Label missing months too. Derive only the ticks that can fit,
    // even when there are thousands of years between observations.
    pub(in crate::workspace) fn month_ticks(self, width: f32) -> Vec<f64> {
        let month = |x: f64| {
            let d = time::Date::from_julian_day(x as i32).expect("date domain");
            d.year() * 12 + i32::from(d.month() as u8) - 1
        };
        let start = month(self.0);
        let span = month(self.1) - start;
        if span == 0 {
            return vec![self.0];
        }
        let slots = ((width / 66.) as i32 - 1).clamp(1, 24);
        let step = (span + slots - 1) / slots;
        let mut ticks = vec![self.0];
        let mut offset = step;
        while offset <= span - step {
            let index = start + offset;
            let m = time::Month::try_from((index.rem_euclid(12) + 1) as u8).unwrap();
            let date = time::Date::from_calendar_date(index.div_euclid(12), m, 1).unwrap();
            ticks.push(date.to_julian_day() as f64);
            offset += step;
        }
        ticks.push(self.1);
        ticks
    }

    fn ticks(self) -> Vec<f64> {
        if self.0 == self.1 {
            return vec![self.0];
        }
        let mid = (self.0 + self.1) / 2.;
        if mid > self.0 && mid < self.1 {
            vec![self.0, mid, self.1]
        } else {
            vec![self.0, self.1]
        }
    }
}

// The slot is a stable color index. A lane is its current horizontal
// position after filtering, so hiding a series never leaves a blank lane.
pub(in crate::workspace) struct Bars {
    lanes: [usize; SERIES],
    count: usize,
    starts: Vec<f64>,
    pub(in crate::workspace) y: Domain,
}

impl Bars {
    pub(in crate::workspace) fn new(data: &Data, stacked: bool) -> Self {
        let mut lanes = [0; SERIES];
        let mut count = 0;
        for (i, name) in data.groups.iter().enumerate() {
            if !name.is_empty() {
                lanes[i] = count;
                count += 1;
            }
        }
        // A plain bar plot has no group labels but still occupies one
        // lane. Keep its rectangles centered in their bands in exports.
        if stacked || count == 0 {
            count = 1;
            lanes.fill(0);
        }
        // Signed stacks grow independently above and below the zero line.
        let mut sums = vec![[0.; 2]; data.bands.len()];
        let mut starts = Vec::with_capacity(data.marks.len());
        let mut y = Domain(0., 0.);
        for mark in &data.marks {
            let sum = &mut sums[mark.x as usize][usize::from(mark.y < 0.)];
            let start = if stacked { *sum } else { 0. };
            starts.push(start);
            *sum = start + mark.y;
            y.0 = y.0.min(*sum);
            y.1 = y.1.max(*sum);
        }
        if y.0 == y.1 {
            y.1 = 1.;
        }
        Self {
            lanes,
            count,
            starts,
            y,
        }
    }

    // Painting and hit testing use the same local rectangle. The two
    // endpoints stay in f64 until projected, even for very large stacks.
    pub(in crate::workspace) fn frame(
        &self,
        data: &Data,
        index: usize,
        size: gpui::Size<Pixels>,
    ) -> Bounds<Pixels> {
        let mark = data.marks[index];
        let band = size.width / data.bands.len() as f32;
        let step = (band * 0.8 / self.count as f32).min(px(58.));
        let center = band * (mark.x as f32 + 0.5)
            + step * (self.lanes[mark.group] as f32 + 0.5 - 0.5 * self.count as f32);
        let half = step * if self.count > 1 { 0.45 } else { 0.5 };
        let base = self.starts[index];
        let y = |value| size.height * (1. - self.y.position(value));
        Bounds::from_corners(
            point(center - half, y(base + mark.y.max(0.))),
            point(center + half, y(base + mark.y.min(0.))),
        )
    }
}

// Only simplify the painted path. All observations remain available to
// tooltips, drilling and export. Keep the first, low, high and last in
// input order within each screen column, separately for each continuous run.
fn paint_marks(run: &[Mark], x: Domain, width: f32) -> std::borrow::Cow<'_, [Mark]> {
    if run.len() <= (width.ceil() as usize).saturating_mul(4) {
        return std::borrow::Cow::Borrowed(run);
    }
    let column = |m: &Mark| (width * x.position(m.x)).floor();
    let mut output = Vec::new();
    for band in run.chunk_by(|a, b| column(a) == column(b)) {
        if band.len() <= 4 {
            output.extend_from_slice(band);
            continue;
        }
        let (mut low, mut high) = (0, 0);
        for (i, m) in band.iter().enumerate().skip(1) {
            if m.y < band[low].y {
                low = i
            }
            if m.y > band[high].y {
                high = i
            }
        }
        let mut previous = None;
        for i in [0, low.min(high), low.max(high), band.len() - 1] {
            if previous != Some(i) {
                output.push(band[i]);
                previous = Some(i);
            }
        }
    }
    std::borrow::Cow::Owned(output)
}

struct Points {
    id: usize,
    filled: bool,
    x: Domain,
    y: Domain,
    data: Rc<Data>,
    bars: Option<Rc<Bars>>,
    inks: [Srgb; SERIES],
    theme: Theme,
    area: Bounds<Pixels>,
    axis: PlotAxis,
    grid: Grid,
}

impl Points {
    fn local(&self, mark: &Mark) -> Point<Pixels> {
        point(
            self.area.size.width * self.x.position(mark.x),
            self.area.size.height * (1. - self.y.position(mark.y)),
        )
    }

    fn label(&self, x: f64) -> SharedString {
        if let Some(cadence) = self.data.cadence {
            let date = time::Date::from_julian_day(x as i32).expect("tick in date domain");
            match cadence {
                Cadence::Day => date.to_string().into(),
                Cadence::Month => format!("{:04}-{:02}", date.year(), date.month() as u8).into(),
            }
        } else if self.data.bands.is_empty() {
            tooltip_number(x)
        } else {
            self.data.bands[x as usize].clone().into()
        }
    }
}

impl IntoElement for Points {
    type Element = PlotElement<Self>;
    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl Plot for Points {
    fn id(&self) -> Option<ElementId> {
        Some(("data-points", self.id).into())
    }

    fn prepaint(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut App,
    ) -> Vec<AnyElement> {
        let font = px(layout::chrome(layout::TEXT_XS));
        let ink = self.theme.text_muted.into();
        let y = self.y.ticks();
        let max_label = (bounds.size.width.as_f32() / 3.).max(1.);
        let labels = y
            .iter()
            .map(|v| truncate_text_to_width(&tooltip_number(*v), font, max_label, window))
            .collect::<Vec<_>>();
        let gutter = labels
            .iter()
            .map(|s| measure_text_width(s, font, window))
            .fold(0., f32::max)
            + 8.;
        let width = (bounds.size.width - px(gutter + 6.)).max(px(0.));
        let height = (bounds.size.height - px(axis_gutter(font) + 14.)).max(px(0.));
        self.area = Bounds::new(
            bounds.origin + point(px(gutter), px(8.)),
            size(width, height),
        );
        let yt = y.iter().map(|v| height * (1. - self.y.position(*v)));
        let bars = self.bars.is_some();
        let categorical = self.data.cadence.is_none() && !self.data.bands.is_empty();
        let x = if categorical {
            self.x
                .band_ticks(&self.data.bands, width.as_f32(), font.as_f32())
        } else if matches!(self.data.cadence, Some(Cadence::Month)) {
            self.x.month_ticks(width.as_f32())
        } else {
            let mut ticks = self.x.ticks();
            if ticks.len() == 3 && width < px(320.) {
                ticks.remove(1);
            } else if self.data.cadence.is_some() && ticks.len() == 3 {
                ticks[1] = ticks[1].round();
                ticks.dedup();
            }
            ticks
        };
        let all_labels = bars && x.len() == self.data.bands.len();
        let slot = (width.as_f32() / x.len() as f32 - 6.).max(1.);
        let xt = x.iter().map(|v| {
            if bars {
                width * ((*v as f32 + 0.5) / self.data.bands.len() as f32)
            } else {
                width * self.x.position(*v)
            }
        });
        self.grid = Grid::new()
            .x(xt.clone())
            .y(yt.clone())
            .stroke(gpui::Hsla::from(self.theme.border));
        self.axis = PlotAxis::new()
            .x(height)
            .x_label(x.iter().zip(xt).map(|(&v, tick)| {
                let align = if x.len() == 1 || all_labels {
                    TextAlign::Center
                } else if v == self.x.0 {
                    TextAlign::Left
                } else if v == self.x.1 {
                    TextAlign::Right
                } else {
                    TextAlign::Center
                };
                AxisText::new(
                    truncate_text_to_width(&self.label(v), font, slot, window),
                    tick,
                    ink,
                )
                .font_size(font)
                .align(align)
            }))
            .y(px(-5.))
            .y_label_side(AxisLabelSide::Start)
            .y_label(labels.into_iter().zip(yt).map(|(s, tick)| {
                AxisText::new(s, tick, ink)
                    .font_size(font)
                    .align(TextAlign::Right)
            }))
            .stroke(gpui::Hsla::from(self.theme.border_strong));
        vec![]
    }

    fn paint(&mut self, _: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        if self.area.size.width < px(1.) || self.area.size.height < px(1.) {
            return;
        }
        self.grid.paint(&self.area, window);
        self.axis.paint(&self.area, window, cx);
        if let Some(bars) = &self.bars {
            let zero = self.area.origin.y + self.area.size.height * (1. - self.y.position(0.));
            window.paint_quad(gpui::fill(
                Bounds::new(
                    point(self.area.origin.x, zero),
                    size(self.area.size.width, px(1.)),
                ),
                gpui::Hsla::from(self.theme.border_strong),
            ));
            for (i, mark) in self.data.marks.iter().enumerate() {
                let mut frame = bars.frame(&self.data, i, self.area.size);
                frame.origin += self.area.origin;
                window.paint_quad(gpui::fill(frame, gpui::Hsla::from(self.inks[mark.group])));
            }
        } else if self.data.bands.is_empty() {
            let r = px(if self.data.marks.len() > super::LIMIT {
                2.
            } else {
                4.
            });
            for mark in &self.data.marks {
                let centre = self.area.origin + self.local(mark);
                let disc = Bounds::new(centre - point(r, r), size(r * 2., r * 2.));
                window.paint_quad(
                    gpui::fill(disc, gpui::Hsla::from(self.inks[mark.group].alpha(0.8)))
                        .corner_radii(r),
                );
            }
        } else {
            for run in self.data.marks.chunk_by(|a, b| self.data.connects(a, b)) {
                let color = gpui::Hsla::from(self.inks[run[0].group]);
                let marks = paint_marks(run, self.x, self.area.size.width.as_f32());
                if self.filled && run.len() > 1 {
                    Area::new()
                        .data(marks.iter().map(|m| self.local(m)))
                        .x(|p| Some(p.x.as_f32()))
                        .y1(|p| Some(p.y.as_f32()))
                        .y0(self.area.size.height.as_f32() * (1. - self.y.position(0.)))
                        .curve(Curve::Linear)
                        .fill(color.opacity(0.18))
                        .stroke(color)
                        .paint(&self.area, window);
                    continue;
                }
                let line = Line::new()
                    .data(marks.iter().map(|m| self.local(m)))
                    .x(|p| Some(p.x.as_f32()))
                    .y(|p| Some(p.y.as_f32()))
                    .curve(Curve::Linear)
                    .stroke(color)
                    .stroke_width(2.);
                // Overlapping markers would turn a dense line into a solid band.
                let spaced =
                    run.len() == 1 || self.area.size.width / self.data.bands.len() as f32 >= px(8.);
                let line = if spaced {
                    line.dot()
                        .dot_size(7.)
                        .dot_fill(color)
                        .dot_stroke(self.theme.bg)
                } else {
                    line
                };
                line.paint(&self.area, window);
            }
        }
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _: &App,
    ) -> Option<TooltipState> {
        let offset = self.area.origin - bounds.origin;
        if let Some(bars) = &self.bars {
            let cursor = position - offset;
            return self
                .data
                .marks
                .iter()
                .enumerate()
                .find_map(|(index, mark)| {
                    let frame = bars.frame(&self.data, index, self.area.size);
                    let hit = if mark.y == 0. {
                        frame.dilate(px(2.))
                    } else {
                        frame
                    };
                    let center = offset + frame.center();
                    hit.contains(&cursor)
                        .then(|| TooltipState::new(index, center, vec![center]))
                });
        }
        let marks = &self.data.marks;
        // A single line has monotone X (index or sorted date). Scatter and
        // grouped series need not be globally ordered. Search the original
        // marks, not the compact path, and preserve the first hit on ties.
        let radius = px(18.);
        let mut candidates = 0..marks.len();
        if self.data.groups.is_empty() && !self.data.bands.is_empty() {
            let x = |m: &Mark| offset.x + self.area.size.width * self.x.position(m.x);
            candidates = marks.partition_point(|m| x(m) < position.x - radius)
                ..marks.partition_point(|m| x(m) <= position.x + radius);
        }
        let (index, dot, distance_squared) = candidates
            .map(|index| {
                let dot = offset + self.local(&marks[index]);
                let diff = dot - position;
                let (x, y) = (diff.x.as_f32(), diff.y.as_f32());
                (index, dot, x * x + y * y)
            })
            .min_by(|a, b| a.2.total_cmp(&b.2))?;
        (distance_squared <= radius.as_f32().powi(2))
            .then(|| TooltipState::new(index, dot, vec![dot]))
    }

    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<AnyElement> {
        let m = self.data.marks.get(state.index)?;
        let ink = self.inks[m.group];
        let name = self.data.groups.get(m.group).map_or("Y", String::as_str);
        let title = if self.data.bands.is_empty() {
            format!("X   {}", tooltip_number(m.x)).into()
        } else {
            self.label(m.x)
        };
        Some(
            Tooltip::new(cursor, bounds.size)
                .gap(px(8.))
                .glide(false)
                .title(title)
                .row(ink, name.to_owned(), tooltip_number(m.y))
                .dots([Dot::new(*state.dots.first()?)
                    .size(9.)
                    .halo(16.)
                    .fill(ink.into())
                    .stroke(self.theme.bg.into())])
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categorical_axis_is_stable_across_the_extended_preview_threshold() {
        let mut data = Data::default();
        for i in 0..=2_000 {
            data.bands.push(i.to_string());
            data.marks.push(Mark {
                x: i as f64,
                y: 100. + (i % 2) as f64,
                group: 0,
            });
            if i >= 1_999 {
                let domain = data.y_domain(None);
                let small = super::super::Axis::for_points(
                    &[("a".into(), 100.), ("b".into(), 101.)],
                    super::super::Kind::Line,
                );
                assert_eq!((domain.0, domain.1), (small.low, small.high));
                assert_eq!(domain.0, 0.);
            }
        }
    }

    #[test]
    fn dense_paths_keep_signed_spikes_in_order_and_never_drop_endpoints() {
        let mut marks = (0..100_000)
            .map(|i| Mark {
                x: i as f64,
                y: 0.,
                group: 0,
            })
            .collect::<Vec<_>>();
        marks[21].y = 900.;
        marks[23].y = -450.;
        marks[99_997].y = 500.;
        let visible = paint_marks(&marks, Domain(0., 99999.), 500.);
        assert!(visible.len() <= 501 * 4);
        assert!(visible.windows(2).all(|pair| pair[0].x < pair[1].x));
        for i in [0, 21, 23, 99997, 99999] {
            assert!(visible.contains(&marks[i]));
        }
        assert_eq!(
            paint_marks(&marks[0..20], Domain(0., 19.), 10.).as_ref(),
            &marks[0..20]
        );
    }

    #[test]
    fn series_inks_stand_apart_on_every_built_in_background() {
        use crate::workspace::visual::Tone::*;
        for base in Theme::built_in() {
            for tone in [Accent, Positive, Warning, Danger] {
                let t = tone.apply(base);
                let colors = palette(t);
                assert_eq!(colors[0], t.accent);
                for (i, &ink) in colors.iter().enumerate() {
                    assert!(contrast_ratio(ink, t.bg) >= 3., "{} {tone:?}", t.name);
                    assert!(
                        colors[..i].iter().all(|&other| ink.distance(other) >= 8.),
                        "{} {tone:?}",
                        t.name
                    );
                }
            }
        }
    }

    #[test]
    fn plain_export_bars_stay_centered_in_narrow_bands() {
        let data = Data {
            bands: (0..24).map(|i| i.to_string()).collect(),
            marks: (0..24)
                .map(|i| Mark {
                    x: i as f64,
                    y: 5.,
                    group: 0,
                })
                .collect(),
            ..Default::default()
        };
        let bars = Bars::new(&data, false);
        for i in 0..24 {
            let frame = bars.frame(&data, i, size(px(240.), px(160.)));
            assert_eq!(frame.center().x, px(10. * i as f32 + 5.));
            assert_eq!(frame.size.width, px(8.));
        }
    }

    #[test]
    fn bar_lanes_are_compact_and_signed_stacks_have_separate_baselines() {
        let data = Data {
            cadence: None,
            bands: vec!["A".into(), "B".into()],
            groups: vec!["".into(), "North".into(), "South".into(), "East".into()],
            marks: vec![
                Mark {
                    x: 0.,
                    group: 1,
                    y: 10.,
                },
                Mark {
                    x: 1.,
                    group: 1,
                    y: -3.,
                },
                Mark {
                    x: 0.,
                    group: 2,
                    y: -5.,
                },
                Mark {
                    x: 1.,
                    group: 2,
                    y: -7.,
                },
                Mark {
                    x: 0.,
                    group: 3,
                    y: 20.,
                },
            ],
        };
        let size = size(px(360.), px(200.));
        let grouped = Bars::new(&data, false);
        assert_eq!(grouped.count, 3);
        assert_eq!((grouped.y.0, grouped.y.1), (-7., 20.));
        let a = grouped.frame(&data, 0, size);
        let b = grouped.frame(&data, 2, size);
        assert!(a.right() < b.left());
        assert_eq!(a.bottom(), b.top());
        assert_eq!(b.center().x, px(90.));

        let stacked = Bars::new(&data, true);
        assert_eq!(stacked.count, 1);
        assert_eq!(stacked.starts, [0., 0., 0., -3., 10.]);
        assert_eq!((stacked.y.0, stacked.y.1), (-10., 30.));
        let first = stacked.frame(&data, 0, size);
        let above = stacked.frame(&data, 4, size);
        let below = stacked.frame(&data, 2, size);
        assert_eq!(above.left(), first.left());
        assert_eq!(first.left(), below.left());
        assert_eq!(above.bottom(), first.top());
        assert_eq!(first.bottom(), below.top());
        assert_eq!(above.top(), px(0.));
        assert_eq!(stacked.frame(&data, 3, size).bottom(), size.height);
    }

    #[test]
    fn zero_and_extreme_bar_stacks_keep_finite_coordinates() {
        for value in [0., f32::MAX as f64 / 4., -(f32::MAX as f64 / 4.)] {
            let data = Data {
                cadence: None,
                bands: vec!["Q1".into()],
                groups: (0..SERIES).map(|i| i.to_string()).collect(),
                marks: (0..SERIES)
                    .map(|group| Mark {
                        x: 0.,
                        group,
                        y: value,
                    })
                    .collect(),
            };
            let bars = Bars::new(&data, true);
            let frame = bars.frame(&data, SERIES - 1, size(px(250.), px(140.)));
            assert!(frame.top().as_f32().is_finite());
            assert!(frame.bottom().as_f32().is_finite());
            assert_eq!(frame.size.height == px(0.), value == 0.);
        }
    }

    #[test]
    fn categorical_ticks_fit_short_labels_and_thin_dense_bands_without_fractional_slots() {
        let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun"].map(String::from);
        assert_eq!(
            Domain(0., 5.).band_ticks(&months, 250., 12.),
            [0., 1., 2., 3., 4., 5.]
        );
        assert_eq!(Domain(0., 5.).band_ticks(&months, 80., 12.), [0., 5.]);
        assert_eq!(Domain(4., 4.).band_ticks(&months, 0., 12.), [4.]);
        let seven = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul"].map(String::from);
        assert_eq!(
            Domain(0., 6.).band_ticks(&seven, 250., 12.),
            [0., 2., 4., 6.]
        );
        let dense = vec!["long label".to_string(); 2_000];
        let ticks = Domain(2., 1_999.).band_ticks(&dense, 650., 12.);
        assert!((3..=6).contains(&ticks.len()));
        assert_eq!((ticks[0], *ticks.last().unwrap()), (2., 1_999.));
        assert!(ticks.iter().all(|n| n.fract() == 0.));
        assert!(ticks.windows(2).all(|p| p[0] < p[1]));
    }

    #[test]
    fn monthly_ticks_identify_the_missing_periods_without_filling_the_series() {
        let x = |s| date(s).unwrap().to_julian_day() as f64;
        let axis = Domain(x("2024-01"), x("2024-04"));
        assert_eq!(
            axis.month_ticks(600.),
            vec![x("2024-01"), x("2024-02"), x("2024-03"), x("2024-04")]
        );
        assert!(Domain(x("0001-01"), x("9999-12")).month_ticks(600.).len() < 10);
        assert!(date("2025-02-29").is_none());
    }

    #[test]
    fn numeric_axes_preserve_tight_offsets_unequal_intervals_and_constant_values() {
        let x = 1e15;
        let domain = Domain::of([x + 10., x, x + 1.].into_iter());
        assert_eq!(domain.position(x + 1.), 0.1);
        assert_eq!(domain.position(x + 10.), 1.);
        assert_eq!(domain.position(x), 0.);
        let single = Domain::of([9., 9.].into_iter());
        assert_eq!(single.ticks(), [9.]);
        assert_eq!(single.position(9.), 0.5);
    }
}
