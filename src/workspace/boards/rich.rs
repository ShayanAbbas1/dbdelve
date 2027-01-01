//! Clickable aggregates. Every interactive mark refers to the source cells,
//! never to a shortened label or its position after sorting.

use super::*;
use crate::theme::color::{Srgb, contrast_ratio};
use gpui::{RenderOnce, relative};
use gpui_base::{Transition, transition};
use gpui_component::tooltip::Tooltip;
use std::time::Duration;

// Fit an ordered comparison in a standard-height card.
const DEFAULT_RANKS: usize = 6;
// Fit a year of monthly columns and keep the matrix to 96 interactive cells.
const COLUMNS: usize = 12;
const ROWS: usize = 8;

// Count only groups that occurred in the data. A sparse heatmap can
// contain many unobserved combinations, which are not failed calculations.
fn note_undefined(caption: &mut String, totals: &[Measure], card: &Card) {
    if card.aggregate == Aggregate::Ratio {
        let missing = totals
            .iter()
            .filter(|total| total.populated && total.result(card).is_none())
            .count();
        if missing > 0 {
            caption.insert_str(
                0,
                &crate::i18n::tf("boards.rich.undefined", &[("missing", &missing)]),
            );
        }
    }
}

pub(super) struct Ranking {
    entries: Vec<(Category, f64, String)>,
    zero: f32,
    peak: f64,
    span: f64,
    motion: Option<u64>,
}

impl Ranking {
    pub(super) fn choices(&self) -> Vec<Category> {
        self.entries
            .iter()
            .map(|(group, _, _)| group.clone())
            .collect()
    }

    pub(super) fn displayed(&self) -> impl ExactSizeIterator<Item = (&str, f64, &str)> {
        self.entries
            .iter()
            .map(|(key, value, label)| (key.label.as_str(), *value, label.as_str()))
    }

    pub(super) fn new(
        groups: Vec<Category>,
        totals: Vec<Measure>,
        card: &Card,
        caption: &mut String,
    ) -> Self {
        note_undefined(caption, &totals, card);
        let mut entries: Vec<_> = groups
            .into_iter()
            .zip(totals)
            .filter_map(|(group, total)| {
                let value = total.result(card).filter(|v| v.is_finite())?;
                Some((group, value))
            })
            .collect();
        // Equal values keep their first-seen order. Sort before truncating so
        // the highest value can come from the very last fetched row.
        entries.sort_by(|a, b| b.1.total_cmp(&a.1));
        let limit = card.limit.unwrap_or(DEFAULT_RANKS);
        if entries.len() > limit {
            caption.push_str(&crate::i18n::tf(
                "boards.rich.top_of",
                &[("limit", &limit), ("entries_len", &(entries.len()))],
            ));
            entries.truncate(limit);
        }
        let lo = entries.last().map_or(0., |e| e.1.min(0.));
        let hi = entries.first().map_or(0., |e| e.1.max(0.));
        // Normalize before subtraction. Two finite endpoints can have
        // an infinite difference, collapsing both halves of a signed bar.
        let peak = hi.max(-lo);
        let peak = if peak == 0. { 1. } else { peak };
        let span = (hi / peak - lo / peak).max(1.);
        let entries = entries
            .into_iter()
            .map(|(group, value)| (group, value, card.format.display(value)))
            .collect();
        Self {
            entries,
            zero: (-lo / peak / span) as f32,
            peak,
            span,
            motion: None,
        }
    }

    fn width(&self, value: f64) -> f32 {
        (value.abs() / self.peak / self.span) as f32
    }

