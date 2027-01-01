//! Keep only observed (series, category) pairs. Neither a missing observation
//! nor a filtered-out row is a measured zero.

use super::*;
use chart::points::{Bars, Data, Mark, SERIES, palette};

fn pair(row: &db::Row, x: usize, y: usize) -> Option<(f64, f64)> {
    Some((number(row.get(x))?, number(row.get(y))?))
}

fn scatter_caption(data: &db::QueryResult, x: usize, y: usize) -> String {
    format!(
        "{} × {}",
        short(&data.columns[x].name),
        short(&data.columns[y].name)
    )
}

pub(super) fn scatter(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    let x = card.x.expect("validated scatter x");
    let y = card.y.expect("validated scatter y");
    // Dashboard inputs are already bounded. A second prefix cap hid
    // outliers and could return an empty chart after a run of NULLs.
    let points = Data::scatter(rows.iter().filter_map(|&r| pair(&data.rows[r], x, y)));
    View {
        skipped: rows.len() - points.marks.len(),
        content: Content::Scatter(Rc::new(points)),
        caption: scatter_caption(data, x, y),
    }
}

pub(super) struct Series {
    pub(super) points: Rc<Data>,
    bars: Option<Rc<Bars>>,
    height: f32,
    keys: Vec<(usize, Selection)>,
}

