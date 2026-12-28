//! Keep only observed (series, category) pairs. Neither a missing observation
//! nor a filtered-out row is a measured zero.

use super::*;
use chart::points::{Bars, Data, Mark, SERIES, palette};

pub(super) fn scatter(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    let x = card.x.expect("validated scatter x");
    let y = card.y.expect("validated scatter y");
    let points = rows.iter().take(chart::LIMIT).filter_map(|&row| {
        let r = &data.rows[row];
        Some((number(r.get(x))?, number(r.get(y))?))
    });
    let points = Data::scatter(points);
    let mut caption = format!(
        "{} × {}",
        short(&data.columns[x].name),
        short(&data.columns[y].name)
    );
    let skipped = rows.len().min(chart::LIMIT) - points.marks.len();
    if skipped > 0 {
        caption.push_str(&format!(" · {skipped} skipped"));
    }
    if rows.len() > chart::LIMIT {
        caption.push_str(&format!(" · First {} of {} rows", chart::LIMIT, rows.len()));
    }
    View {
        skipped,
        content: Content::Scatter(points),
        caption,
    }
}

pub(super) struct Lines {
    pub(super) points: Rc<Data>,
    bars: Option<Rc<Bars>>,
    height: f32,
    keys: Vec<(usize, Selection)>,
}

pub(super) fn lines(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    let x = card.x.expect("validated series x");
    let group = card.group.expect("validated series group");
    let (bands, xs) = categories(data, rows, card.dataset, x, true);
    let (groups, gs) = categories(data, rows, card.dataset, group, true);
    let mut points = Data {
        groups: vec![String::new(); SERIES],
        ..Default::default()
    };
    let mut keys = vec![];
    // Reserve each series' original color through filtering. Only a group
    // outside the first palette can need a newly vacant slot.
    let mut order = HashMap::new();
    for row in &data.rows {
        let next = order.len();
        order.entry(row.get(group)).or_insert(next);
    }
    let visible = groups.iter().take(SERIES);
    let mut slots: Vec<_> = visible
        .clone()
        .map(|g| order[&data.rows[g.key.row].get(group)])
        .collect();
    for (i, g) in visible.enumerate() {
        if slots[i] >= SERIES {
            slots[i] = (0..SERIES).find(|slot| !slots.contains(slot)).unwrap();
        }
        let slot = slots[i];
        points.groups[slot] = g.label.clone();
        keys.push((slot, g.key));
    }
    let mut skipped = 0;
    let mut cells = vec![];
    let mut pairs = HashMap::new();
    for ((&row, column), series) in rows.iter().zip(xs).zip(gs) {
        let Some(&slot) = slots.get(series) else {
            continue;
        };
        let index = if card.aggregate == Aggregate::None {
            cells.len()
        } else {
            *pairs.entry((column, slot)).or_insert(cells.len())
        };
        if index == cells.len() {
            cells.push((column, slot, Measure::default()));
        }
        if !cells[index].2.push(data, row, card) {
            skipped += 1;
        }
    }
    let mut omitted = 0;
    for (column, slot, total) in cells {
        let Some(v) = total.result(card) else {
            continue;
        };
        // Keep all bounded line observations. For bars limit whole bands
        // so an omitted observation cannot change the height of a stack.
        if (card.kind == Kind::Bar && column >= chart::LIMIT) || !chart::plottable(v) {
            omitted += 1;
        } else {
            points.marks.push(Mark {
                x: column as f64,
                y: v,
                group: slot,
            });
        }
    }
    points.marks.sort_by_key(|p| (p.group, p.x as usize));
    let used = points
        .marks
        .iter()
        .map(|p| p.x as usize + 1)
        .max()
        .unwrap_or(0);
    points.bands = bands.into_iter().take(used).map(|b| b.label).collect();
    if card.kind == Kind::Line {
        points.use_time_axis();
    }
    let mut caption = caption(data, card, skipped);
    caption.push_str(&format!(
        " by {} · {}",
        short(&data.columns[x].name),
        short(&data.columns[group].name)
    ));
    if groups.len() > SERIES {
        caption.push_str(&format!(" · First {SERIES} of {} series", groups.len()));
    }
    if omitted > 0 {
        caption.push_str(&format!(" · {omitted} points omitted"));
    }
    let bars = (card.kind == Kind::Bar).then(|| {
        // Match legend order to the stable order of bars and stack segments.
        keys.sort_by_key(|&(slot, _)| slot);
        Rc::new(Bars::new(&points, card.stacked))
    });
    let height = card.height.map_or(190., |h| (h as f32 - 100.).max(120.));
    View {
        skipped,
        content: Content::Lines(Lines {
            points: Rc::new(points),
            bars,
            height,
            keys,
        }),
        caption,
    }
}