    pub(super) fn animate(
        &mut self,
        previous: Option<&View>,
        data: &db::QueryResult,
        aggregate: Aggregate,
    ) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let same_rank = |(a, av, _): &(Category, f64, String),
                         (b, bv, _): &(Category, f64, String)| {
            let (a, b) = (a.key, b.key);
            // A group can have a different first row after filtering. Compare
            // its original cell, never the shortened and disambiguated label.
            av.partial_cmp(&0.) == bv.partial_cmp(&0.)
                && a.dataset == b.dataset
                && a.column == b.column
                && (a.row == b.row
                    || (aggregate != Aggregate::None
                        && data.rows[a.row].get(a.column) == data.rows[b.row].get(b.column)))
        };
        let previous = previous.and_then(|view| match &view.content {
            Content::Ranking(old)
                if self.zero == old.zero
                    && self.entries.len() == old.entries.len()
                    && self
                        .entries
                        .iter()
                        .zip(&old.entries)
                        .all(|(a, b)| same_rank(a, b)) =>
            {
                old.motion
            }
            _ => None,
        });
        // Reserve one key per displayed position together. A new key snaps
        // the entire ranking when even one position changes meaning.
        self.motion = Some(previous.unwrap_or_else(|| {
            NEXT.fetch_add(self.entries.len().max(1) as u64, Ordering::Relaxed)
        }));
    }

    pub(super) fn render(
        &self,
        id: usize,
        color: Srgb,
        input: Option<&Rc<()>>,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        if self.entries.is_empty() {
            return line(crate::i18n::t("boards.rich.no_values_to_rank")).text_color(t.text_muted);
        }
        let mut body = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .justify_around()
            .gap(px(3.));
        for (i, (group, value, label)) in self.entries.iter().enumerate() {
            let key = group.key;
            let negative = *value < 0.;
            let tip = crate::i18n::tf(
                "boards.rich.scaled_to_visible_values_and_zero_filter",
                &[("group_label", &group.label), ("label", &label)],
            );
            let track = div()
                .relative()
                .flex_1()
                .min_w_0()
                .h(px(13.))
                .rounded(px(3.))
                .bg(t.text.alpha(0.07))
                .child(Fill {
                    card: id,
                    position: i,
                    key: self.motion.map(|base| base + i as u64),
                    width: self.width(*value),
                    zero: self.zero,
                    negative,
                    tint: if negative { t.danger } else { color },
                })
                .when(self.zero > 0. && self.zero < 1., |d| {
                    d.child(
                        div()
                            .absolute()
                            .left(relative(self.zero))
                            .w(px(1.))
                            .top(px(-2.))
                            .bottom(px(-2.))
                            .bg(t.text_muted),
                    )
                });
            body = body.child(
                strip()
                    .id(format!("board-rank-{id}-{i}"))
                    .debug_selector(move || format!("board-rank-{id}-{i}"))
                    .flex_grow(1.)
                    .min_h(px(layout::chrome(29.)))
                    .max_h(px(layout::chrome(58.)))
                    .px(px(5.))
                    .rounded(px(5.))
                    .when_some(input.cloned(), |row, generation| {
                        row.cursor_pointer()
                            .hover(|s| s.bg(t.element_hover))
                            .on_click(cx.listener(move |w, _, _, cx| {
                                if w.accepts_board_input(&generation) {
                                    w.board_select(Some(key), cx);
                                }
                            }))
                    })
                    .child(line((i + 1).to_string()).text_color(t.text_muted).w(px(
                        layout::chrome(if self.entries.len() > 9 { 24. } else { 14. }),
                    )))
                    .child(line(group.label.clone()).w(relative(0.28)))
                    .child(track)
                    .child(
                        line(label.clone())
                            .text_right()
                            .w(relative(0.3))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)),
            );
        }
        body
    }
}

const DURATION: Duration = Duration::from_millis(250);

#[derive(IntoElement)]
struct Fill {
    card: usize,
    position: usize,
    key: Option<u64>,
    width: f32,
    zero: f32,
    negative: bool,
    tint: Srgb,
}

impl Fill {
    fn sample(&self, window: &mut Window, cx: &mut App) -> f32 {
        let width = match self.key {
            Some(key) => transition(
                gpui::ElementId::from(("board-rank-fill", key)),
                self.width,
                Transition::new(DURATION),
                window,
                cx,
            ),
            None => self.width,
        };
        width.clamp(
            0.,
            if self.negative {
                self.zero
            } else {
                1. - self.zero
            },
        )
    }
}

impl RenderOnce for Fill {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let width = self.sample(window, cx);
        let left = if self.negative {
            self.zero - width
        } else {
            self.zero
        };
        div()
            .debug_selector(move || format!("board-rank-fill-{}-{}", self.card, self.position))
            .absolute()
            .left(relative(left))
            .w(relative(width))
            .h_full()
            .rounded(px(3.))
            .bg(self.tint)
    }
}

pub(super) struct Heatmap {
    pub(super) x: Vec<Category>,
    pub(super) groups: Vec<Category>,
    pub(super) cells: Vec<Option<(f64, SharedString)>>,
    floor: f64,
    peak: f64,
    legend: Option<Legend>,
    axis: String,
}

struct Legend {
    low: Option<SharedString>,
    high: SharedString,
    negative: bool,
    nonnegative: bool,
}