pub(super) fn grouped(data: &db::QueryResult, card: &Card, rows: &[usize]) -> View {
    let x = card.x.expect("validated series x");
    let group = card.group.expect("validated series group");
    // A category with no numeric pair must not take a slot from a
    // visible series. Compute the same eligibility for the full palette
    // and for the selection so filtering doesn't change its colors.
    let values: Vec<_> = data
        .rows
        .iter()
        .map(|row| {
            if card.kind == Kind::Scatter {
                pair(row, x, card.y.expect("validated scatter y"))
            } else if card.aggregate == Aggregate::Count {
                Some((0., 1.))
            } else {
                number(card.y.and_then(|y| row.get(y))).map(|v| (0., v))
            }
        })
        .collect();
    let valid: Vec<_> = rows
        .iter()
        .copied()
        .filter(|&r| values[r].is_some())
        .collect();
    let skipped = rows.len() - valid.len();
    let (groups, gs) = categories(data, &valid, card.dataset, group, true);
    let mut points = Data {
        groups: vec![String::new(); SERIES],
        ..Default::default()
    };
    let mut keys = vec![];
    // Reserve each series' original color through filtering. Only a group
    // outside the first palette can need a newly vacant slot.
    let mut order = HashMap::new();
    for (index, row) in data.rows.iter().enumerate() {
        if values[index].is_none() {
            continue;
        }
        let next = order.len();
        order.entry(row.get(group)).or_insert(next);
        if order.len() == SERIES {
            break;
        }
    }
    let visible = groups.iter().take(SERIES);
    let mut slots: Vec<_> = visible
        .clone()
        .map(|g| {
            order
                .get(&data.rows[g.key.row].get(group))
                .copied()
                .unwrap_or(SERIES)
        })
        .collect();
    for (i, g) in visible.enumerate() {
        if slots[i] >= SERIES {
            slots[i] = (0..SERIES).find(|slot| !slots.contains(slot)).unwrap();
        }
        let slot = slots[i];
        points.groups[slot] = g.label.clone();
        keys.push((slot, g.key));
    }
    let mut omitted = 0;
    if card.kind == Kind::Scatter {
        for (&row, group) in valid.iter().zip(gs) {
            if let Some(&slot) = slots.get(group) {
                let (x, y) = values[row].expect("filtered numeric pair");
                points.marks.push(Mark { x, y, group: slot });
            }
        }
    } else {
        // Lines keep empty intervals as gaps. Only bars with a drawable
        // series spend a category slot, and a stack always stays together.
        let mut visible = valid
            .iter()
            .copied()
            .zip(gs.iter().copied())
            .filter_map(|(row, series)| Some((row, *slots.get(series)?)))
            .peekable();
        let bars;
        let axis = if card.kind == Kind::Bar {
            bars = visible.clone().map(|(r, _)| r).collect::<Vec<_>>();
            bars.as_slice()
        } else {
            rows
        };
        let (bands, xs) = categories(data, axis, card.dataset, x, true);
        let mut cells = vec![];
        let mut pairs = HashMap::new();
        for (&row, column) in axis.iter().zip(xs) {
            let Some((_, slot)) = visible.next_if(|&(r, _)| row == r) else {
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
            cells[index]
                .2
                .add(values[row].expect("filtered measure").1, card.aggregate);
        }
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
        // Lines preserve the entire ordered axis, even when either end
        // has no usable measures. Bars retain only the drawn bands.
        let used = if card.kind == Kind::Line {
            bands.len()
        } else {
            points
                .marks
                .iter()
                .map(|p| p.x as usize + 1)
                .max()
                .unwrap_or(0)
        };
        points.bands = bands.into_iter().take(used).map(|b| b.label).collect();
        if card.kind == Kind::Line {
            points.use_time_axis();
        }
    }
    let mut caption = if card.kind == Kind::Scatter {
        scatter_caption(data, x, card.y.expect("validated scatter y"))
    } else {
        crate::i18n::tf(
            "boards.series.by",
            &[
                ("caption_data_card", &(caption(data, card))),
                ("short_data_columns_x_name", &(short(&data.columns[x].name))),
            ],
        )
    };
    caption.push_str(&format!(" · {}", short(&data.columns[group].name)));
    if groups.len() > SERIES {
        caption.push_str(&crate::i18n::tf(
            "boards.series.first_of_series",
            &[("SERIES", &SERIES), ("groups_len", &(groups.len()))],
        ));
    }
    if omitted > 0 {
        caption.push_str(&crate::i18n::tf(
            "boards.series.points_omitted",
            &[("omitted", &omitted)],
        ));
    }
    let bars = (card.kind == Kind::Bar).then(|| {
        // Match legend order to the stable order of bars and stack segments.
        keys.sort_by_key(|&(slot, _)| slot);
        Rc::new(Bars::new(&points, card.stacked))
    });
    let height = card.height.map_or(190., |h| (h as f32 - 100.).max(120.));
    View {
        skipped,
        content: Content::Series(Series {
            points: Rc::new(points),
            bars,
            height,
            keys,
        }),
        caption,
    }
}

impl Series {
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.points.marks.len(), self.keys.len())
    }

    pub(super) fn render(
        &self,
        id: usize,
        input: Option<&Rc<()>>,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let palette = palette(t);
        let mut legend = strip().flex_wrap().gap(px(4.));
        for &(slot, key) in &self.keys {
            let generation = input.cloned();
            let color = palette[slot];
            let label = self.points.groups[slot].clone();
            legend = legend.child(
                ui::control(
                    ("line-series", id * SERIES + slot),
                    Tone::Quiet,
                    Control::Compact,
                )
                .debug_selector(move || format!("board-series-{id}-{slot}"))
                .tooltip(crate::i18n::t("boards.series.filter_to_this_series"))
                .disabled(input.is_none())
                .child(
                    strip()
                        .child(div().size(px(8.)).rounded_full().bg(color))
                        .child(line(label)),
                )
                .on_click(cx.listener(move |w, _, _, cx| {
                    if generation
                        .as_ref()
                        .is_some_and(|g| w.accepts_board_input(g))
                    {
                        w.board_select(Some(key), cx);
                    }
                })),
            );
        }
        div().flex().flex_col().gap(px(6.)).child(legend).child(
            div().h(px(self.height)).child(self.points.series_plot(
                id + 100,
                t,
                self.bars.clone(),
                false,
            )),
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
        let Content::Series(lines) = project(&data, &card, &[0, 1, 2]).content else {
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
    fn missing_measures_cannot_change_the_calendar_cadence() {
        let card: Card = serde_json::from_str(
            r#"{"title":"Sales","kind":"line","x":0,"group":1,"y":2,"aggregate":"sum"}"#,
        )
        .unwrap();
        for label in ["unknown", "2025-05-12"] {
            let data = db::result(
                &["day", "region", "sales"],
                &[
                    &[Some("2025-01-01"), Some("East"), Some("10")],
                    &[Some("2025-03-01"), Some("East"), Some("20")],
                    &[Some("2025-04-01"), Some("East"), Some("30")],
                    &[Some(label), Some("East"), None],
                ],
            );
            let Content::Series(lines) = project(&data, &card, &[0, 1, 2, 3]).content else {
                panic!()
            };
            let marks = &lines.points.marks;
            assert_eq!(marks.len(), 3);
            assert!(!lines.points.connects(&marks[0], &marks[1]));
            assert!(lines.points.connects(&marks[1], &marks[2]));
        }
    }

    #[test]
    fn repeated_dates_keep_their_time_coordinate_and_distinct_drill_keys() {
        let data = db::result(
            &["day", "revenue"],
            &[
                &[Some("unknown"), None],
                &[Some("2025-01-01"), Some("5")],
                &[Some("2025-01-01"), Some("7")],
                &[Some("2025-01-02"), Some("11")],
            ],
        );
        let card: Card =
            serde_json::from_str(r#"{"title":"Revenue","kind":"line","x":0,"y":1}"#).unwrap();
        let Content::Plot(plot, choices) = project(&data, &card, &[0, 1, 2, 3]).content else {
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
        assert_eq!(view.skipped, 1);
        let Content::Series(lines) = view.content else {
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
        let Content::Series(filtered) = project(&data, &card, &[1, 3]).content else {
            panic!()
        };
        assert_eq!(filtered.keys[0].0, 1);
        assert_eq!(filtered.keys[0].1.row, 1);
        assert_eq!(filtered.points.groups[1], "B");
        card.aggregate = Aggregate::None;
        let Content::Series(raw) = project(&data, &card, &[0, 1, 2, 3, 4]).content else {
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
        let Content::Series(all) = view.content else {
            panic!()
        };
        assert_eq!(all.points.marks.len(), SERIES);
        let Content::Series(filtered) = project(&data, &card, &[1, 6, 7]).content else {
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
            let Content::Series(bars) = project(&data, card, &[0, 1, 2, 3]).content else {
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
            let Content::Series(east) = project(&data, card, &[1, 2]).content else {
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
        let Content::Series(long) = view.content else {
            panic!()
        };
        assert_eq!(long.points.marks.len(), 2_000);
        assert_eq!(long.points.bands[1_999], "1999");
    }

    #[test]
    fn empty_series_and_bands_do_not_hide_real_measures_or_close_line_gaps() {
        let names = (0..=chart::LIMIT)
            .map(|i| i.to_string())
            .collect::<Vec<_>>();
        let mut rows = names
            .iter()
            .map(|name| [Some(name.as_str()), None, Some(name.as_str())])
            .collect::<Vec<_>>();
        rows.extend([
            [Some("A"), Some("2"), Some("G")],
            [Some("B"), None, Some("G")],
            [Some("C"), Some("4"), Some("G")],
        ]);
        let data = db::result(
            &["X", "Y", "Group"],
            &rows.iter().map(|r| r.as_slice()).collect::<Vec<_>>(),
        );
        let mut card: Card = serde_json::from_str(
            r#"{"title":"Grouped","kind":"bar","x":0,"y":1,"group":2,"aggregate":"sum"}"#,
        )
        .unwrap();
        let all = (0..rows.len()).collect::<Vec<_>>();
        let bars = project(&data, &card, &all);
        assert_eq!(bars.skipped, names.len() + 1);
        let Content::Series(bars) = bars.content else {
            panic!()
        };
        assert_eq!(bars.points.bands, ["A", "C"]);
        assert_eq!(bars.counts(), (2, 1));
        card.kind = Kind::Line;
        let Content::Series(lines) = project(&data, &card, &all).content else {
            panic!()
        };
        assert_eq!(lines.counts(), (2, 1));
        assert_eq!(lines.points.marks[1].x - lines.points.marks[0].x, 2.);
        assert_eq!(lines.points.groups[0], "G");
    }

    #[test]
    fn empty_scatter_groups_do_not_consume_colors_or_hide_valid_points() {
        let data = db::result(
            &["X", "Y", "Group"],
            &[
                &[None, Some("0"), Some("A")],
                &[None, Some("0"), Some("B")],
                &[None, Some("0"), Some("C")],
                &[None, Some("0"), Some("D")],
                &[Some("1"), None, Some("E")],
                &[Some("1"), Some("NaN"), Some("F")],
                &[Some("1"), Some("4"), Some("G")],
                &[Some("2"), Some("5"), Some("H")],
            ],
        );
        let card: Card =
            serde_json::from_str(r#"{"title":"Grouped","kind":"scatter","x":0,"y":1,"group":2}"#)
                .unwrap();
        let view = project(&data, &card, &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(view.skipped, 6);
        assert_eq!(view.caption, "X × Y · Group");
        let Content::Series(all) = view.content else {
            panic!()
        };
        assert_eq!(all.counts(), (2, 2));
        assert_eq!(&all.points.groups[..2], ["G", "H"]);
        let Content::Series(one) = project(&data, &card, &[1, 7]).content else {
            panic!()
        };
        assert_eq!(one.points.marks, [all.points.marks[1]]);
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
        assert_eq!(view.skipped, 2);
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
