//! Interpolate only the presentation of already-computed KPI values.
//! GPUI samples its frame clock, retargets from the visible value during
//! a drag and resolves immediately when the user requests reduced motion.

use super::*;
use gpui::{App, IntoElement, RenderOnce, Window};
use gpui_base::{Interpolate, MotionStatus, Transition, transition_with_status};
use std::time::Duration;

const DURATION: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq)]
struct Amount(f64);

impl Interpolate for Amount {
    fn interpolate(&self, target: &Self, progress: f32) -> Self {
        let p = f64::from(progress);
        Self((1. - p) * self.0 + p * target.0)
    }
}

#[derive(Clone, Copy)]
struct Counter {
    id: u64,
    target: Amount,
}

impl Counter {
    fn sample(self, window: &mut Window, cx: &mut App) -> Option<f64> {
        let sample = transition_with_status(
            gpui::ElementId::from(("board-kpi", self.id)),
            self.target,
            Transition::new(DURATION),
            window,
            cx,
        );
        (sample.status == MotionStatus::Running).then_some(sample.value.0)
    }
}

#[derive(Default)]
pub(super) struct Motion(Vec<Option<Counter>>);

impl Motion {
    // Retain each key only while the same card on the same canvas has a
    // usable value. A gap or new board starts at its exact target.
    pub(super) fn update(&mut self, views: &[View]) {
        static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
        self.0.resize(views.len(), None);
        for (slot, view) in self.0.iter_mut().zip(views) {
            *slot = match &view.content {
                Content::Kpi(label, Some(value)) if value.is_finite() && label != "—" => {
                    Some(Counter {
                        id: slot
                            .map(|c| c.id)
                            .unwrap_or_else(|| NEXT_KEY.fetch_add(1, Ordering::Relaxed)),
                        target: Amount(*value),
                    })
                }
                _ => None,
            };
        }
    }

    pub(super) fn value(&self, i: usize, card: &Card, label: &str) -> impl IntoElement + use<> {
        Readout {
            counter: self.0.get(i).copied().flatten(),
            format: card.format,
            count: card.aggregate == Aggregate::Count,
            label: label.to_owned(),
        }
    }
}

#[derive(IntoElement)]
struct Readout {
    counter: Option<Counter>,
    format: visual::Format,
    count: bool,
    label: String,
}

impl RenderOnce for Readout {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let label = if let Some(value) = self.counter.and_then(|c| c.sample(window, cx)) {
            self.format
                .display(if self.count { value.round() } else { value })
        } else {
            self.label
        };
        line(label)
            .text_size(px(layout::chrome(27.)))
            .font_weight(FontWeight::SEMIBOLD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Render, TestAppContext, size};
    use std::{cell::Cell, rc::Rc};

    #[test]
    fn only_continuous_numeric_measures_keep_their_transition_keys() {
        let mut motion = Motion::default();
        let view = |amount| View {
            skipped: 0,
            content: Content::Kpi("KPI".into(), amount),
            caption: String::new(),
        };
        motion.update(&[view(Some(5.)), view(Some(12.))]);
        let initial = motion.0[0].unwrap().id;
        assert_ne!(initial, motion.0[1].unwrap().id);
        motion.update(&[view(Some(10.)), view(Some(f64::NAN))]);
        assert_eq!(initial, motion.0[0].unwrap().id);
        assert!(motion.0[1].is_none());
        motion.update(&[view(None)]);
        assert!(motion.0[0].is_none());
        motion.update(&[view(Some(14.))]);
        assert_ne!(initial, motion.0[0].unwrap().id);
    }

    struct Probe {
        target: Rc<Cell<f64>>,
        sample: Rc<Cell<Option<f64>>>,
    }

    impl Render for Probe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let counter = Counter {
                id: 42,
                target: Amount(self.target.get()),
            };
            self.sample.set(counter.sample(window, cx));
            gpui::Empty
        }
    }

    #[gpui::test]
    fn kpis_retarget_without_restarting_and_respect_reduced_motion(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_reduce_motion(false));
        let target = Rc::new(Cell::new(20.));
        let sample = Rc::new(Cell::new(None));
        let probe = Probe {
            target: target.clone(),
            sample: sample.clone(),
        };
        let window = cx.open_window(size(px(300.), px(100.)), move |_, _| probe);
        cx.run_until_parked();
        let render = |cx: &mut TestAppContext, value| {
            target.set(value);
            window.update(cx, |_, window, _| window.refresh()).unwrap();
            cx.run_until_parked();
            sample.get()
        };
        assert_eq!(render(cx, 20.), None);
        assert_eq!(render(cx, 100.), Some(20.));
        cx.executor().advance_clock(DURATION / 2);
        let midway = render(cx, 100.).unwrap();
        assert!(midway > 20. && midway < 100.);
        assert_eq!(render(cx, 80.), Some(midway));
        cx.executor().advance_clock(DURATION / 2);
        assert!(render(cx, 80.).is_some());
        cx.executor().advance_clock(DURATION / 2);
        assert_eq!(render(cx, 80.), None);
        cx.update(|cx| cx.set_reduce_motion(true));
        assert_eq!(render(cx, 2.), None);
    }
}
