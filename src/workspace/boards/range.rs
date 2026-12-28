//! Contiguous slices of an ordered result. Dates and fiscal periods keep the
//! query's own order. Every occurrence of a label shares one position.

use super::*;
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};

pub(super) struct OrderedRange {
    dataset: usize,
    pub(super) column: usize,
    labels: Arc<Vec<Category>>,
    slots: Vec<usize>,
    label_width: f32,
    pub(super) first: usize,
    pub(super) last: usize,
    slider: Option<Entity<SliderState>>,
    pub(super) dragging: bool,
}

impl OrderedRange {
    pub(super) fn new(
        data: &db::QueryResult,
        rows: &[usize],
        dataset: usize,
        column: usize,
    ) -> Option<Self> {
        let (labels, slots) = categories(data, rows, dataset, column, true);
        // A single value offers no choice and no usable slider domain.
        (labels.len() > 1).then(|| Self {
            dataset,
            column,
            // Fixed width keeps the track still as the labels change on drag.
            label_width: labels
                .iter()
                .map(|c| c.label.chars().count())
                .max()
                .unwrap_or(0)
                .clamp(4, 14) as f32
                * 8.,
            first: 0,
            last: labels.len() - 1,
            labels: Arc::new(labels),
            slots,
            slider: None,
            dragging: false,
        })
    }

    pub(super) fn remap(
        &self,
        data: &Arc<db::QueryResult>,
        old: &Self,
        source: &Arc<db::QueryResult>,
        bounds: (usize, usize),
    ) -> (usize, usize) {
        if Arc::ptr_eq(data, source) {
            return bounds;
        }
        let full = (0, self.labels.len() - 1);
        if bounds == (0, old.labels.len() - 1) {
            return full;
        }
        let find = |index: usize| {
            let value = source.rows[old.labels[index].key.row].get(self.column);
            self.labels
                .iter()
                .position(|c| data.rows[c.key.row].get(self.column) == value)
        };
        match (find(bounds.0), find(bounds.1)) {
            (Some(a), Some(b)) => (a.min(b), a.max(b)),
            _ => full,
        }
    }

    pub(super) fn endpoints(&self) -> (&str, &str) {
        (
            &self.labels[self.first].label,
            &self.labels[self.last].label,
        )
    }

    pub(super) fn contains(&self, row: usize) -> bool {
        (self.first..=self.last).contains(&self.slots[row])
    }

    pub(super) fn active(&self) -> bool {
        self.first > 0 || self.last + 1 < self.labels.len()
    }

    pub(super) fn reset(&mut self) {
        self.first = 0;
        self.last = self.labels.len() - 1;
        self.slider = None;
        self.dragging = false;
    }

    fn mount(&mut self, cx: &mut Context<Workspace>) {
        if self.slider.is_some() {
            return;
        }
        let slider = cx.new(|_| {
            SliderState::new()
                .max((self.labels.len() - 1) as f32)
                .step(1.)
                .default_value((self.first as f32, self.last as f32))
        });
        cx.subscribe(&slider, |workspace, slider, event, cx| {
            // Preview continuously, but record one step per gesture.
            let (value, snap) = match event {
                SliderEvent::Change(value) => (value, false),
                SliderEvent::Release(value) => (value, true),
            };
            if let SliderValue::Range(first, last) = value {
                workspace.set_board_range(&slider, *first as usize, *last as usize, snap, cx);
            }
        })
        .detach();
        // gpui-base exposes the end thumb to assistive technology. Increment
        // and Decrement set a scalar and notify without emitting SliderEvent.
        // Commit as an end-menu choice to restore both thumbs for the next drag.
        cx.observe(&slider, |workspace, slider, cx| {
            if let SliderValue::Single(end) = slider.read(cx).value()
                && let Some(studio) = workspace.board()
                && let Some(canvas) = &studio.canvas
                && let Some(range) = canvas
                    .sets
                    .iter()
                    .filter_map(|s| s.range.as_ref())
                    .find(|r| r.slider.as_ref() == Some(&slider))
            {
                let last = end as usize;
                workspace.set_board_range(&slider, range.first.min(last), last, true, cx);
            }
        })
        .detach();
        self.slider = Some(slider);
    }