pub(super) fn heatmap(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    let column = card.x.expect("validated heatmap x");
    let group = card.group.expect("validated heatmap group");
    // Count all distinct keys for the caption, but only allocate labels
    // and interaction targets for cells that the matrix will draw.
    let axis = |column, limit| {
        let mut indices = HashMap::new();
        let mut first = Vec::with_capacity(limit);
        let slots = rows
            .iter()
            .map(|&row| {
                let i = indices.len();
                *indices
                    .entry(data.rows[row].get(column))
                    .or_insert_with(|| {
                        if i < limit {
                            first.push(row);
                        }
                        i
                    })
            })
            .collect::<Vec<_>>();
        let labels = categories(data, &first, card.dataset, column, false).0;
        (labels, slots, indices.len())
    };
    let (x, xs, width) = axis(column, COLUMNS);
    let (groups, ys, height) = axis(group, ROWS);
    let mut totals = vec![Measure::default(); x.len() * groups.len()];
    let mut skipped = 0;
    for ((&row, i), j) in rows.iter().zip(xs).zip(ys) {
        if i >= x.len() || j >= groups.len() {
            continue;
        }
        if !totals[j * x.len() + i].push(data, row, card) {
            skipped += 1;
        }
    }
    let mut caption = caption(data, card);
    note_undefined(&mut caption, &totals, card);
    let mut floor = f64::INFINITY;
    let mut peak = 0_f64;
    let mut negative = false;
    let mut nonnegative = false;
    let cells = totals
        .into_iter()
        .map(|total| {
            // An absent pair isn't a measured zero, even in a count matrix.
            if total.count == 0 {
                return None;
            }
            let value = total.result(card).filter(|v| v.is_finite())?;
            floor = floor.min(value.abs());
            peak = peak.max(value.abs());
            negative |= value < 0.;
            nonnegative |= value >= 0.;
            Some((value, card.format.display(value).into()))
        })
        .collect();
    caption.push_str(&crate::i18n::tf(
        "boards.rich.across",
        &[
            ("value1", &(short(&data.columns[group].name))),
            ("value2", &(short(&data.columns[column].name))),
        ],
    ));
    if width > COLUMNS || height > ROWS {
        caption.insert_str(
            0,
            &crate::i18n::tf(
                "boards.rich.first_of",
                &[
                    ("x_len", &(x.len())),
                    ("groups_len", &(groups.len())),
                    ("width", &width),
                    ("height", &height),
                ],
            ),
        );
    }
    let legend = (card.relative && floor.is_finite()).then(|| {
        let low = card.format.display(floor);
        let high = card.format.display(peak);
        let distinct = low != high;
        Legend {
            low: distinct.then(|| low.into()),
            high: if !distinct && floor < peak {
                format!("≈{high}").into()
            } else {
                high.into()
            },
            negative,
            nonnegative,
        }
    });
    let matrix = Heatmap {
        x,
        groups,
        cells,
        // Don't amplify differences too small to see at the chosen precision.
        floor: if legend.as_ref().is_some_and(|key| key.low.is_some()) {
            floor
        } else {
            0.
        },
        peak,
        legend,
        axis: short(&data.columns[group].name),
    };
    View {
        skipped,
        content: Content::Heatmap(matrix),
        caption,
    }
}

fn ink(t: Theme, bg: Srgb) -> Srgb {
    if contrast_ratio(t.text, bg) >= 4.5 {
        t.text
    } else if bg.relative_luminance() > 0.179 {
        Srgb::new(0., 0., 0.)
    } else {
        Srgb::new(1., 1., 1.)
    }
}

fn negative_tint(t: Theme) -> Srgb {
    if t.danger.distance(t.accent) < 40. {
        t.text
    } else {
        t.danger
    }
}

// A measured zero must stand apart from the card and from missing values.
// Calculate the ramp once per sign, using the same endpoints for the legend.
fn ramp(t: Theme, tint: Srgb) -> impl Fn(f32) -> Srgb {
    let contrast = |c| contrast_ratio(c, t.bg).min(contrast_ratio(c, t.panel));
    let high = (0..=10)
        .map(|step| t.text.over(tint, step as f32 / 10.))
        .find(|&c| contrast(c) >= 3.)
        .unwrap_or(t.text);
    let low = (4..=20)
        .map(|step| high.over(t.bg, step as f32 / 20.))
        .find(|&c| contrast(c) >= 1.5)
        .unwrap_or(high);
    move |strength| high.over(low, strength)
}