impl Lines {
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.points.marks.len(), self.keys.len())
    }

    pub(super) fn render(
        &self,
        id: usize,
        busy: bool,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let palette = palette(t);
        let mut legend = strip().flex_wrap().gap(px(4.));
        for &(slot, key) in &self.keys {
            let color = palette[slot];
            let label = self.points.groups[slot].clone();
            legend = legend.child(
                ui::control(
                    ("line-series", id * SERIES + slot),
                    Tone::Quiet,
                    Control::Compact,
                )
                .debug_selector(move || format!("board-series-{id}-{slot}"))
                .tooltip("Filter to this series")
                .disabled(busy)
                .child(
                    strip()
                        .child(div().size(px(8.)).rounded_full().bg(color))
                        .child(line(label)),
                )
                .on_click(cx.listener(move |w, _, _, cx| w.board_select(Some(key), cx))),
            );
        }
        div().flex().flex_col().gap(px(6.)).child(legend).child(
            div()
                .h(px(self.height))
                .child(self.points.series_plot(id + 100, t, self.bars.clone())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_lines_measure_elapsed_days_and_leave_missing_dates_open() {
        let data = db::result(
            &["day", "region", "sales"],
            &[
                &[Some("2025-06-01"), Some("East"), Some("12")],
                &[Some("2025-01-01"), Some("East"), Some("10")],
                &[Some("2025-01-02"), Some("East"), Some("11")],
            ],
        );
        let card: Card = serde_json::from_str(
            r#"{"title":"Revenue","kind":"line","x":0,"group":1,"y":2,"aggregate":"sum"}"#,
        )
        .unwrap();
        let Content::Lines(lines) = project(&data, &card, &[0, 1, 2]).content else {
            panic!()
        };
        let marks = &lines.points.marks;
        assert_eq!(marks[1].x - marks[0].x, 1.);
        assert_eq!(marks[2].x - marks[1].x, 150.);
        assert_eq!(marks[0].y, 10.);
        assert!(lines.points.connects(&marks[0], &marks[1]));
        assert!(!lines.points.connects(&marks[1], &marks[2]));
    }

    #[test]
    fn repeated_dates_keep_their_time_coordinate_and_distinct_drill_keys() {
        let data = db::result(
            &["day", "revenue"],
            &[
                &[Some("2025-01-01"), Some("5")],
                &[Some("2025-01-01"), Some("7")],
                &[Some("2025-01-02"), Some("11")],
            ],
        );
        let card: Card =
            serde_json::from_str(r#"{"title":"Revenue","kind":"line","x":0,"y":1}"#).unwrap();
        let Content::Plot(plot, choices) = project(&data, &card, &[0, 1, 2]).content else {
            panic!()
        };
        assert_eq!(plot.points[0].0, plot.points[1].0);
        assert_ne!(choices[0].label, choices[1].label);
        assert_ne!(choices[0].key.row, choices[1].key.row);
    }

    #[test]
    fn grouped_lines_align_categories_preserve_gaps_and_keep_series_colors() {
        let data = db::result(
            &["month", "kind", "orders"],
            &[
                &[Some("Feb"), Some("A"), Some("1")],
                &[Some("Jan"), Some("B"), Some("8")],
                &[Some("Feb"), Some("A"), Some("2")],
                &[Some("Mar"), Some("B"), Some("6")],
                &[Some("Mar"), Some("A"), Some("invalid")],
            ],
        );
        let mut card: Card = serde_json::from_str(
            r#"{"title":"Orders","kind":"line","x":0,"group":1,"y":2,"aggregate":"sum"}"#,
        )
        .unwrap();
        let view = project(&data, &card, &[0, 1, 2, 3, 4]);
        assert!(view.caption.contains("1 skipped"));
        let Content::Lines(lines) = view.content else {
            panic!()
        };
        assert_eq!(lines.points.bands, ["Feb", "Jan", "Mar"]);
        assert_eq!(
            lines.points.marks,
            [
                Mark {
                    x: 0.,
                    y: 3.,
                    group: 0
                },
                Mark {
                    x: 1.,
                    y: 8.,
                    group: 1
                },
                Mark {
                    x: 2.,
                    y: 6.,
                    group: 1
                }
            ]
        );
        let Content::Lines(filtered) = project(&data, &card, &[1, 3]).content else {
            panic!()
        };
        assert_eq!(filtered.keys[0].0, 1);
        assert_eq!(filtered.keys[0].1.row, 1);
        assert_eq!(filtered.points.groups[1], "B");
        card.aggregate = Aggregate::None;
        let Content::Lines(raw) = project(&data, &card, &[0, 1, 2, 3, 4]).content else {
            panic!()
        };
        assert_eq!(raw.points.marks.len(), 4);
        assert_eq!(raw.points.marks[0].y, 1.);
        assert_eq!(raw.points.marks[1].y, 2.);
    }

    #[test]
    fn grouped_counts_bound_sparse_series_and_keep_newly_visible_groups() {
        let data = db::result(
            &["band", "group"],
            &[
                &[Some("Q1"), Some("A")],
                &[Some("Q2"), Some("B")],
                &[Some("Q3"), Some("C")],
                &[Some("Q4"), Some("D")],
                &[Some("Q5"), Some("E")],
                &[Some("Q6"), Some("F")],
                &[Some("Q7"), Some("G")],
                &[Some("Q7"), Some("G")],
            ],
        );
        let card: Card = serde_json::from_str(
            r#"{"title":"Orders","kind":"line","x":0,"group":1,"aggregate":"count"}"#,
        )
        .unwrap();
        let view = project(&data, &card, &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert!(view.caption.contains("First 6 of 7 series"));
        let Content::Lines(all) = view.content else {
            panic!()
        };
        assert_eq!(all.points.marks.len(), SERIES);
        let Content::Lines(filtered) = project(&data, &card, &[1, 6, 7]).content else {
            panic!()
        };
        assert_eq!(filtered.points.groups[1], "B");
        assert_eq!(filtered.points.groups[0], "G");
        assert_eq!(
            filtered.points.marks[0],
            Mark {
                x: 1.,
                y: 2.,
                group: 0
            }
        );
        assert_eq!(filtered.points.marks.len(), 2);
    }

    #[test]
    fn grouped_and_stacked_bars_aggregate_before_drawing_and_keep_the_legend_stable() {
        let data = db::result(
            &["month", "site", "amount"],
            &[
                &[Some("Jan"), Some("West"), Some("1")],
                &[Some("Jan"), Some("East"), Some("-8")],
                &[Some("Feb"), Some("East"), Some("4")],
                &[Some("Jan"), Some("West"), Some("2")],
            ],
        );
        for stacked in [false, true] {
            let source = serde_json::json!({
                "title":"Sales",
                "cards":[{"title":"Orders","kind":"bar","x":"month","group":"site","y":"amount",
                           "aggregate":"sum","height":360,"stacked":stacked}]
            });
            let spec = visual::parse_columns(&source.to_string(), &[&data.columns]).unwrap();
            let card = &spec.cards[0];
            let Content::Lines(bars) = project(&data, card, &[0, 1, 2, 3]).content else {
                panic!()
            };
            assert!(bars.bars.is_some());
            assert_eq!(bars.height, 260.);
            assert_eq!(bars.points.bands, ["Jan", "Feb"]);
            assert_eq!(
                bars.points.marks,
                [
                    Mark {
                        x: 0.,
                        group: 0,
                        y: 3.
                    },
                    Mark {
                        x: 0.,
                        group: 1,
                        y: -8.
                    },
                    Mark {
                        x: 1.,
                        group: 1,
                        y: 4.
                    }
                ]
            );
            let Content::Lines(east) = project(&data, card, &[1, 2]).content else {
                panic!()
            };
            assert_eq!(east.keys[0].0, 1);
            assert_eq!(east.points.groups[1], "East");
            assert_eq!(east.points.marks.len(), 2);
        }
    }

    #[test]
    fn grouped_lines_keep_the_entire_board_sample() {
        let labels: Vec<_> = (0..2_000).map(|i| i.to_string()).collect();
        let rows: Vec<_> = labels
            .iter()
            .map(|s| [Some(s.as_str()), Some("West"), Some("1")])
            .collect();
        let data = db::result(
            &["month", "site", "amount"],
            &rows.iter().map(|r| r.as_slice()).collect::<Vec<_>>(),
        );
        let card: Card =
            serde_json::from_str(r#"{"title":"Orders","kind":"line","x":0,"group":1,"y":2}"#)
                .unwrap();
        let view = project(&data, &card, &(0..2_000).collect::<Vec<_>>());
        assert!(!view.caption.contains("omitted"));
        let Content::Lines(long) = view.content else {
            panic!()
        };
        assert_eq!(long.points.marks.len(), 2_000);
        assert_eq!(long.points.bands[1_999], "1999");
    }

    #[test]
    fn scatter_keeps_raw_pairs_and_excludes_invalid_coordinates() {
        let data = db::result(
            &["x", "y"],
            &[
                &[Some("-9"), Some("2")],
                &[Some("-9"), Some("1")],
                &[None, Some("2")],
                &[Some("3"), Some("NaN")],
            ],
        );
        let card: Card =
            serde_json::from_str(r#"{"title":"Scatter","kind":"scatter","x":0,"y":1}"#).unwrap();
        let view = project(&data, &card, &[0, 1, 2, 3]);
        assert!(view.caption.contains("2 skipped"));
        let Content::Scatter(points) = view.content else {
            panic!()
        };
        assert_eq!(
            points.marks,
            [
                Mark {
                    x: -9.,
                    y: 2.,
                    group: 0
                },
                Mark {
                    x: -9.,
                    y: 1.,
                    group: 0
                }
            ]
        );
    }
}