    fn endpoint(&self, start: bool, busy: bool, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let (id, title, selected) = if start {
            ("board-range-start", "Start of range", self.first)
        } else {
            ("board-range-end", "End of range", self.last)
        };
        let dataset = self.dataset;
        let labels = self.labels.clone();
        let label = labels[selected].label.clone();
        let (first, last) = (self.first, self.last);
        let slider = self.slider.clone();
        let workspace = cx.weak_entity();
        let trigger = ui::control((id, self.dataset), Tone::Quiet, Control::Compact)
            .debug_selector(move || control_id(id, dataset))
            .tooltip(format!("{title} · {label}"))
            .accessibility_label(format!("{title}, {label}"))
            .child(
                strip()
                    .child(
                        line(label)
                            .text_center()
                            .w(px(layout::chrome(self.label_width))),
                    )
                    .child(ui::row_icon(t, icon::CHEVRON_DOWN)),
            );
        // The dropdown handles clicks on a wrapper outside its button.
        if busy {
            return trigger.disabled(true).into_any_element();
        }
        trigger
            .dropdown_menu(move |mut menu, _, _| {
                let Some(slider) = &slider else { return menu };
                menu = menu.scrollable(true);
                for (i, category) in labels.iter().enumerate() {
                    let workspace = workspace.clone();
                    let slider = slider.clone();
                    let text = category.label.clone();
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| {
                            line(text.clone())
                                .debug_selector(move || control_id(&format!("{id}-{i}"), dataset))
                        })
                        .element_label(category.label.clone())
                        .checked(i == selected)
                        .on_click(move |_, _, cx| {
                            // When an endpoint crosses the other, move both
                            // to that label. No invisible reversed interval.
                            let (a, b) = if start {
                                (i, last.max(i))
                            } else {
                                (first.min(i), i)
                            };
                            _ = workspace
                                .update(cx, |w, cx| w.set_board_range(&slider, a, b, true, cx));
                        }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn reset_action(&self) -> impl Fn(&mut Workspace, &mut Context<Workspace>) + use<> {
        let slider = self.slider.clone();
        let last = self.labels.len() - 1;
        move |w, cx| {
            if let Some(slider) = &slider {
                w.set_board_range(slider, 0, last, true, cx);
            }
        }
    }

    pub(super) fn render(
        &self,
        name: String,
        busy: bool,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let dataset = self.dataset;
        let reset = self.reset_action();
        let mut control = strip()
            .min_w_0()
            .child(
                line(name.clone())
                    .max_w(px(100.))
                    .font_weight(FontWeight::MEDIUM),
            )
            .child(self.endpoint(true, busy, t, cx));
        if let Some(slider) = &self.slider {
            control = control.child(
                div()
                    .w(px(144.))
                    .mx(px(8.))
                    .flex()
                    .items_center()
                    .debug_selector(move || control_id("board-range-track", dataset))
                    .child(
                        Slider::new(slider)
                            .disabled(busy)
                            .bg(t.accent)
                            .accessibility_label(format!("{name} range")),
                    ),
            );
        }
        control.child(self.endpoint(false, busy, t, cx)).child(
            icon_button(
                ("board-range-reset", dataset),
                icon::RESET,
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .debug_selector(move || control_id("board-range-reset", dataset))
            .tooltip("Reset this range")
            .accessibility_label("Reset this range")
            .disabled(busy || !self.active())
            .on_click(cx.listener(move |w, _, _, cx| reset(w, cx))),
        )
    }
}

impl Studio {
    #[cfg(test)]
    pub(in crate::workspace) fn range_slider(&self) -> Entity<SliderState> {
        self.canvas
            .as_ref()
            .and_then(|canvas| canvas.sets[0].range.as_ref())
            .and_then(|range| range.slider.clone())
            .unwrap()
    }

    #[cfg(test)]
    pub(in crate::workspace) fn queued_range_reset(
        &self,
    ) -> impl Fn(&mut Workspace, &mut Context<Workspace>) + use<> {
        self.canvas.as_ref().unwrap().sets[0]
            .range
            .as_ref()
            .unwrap()
            .reset_action()
    }

    pub(super) fn mount_range(&mut self, cx: &mut Context<Workspace>) {
        self.schedule_script(cx);
        if let Some(canvas) = &mut self.canvas {
            canvas.mount_controls(cx);
        }
        for range in self
            .canvas
            .iter_mut()
            .flat_map(|c| &mut c.sets)
            .filter_map(|s| s.range.as_mut())
        {
            range.mount(cx);
        }
    }
}

impl Workspace {
    fn set_board_range(
        &mut self,
        slider: &Entity<SliderState>,
        first: usize,
        last: usize,
        snap: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(studio) = self
            .board_mut()
            .filter(|s| s.page == Page::View && s.pending.is_none() && !s.edits.pending())
        else {
            return;
        };
        let Some(canvas) = studio.canvas.as_mut() else {
            return;
        };
        let Some(range) = canvas
            .sets
            .iter_mut()
            .filter_map(|s| s.range.as_mut())
            .find(|r| r.slider.as_ref() == Some(slider))
        else {
            return;
        };
        if last >= range.labels.len() || first > last {
            return;
        }
        range.dragging = !snap;
        let changed = (first, last) != (range.first, range.last);
        if !changed && !snap {
            return;
        }
        range.first = first;
        range.last = last;
        if snap {
            range.slider = None;
            range.mount(cx);
            canvas.remember_filters();
        }
        if changed {
            canvas.recompute();
            studio.schedule_script(cx);
        }
        studio.feedback = None;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas(rows: &[&[Option<&str>]]) -> Canvas {
        Canvas::new(Board {extra:vec![],
            name: "Orders".into(),
            source: r#"{"title":"Orders","filter":1,"range":0,"cards":[
                {"kind":"kpi","title":"Rate","aggregate":"ratio","y":2,"denominator":3,"format":"percent"},
                {"kind":"kpi","title":"Records","aggregate":"count"}
            ]}"#.into(),
            data: Arc::new(db::result(&["day","region","orders","visits"], rows)),
            refresh: None,
        }).unwrap()
    }

    fn rate(canvas: &Canvas) -> &str {
        let Content::Kpi(value, _) = &canvas.views[0].content else {
            panic!()
        };
        value
    }

    #[test]
    fn range_follows_first_occurrence_and_intersects_existing_filters() {
        let mut c = canvas(&[
            &[Some("2026-03-01"), Some("West"), Some("1"), Some("2")],
            &[Some("2026-02-01"), Some("West"), Some("3"), Some("18")],
            &[Some("2026-01-01"), Some("West"), Some("40"), Some("50")],
            &[Some("2026-02-01"), Some("East"), Some("8"), Some("10")],
        ]);
        c.sets[0].range.as_mut().unwrap().last = 1;
        c.recompute();
        assert_eq!(c.sets[0].rows, [0, 1, 3]);
        assert_eq!(rate(&c), "40%");
        c.select(Some(c.sets[0].filters[0].key));
        assert_eq!(c.sets[0].rows, [0, 1]);
        assert_eq!(rate(&c), "20%");
        c.select(Some(Selection {
            dataset: 0,
            column: 0,
            row: 1,
        }));
        assert_eq!(c.sets[0].rows, [1]);
        c.clear_column(0, 0);
        assert_eq!(c.sets[0].rows, [0, 1]);
        c.select(None);
        assert_eq!(c.sets[0].rows, [0, 1, 2, 3]);
        assert!(!c.sets[0].range.as_ref().unwrap().active());
    }

    #[test]
    fn ratio_skips_incomplete_pairs_and_handles_zero_totals() {
        let mut c = canvas(&[
            &[None, Some("East"), Some("1"), Some("-5")],
            &[Some("NULL"), Some("East"), Some("1"), Some("5")],
            &[Some("Q4"), Some("West"), Some("2"), None],
            &[Some("Q4"), Some("West"), Some("bad"), Some("50")],
            &[Some("Q4"), Some("West"), Some("1"), Some("4")],
        ]);
        assert_eq!(rate(&c), "75%");
        assert!(c.views[0].caption.contains("2 skipped"));
        let r = c.sets[0].range.as_mut().unwrap();
        assert_eq!(r.labels.len(), 3);
        assert_ne!(r.labels[0].label, r.labels[1].label);
        r.last = 1;
        c.recompute();
        assert_eq!(rate(&c), "—");
        assert!(c.views[0].caption.contains("Zero denominator"));
        c.select(Some(c.sets[0].filters[1].key));
        assert!(c.sets[0].rows.is_empty());
        assert_eq!(rate(&c), "—");
        assert!(canvas(&[]).sets[0].range.is_none());
        assert!(canvas(&[&[None, None, None, None]]).sets[0].range.is_none());
    }
}