impl Heatmap {
    pub(super) fn choices(&self) -> Vec<Category> {
        self.cells
            .iter()
            .enumerate()
            .filter_map(|(i, cell)| {
                cell.as_ref()?;
                let x = &self.x[i % self.x.len()];
                let y = &self.groups[i / self.x.len()];
                Some(Category {
                    label: format!("{} · {}", y.label, x.label),
                    key: x.key,
                    second: Some(y.key),
                })
            })
            .collect()
    }

    pub(super) fn counts(&self) -> (usize, usize, usize) {
        (
            self.groups.len(),
            self.x.len(),
            self.cells.iter().flatten().count(),
        )
    }

    pub(super) fn strength(&self, value: f64) -> f32 {
        if self.peak == 0. {
            return 0.;
        }
        ((value.abs() - self.floor) / (self.peak - self.floor)) as f32
    }

    pub(super) fn legend(&self, id: usize, t: Theme) -> Option<gpui::Div> {
        let key = self.legend.as_ref()?;
        let mut label = strip()
            .debug_selector(move || format!("board-heat-legend-{id}"))
            .max_w(relative(1.))
            .text_color(t.text_muted);
        label = label.child(line(crate::i18n::t("boards.rich.magnitude")));
        if let Some(low) = &key.low {
            label = label.child(line(low.clone()));
        }
        // Stack the two signs to show that both use the same endpoints.
        let mut bands = div().flex().flex_col().gap(px(1.)).flex_shrink_0();
        let height = if key.negative && key.nonnegative {
            5.
        } else {
            10.
        };
        for tint in [
            key.nonnegative.then_some(t.accent),
            key.negative.then_some(negative_tint(t)),
        ]
        .into_iter()
        .flatten()
        {
            let shade = ramp(t, tint);
            let swatch = |strength| {
                div()
                    .w(px(12.))
                    .h(px(height))
                    .rounded(px(2.))
                    .bg(shade(strength))
            };
            let band = strip().gap(px(2.));
            bands = bands.child(if key.low.is_some() {
                band.children((0..=4).map(|step| swatch(step as f32 / 4.)))
            } else {
                band.child(swatch(self.strength(self.peak)))
            });
        }
        Some(label.child(bands).child(line(key.high.clone())))
    }

    pub(super) fn render(
        &self,
        id: usize,
        input: Option<&Rc<()>>,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        if self.x.is_empty() {
            return line(crate::i18n::t("boards.geography.no_rows_to_display"))
                .text_color(t.text_muted);
        }
        let cell = || {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .justify_center()
                .items_center()
        };
        let row = || {
            div()
                .flex()
                .gap(px(4.))
                .items_center()
                .min_w(px(layout::chrome(94. + 74. * self.x.len() as f32)))
        };
        let label = |name: &str| {
            line(name.to_owned())
                .w(px(layout::chrome(88.)))
                .flex_shrink_0()
        };
        let mut head = row().text_color(t.text_muted).child(label(&self.axis));
        for category in &self.x {
            head = head.child(cell().child(line(category.label.clone())));
        }
        let mut grid = div()
            .id(("board-matrix", id))
            .w_full()
            .overflow_x_scroll()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(head);
        let positive = ramp(t, t.accent);
        let negative = ramp(t, negative_tint(t));
        let width = self.x.len();
        let columns: Rc<Vec<_>> =
            Rc::new(self.x.iter().map(|x| (x.key, x.label.clone())).collect());
        for (j, group) in self.groups.iter().enumerate() {
            let cells: Vec<_> = self.cells[j * width..(j + 1) * width]
                .iter()
                .map(|cell| {
                    cell.as_ref().map(|(value, text)| {
                        let strength = self.strength(*value);
                        let bg = if *value < 0. {
                            negative(strength)
                        } else {
                            positive(strength)
                        };
                        (bg, text.clone())
                    })
                })
                .collect();
            let band = row().child(label(&group.label));
            let columns = columns.clone();
            let (key, name) = (group.key, group.label.clone());
            let workspace = cx.weak_entity();
            let generation = input.cloned();
            let strip = visible_cells(width, move |i| {
                let frame = div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.));
                let Some((bg, text)) = cells[i].clone() else {
                    return frame
                        .bg(t.panel_glass())
                        .text_color(t.text_muted)
                        .child("—")
                        .into_any_element();
                };
                let index = j * width + i;
                let keys = [columns[i].0, key];
                let tip = crate::i18n::tf(
                    "boards.rich.filter_board",
                    &[
                        ("name", &name),
                        ("columns_i_1", &(columns[i].1)),
                        ("text", &text),
                    ],
                );
                let workspace = workspace.clone();
                frame
                    .id(("board-heat", id * ROWS * COLUMNS + index))
                    .debug_selector(move || format!("board-heat-{id}-{j}-{i}"))
                    .bg(bg)
                    .text_color(ink(t, bg))
                    .font_weight(FontWeight::MEDIUM)
                    .border_1()
                    .border_color(bg)
                    .when_some(generation.clone(), |cell, generation| {
                        cell.cursor_pointer()
                            .hover(|s| s.border_color(t.text))
                            .on_click(move |_, _, cx| {
                                _ = workspace.update(cx, |w, cx| {
                                    if w.accepts_board_input(&generation) {
                                        w.board_select_keys(&keys, cx);
                                    }
                                });
                            })
                    })
                    .child(line(text))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .into_any_element()
            });
            grid = grid.child(band.child(strip));
        }
        div().min_w_0().child(grid)
    }
}

// The matrix can be wider than the card and taller than the pane. Keep its
// full scroll extent but only build GPUI controls for visible cells. The
// stride matches the equal flex widths and gaps in the column header.
fn visible_cells(count: usize, build: impl Fn(usize) -> AnyElement + 'static) -> impl IntoElement {
    let gap = px(4.);
    gpui::canvas(
        move |bounds, window, cx| {
            let clip = window.content_mask().bounds;
            let mut controls = Vec::new();
            if !bounds.intersects(&clip) {
                return controls;
            }
            let stride = (bounds.size.width + gap) / count as f32;
            let size = gpui::size(stride - gap, bounds.size.height);
            for i in 0..count {
                let origin = bounds.origin + gpui::point(stride * i as f32, px(0.));
                if gpui::Bounds::new(origin, size).intersects(&clip) {
                    let mut cell = build(i);
                    cell.prepaint_as_root(origin, size.into(), window, cx);
                    controls.push(cell);
                }
            }
            controls
        },
        |_, controls, window, cx| {
            for mut cell in controls {
                cell.paint(window, cx);
            }
        },
    )
    .flex_1()
    .min_w_0()
    .h(px(layout::chrome(36.)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(rows: &[&[Option<&str>]]) -> Canvas {
        Canvas::new(Board {page_offset:None, row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),extra:vec![],
            name: "Test".into(),
            source: r#"{"title":"Test","cards":[
                {"kind":"heatmap","title":"Totals","x":0,"group":1,"y":2,"aggregate":"sum","format":"usd"},
                {"kind":"ranking","title":"Average","x":0,"y":2,"aggregate":"avg","format":"percent"}
            ]}"#.into(),
            data: Arc::new(db::result(&["month","region","amount"], rows)),
            refresh: None,
        }).unwrap()
    }

    #[test]
    fn grouped_ratios_use_complete_pairs_and_exclude_only_undefined_groups() {
        let mut canvas = Canvas::new(Board {page_offset:None, row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
            extra: vec![],
            name: "Rates".into(),
            source: r#"{"title":"Rates","animate":true,"cards":[
                {"kind":"ranking","title":"Rank","x":1,"y":2,"denominator":3,"aggregate":"ratio","format":"percent"},
                {"kind":"heatmap","title":"Grid","x":0,"group":1,"y":2,"denominator":3,"aggregate":"ratio","format":"percent"}
            ]}"#.into(),
            data: Arc::new(db::result(&["month","market","won","attempted"], &[
                &[Some("Jan"),Some("A"),Some("1"),Some("1")],
                &[Some("Jan"),Some("A"),Some("1"),Some("9")],
                &[Some("Jan"),Some("A"),None,Some("100")],
                &[Some("Feb"),Some("B"),Some("3"),Some("1")],
                &[Some("Feb"),Some("B"),Some("1"),Some("-1")],
                &[Some("Jan"),Some("C"),Some("0"),Some("5")],
                &[Some("Feb"),Some("D"),Some("NaN"),Some("2")],
                &[Some("Jan"),Some("E"),Some("-1"),Some("2")],
                &[Some("Jan"),Some("A"),Some("100"),Some("inf")],
            ])), refresh:None,
        }).unwrap();
        for view in &canvas.views {
            assert!(view.caption.starts_with("2 undefined"));
            assert_eq!(view.skipped, 3);
        }
        let Content::Ranking(ranking) = &canvas.views[0].content else {
            panic!()
        };
        assert!(ranking.motion.is_some());
        assert_eq!(
            ranking
                .entries
                .iter()
                .map(|(g, _, label)| (g.label.as_str(), label.as_str()))
                .collect::<Vec<_>>(),
            [("A", "20%"), ("C", "0%"), ("E", "-50%")]
        );
        let negative = ranking.entries[2].0.key;
        let Content::Heatmap(matrix) = &canvas.views[1].content else {
            panic!()
        };
        assert_eq!(
            matrix.cells,
            [
                Some((0.2, "20%".into())),
                None,
                None,
                None,
                Some((0., "0%".into())),
                None,
                None,
                None,
                Some((-0.5, "-50%".into())),
                None,
            ]
        );
        canvas.select(Some(negative));
        assert_eq!(canvas.sets[0].rows.as_ref(), [7]);
        assert!(!canvas.views[0].caption.contains("undefined"));
    }

    #[test]
    fn heatmap_distinguishes_absence_from_zero_and_filters_both_dimensions() {
        let mut canvas = sample(&[
            &[Some("Jan"), None, Some("-5")],
            &[Some("Feb"), Some("NULL"), Some("0")],
            &[Some("Jan"), None, Some("2")],
            &[Some("Jan"), Some("NULL"), None],
        ]);
        let Content::Heatmap(matrix) = &canvas.views[0].content else {
            panic!()
        };
        assert_ne!(matrix.groups[0].label, matrix.groups[1].label);
        assert_eq!(
            matrix.cells,
            [
                Some((-3., "-$3.00".into())),
                None,
                None,
                Some((0., "$0.00".into()))
            ]
        );
        assert_eq!(canvas.views[0].skipped, 1);
        assert_eq!(matrix.peak, 3.);
        let keys = [matrix.x[0].key, matrix.groups[0].key];
        let Content::Ranking(ranks) = &canvas.views[1].content else {
            panic!()
        };
        assert_eq!(ranks.entries[1].2, "-150%");
        assert_eq!(ranks.zero, 1.);
        canvas.select_keys(&keys);
        assert_eq!(canvas.sets[0].rows.as_ref(), [0, 2]);
        canvas.clear_column(0, 1);
        assert_eq!(canvas.sets[0].rows.as_ref(), [0, 2, 3]);
    }

    #[test]
    fn relative_heatmaps_share_magnitudes_across_signs_and_rescale_after_filtering() {
        let canvas = sample(&[
            &[Some("Jan"), Some("A"), Some("-90")],
            &[Some("Feb"), Some("B"), Some("95")],
            &[Some("Mar"), Some("B"), Some("100")],
            &[Some("Apr"), Some("B"), None],
            &[Some("May"), Some("A"), Some("90")],
            &[Some("Jun"), Some("A"), Some("0")],
            &[Some("Jul"), Some("A"), Some("90.001")],
        ]);
        let mut card = canvas.spec.cards[0].clone();
        let build = |card: &Card, rows: &[usize]| {
            let Content::Heatmap(matrix) = heatmap(&canvas.sets[0].data, card, rows).content else {
                panic!()
            };
            matrix
        };
        let original = build(&card, &[0, 1, 2, 3]);
        assert!(original.legend.is_none());
        assert_eq!(original.strength(-90.), 0.9);
        card.relative = true;
        let matrix = build(&card, &[0, 1, 2, 3]);
        assert_eq!(original.cells, matrix.cells);
        assert_eq!(matrix.strength(-90.), 0.);
        assert_eq!(matrix.strength(95.), 0.5);
        assert_eq!(matrix.strength(100.), 1.);
        let key = matrix.legend.as_ref().unwrap();
        assert!(key.negative && key.nonnegative);
        assert_eq!(key.low.as_deref(), Some("$90.00"));
        assert_eq!(key.high.as_str(), "$100.00");
        let filtered = build(&card, &[1, 2]);
        assert_eq!(filtered.strength(95.), 0.);
        assert!(!filtered.legend.unwrap().negative);
        let constant = build(&card, &[0, 4]);
        assert_eq!(constant.strength(-90.), 1.);
        assert!(constant.legend.unwrap().low.is_none());
        let rounded = build(&card, &[4, 6]);
        assert_eq!(rounded.floor, 0.);
        assert_eq!(rounded.legend.unwrap().high.as_str(), "≈$90.00");
        assert_eq!(build(&card, &[5]).strength(0.), 0.);
        assert!(build(&card, &[3]).legend.is_none());
    }

    #[test]
    fn matrix_bounds_both_axes_and_ranking_sorts_before_limiting() {
        let numbers: Vec<_> = (0..50).map(|v| v.to_string()).collect();
        let records: Vec<_> = numbers.iter().map(|n| [Some(n.as_str()); 3]).collect();
        let mut canvas = sample(&records.iter().map(|r| r.as_slice()).collect::<Vec<_>>());
        let Content::Heatmap(matrix) = &canvas.views[0].content else {
            panic!()
        };
        assert_eq!(matrix.cells.len(), ROWS * COLUMNS);
        assert!(canvas.views[0].caption.contains("12 × 8 of 50 × 50"));
        let Content::Ranking(ranking) = &canvas.views[1].content else {
            panic!()
        };
        assert_eq!(ranking.entries.len(), DEFAULT_RANKS);
        assert_eq!(ranking.entries[0].0.key.row, 49);
        assert_eq!(ranking.entries[0].2, "4,900%");

        canvas.spec.cards[1].limit = Some(36);
        canvas.spec.animate = true;
        canvas.recompute();
        let Content::Ranking(long) = &canvas.views[1].content else {
            panic!()
        };
        assert!(canvas.views[1].caption.contains("Top 36 of 50"));
        assert_eq!(long.entries.len(), 36);
        assert_eq!(long.entries[35].0.key.row, 14);
        let first_key = long.motion.unwrap();
        canvas.spec.cards[1].limit = Some(1);
        canvas.recompute();
        let Content::Ranking(short) = &canvas.views[1].content else {
            panic!()
        };
        assert_eq!(short.entries.len(), 1);
        assert!(short.motion.unwrap() >= first_key + 36);
    }

    #[test]
    fn script_changes_invalidate_rendered_cards_before_the_next_projection() {
        let mut canvas = sample(&[]);
        canvas.program.active = true;
        let previous = canvas.generation.clone();
        canvas.recompute();
        assert!(!canvas.program.ready());
        assert!(!Rc::ptr_eq(&previous, &canvas.generation));
    }

    #[test]
    fn ranking_widths_normalize_before_subtracting_extreme_values() {
        let mut canvas = sample(&[]);
        let card = &mut canvas.spec.cards[1];
        // Percent formatting would itself overflow on the largest finite input.
        let largest = Measure {
            value: f64::MAX,
            count: 1,
            ..Default::default()
        };
        assert!(largest.result(card).is_none());
        card.format = visual::Format::Number;
        assert_eq!(largest.result(card), Some(f64::MAX));
        for magnitude in [f64::MAX, f64::MIN_POSITIVE, 0.] {
            let data = db::result(&["category"], &[&[Some("A")], &[Some("B")]]);
            let groups = categories(&data, &[0, 1], 0, 0, true).0;
            let totals = [magnitude, -magnitude].map(|value| Measure {
                value,
                count: 1,
                ..Default::default()
            });
            let rank = Ranking::new(groups, totals.into(), card, &mut String::new());
            let expected = if magnitude == 0. { 0. } else { 0.5 };
            assert_eq!(rank.zero, expected);
            assert_eq!(rank.width(magnitude), expected);
            assert_eq!(rank.width(-magnitude), expected);
            assert!(rank.motion.is_none());
        }
    }

    #[test]
    fn only_an_unchanged_ranking_identity_order_baseline_and_sign_can_tween() {
        let data = db::result(
            &["group"],
            &[
                &[Some("A")],
                &[None],
                &[Some("A")],
                &[Some("NULL")],
                &[Some("C")],
            ],
        );
        let canvas = sample(&[]);
        let card = &canvas.spec.cards[1];
        let ranking = |rows: &[usize], values: &[f64]| {
            let groups = categories(&data, rows, 0, 0, false).0;
            let totals = values
                .iter()
                .map(|&value| Measure {
                    value,
                    count: 1,
                    ..Default::default()
                })
                .collect();
            Ranking::new(groups, totals, card, &mut String::new())
        };
        let mut first = ranking(&[0, 1, 4], &[4., 2., -4.]);
        first.animate(None, &data, Aggregate::Sum);
        let key = first.motion.unwrap();
        let old = View {
            skipped: 0,
            content: Content::Ranking(first),
            caption: String::new(),
        };
        let key_for = |mut rank: Ranking, aggregate| {
            rank.animate(Some(&old), &data, aggregate);
            rank.motion.unwrap()
        };
        assert_eq!(
            key_for(ranking(&[2, 1, 4], &[8., 2., -8.]), Aggregate::Sum),
            key
        );
        assert_ne!(
            key_for(ranking(&[2, 1, 4], &[8., 2., -8.]), Aggregate::None),
            key
        );
        for rank in [
            ranking(&[0, 3, 4], &[4., 2., -4.]),
            ranking(&[0, 1, 4], &[2., 4., -4.]),
            ranking(&[0, 4], &[4., -4.]),
            ranking(&[0, 1, 4], &[8., 2., -4.]),
            ranking(&[0, 1, 4], &[4., -2., -4.]),
            ranking(&[0, 1, 4], &[4., 0., -4.]),
        ] {
            assert_ne!(key_for(rank, Aggregate::Sum), key);
        }
    }

    #[gpui::test]
    fn a_scrolled_heatmap_mounts_click_targets_only_for_visible_columns(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Modifiers, ScrollDelta, ScrollWheelEvent, TouchPhase, point};
        use std::cell::Cell;

        struct Probe {
            visible: Rc<Cell<u16>>,
            clicked: Rc<Cell<usize>>,
        }
        impl gpui::Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let visible = self.visible.clone();
                let clicked = self.clicked.clone();
                visible.set(0);
                div().id("matrix").w(px(180.)).overflow_x_scroll().child(
                    div().flex().w(px(596.)).child(visible_cells(6, move |i| {
                        visible.set(visible.get() | (1 << i));
                        let clicked = clicked.clone();
                        div()
                            .id(("cell", i))
                            .size_full()
                            .on_click(move |_, _, _| clicked.set(i))
                            .into_any_element()
                    })),
                )
            }
        }
        let visible = Rc::new(Cell::new(0));
        let clicked = Rc::new(Cell::new(usize::MAX));
        let (_, cx) = cx.add_window_view(|_, _| Probe {
            visible: visible.clone(),
            clicked: clicked.clone(),
        });
        cx.run_until_parked();
        assert_eq!(visible.get(), 0b000011);
        let position = point(px(150.), px(15.));
        cx.simulate_event(ScrollWheelEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(-600.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        assert_eq!(visible.get(), 0b110000);
        cx.simulate_click(position, Modifiers::default());
        assert_eq!(clicked.get(), 5);
    }

    #[gpui::test]
    fn ranking_motion_retargets_and_respects_reduced_motion(cx: &mut gpui::TestAppContext) {
        use std::{cell::Cell, rc::Rc};
        struct Probe {
            target: Rc<Cell<f32>>,
            width: Rc<Cell<f32>>,
        }
        impl gpui::Render for Probe {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let fill = Fill {
                    key: Some(42),
                    card: 0,
                    position: 0,
                    width: self.target.get(),
                    zero: 0.5,
                    negative: true,
                    tint: Theme::dark().danger,
                };
                self.width.set(fill.sample(window, cx));
                gpui::Empty
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let target = Rc::new(Cell::new(0.1));
        let width = Rc::new(Cell::new(0.));
        let probe = Probe {
            target: target.clone(),
            width: width.clone(),
        };
        let window = cx.open_window(gpui::size(px(300.), px(100.)), move |_, _| probe);
        cx.run_until_parked();
        let render = |cx: &mut gpui::TestAppContext, value| {
            target.set(value);
            window.update(cx, |_, window, _| window.refresh()).unwrap();
            cx.run_until_parked();
            width.get()
        };
        assert_eq!(render(cx, 0.5), 0.1);
        cx.executor().advance_clock(DURATION / 2);
        let mid = render(cx, 0.5);
        assert!(mid > 0.1 && mid < 0.5);
        assert_eq!(render(cx, 0.2), mid);
        cx.executor().advance_clock(DURATION);
        assert_eq!(render(cx, 0.2), 0.2);
        cx.update(|cx| cx.set_reduce_motion(true));
        assert_eq!(render(cx, 0.4), 0.4);
        assert_eq!(render(cx, 0.9), 0.5);
    }

    #[test]
    fn every_heatmap_tint_keeps_low_values_visible_and_labels_legible() {
        use visual::Tone::*;
        for base in Theme::built_in() {
            for tone in [Accent, Positive, Warning, Danger] {
                let t = tone.apply(base);
                let positive = ramp(t, t.accent);
                let negative = ramp(t, negative_tint(t));
                assert_ne!(positive(1.), negative(1.), "{} · {tone:?}", t.name);
                for shade in [positive, negative] {
                    for step in 0..=100 {
                        let bg = shade(step as f32 / 100.);
                        assert!(contrast_ratio(ink(t, bg), bg) >= 4.5);
                        for surface in [t.bg, t.panel] {
                            assert!(
                                contrast_ratio(surface, bg) >= 1.5,
                                "{} · {tone:?} · {step}",
                                t.name
                            );
                        }
                    }
                }
            }
        }
    }
}
