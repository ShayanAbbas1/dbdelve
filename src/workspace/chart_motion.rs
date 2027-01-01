//! One clock per dashboard, sampled once before either grid builds its
//! visible rows. Never retain old datasets or start timers on individual cards.
use gpui::{App, Div, Styled, Window, px};
use std::{cell::Cell, time::Instant};

const RISE_MS: f32 = 280.;
const FILTER_MS: f32 = 240.;

fn delay_ms(index: usize) -> f32 {
    15. * index.min(4) as f32
}

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Idle,
    Pending,
    Running(Instant),
}

#[derive(Default)]
pub(super) struct Entrance {
    phase: Cell<Phase>,
    opening: bool,
    duration_ms: f32,
}

impl Entrance {
    pub(super) fn new(cards: usize, opening: bool) -> Self {
        if cards == 0 {
            return Self::default();
        }
        Self {
            phase: Cell::new(Phase::Pending),
            opening,
            duration_ms: if opening {
                RISE_MS + delay_ms(cards - 1)
            } else {
                FILTER_MS
            },
        }
    }

    // Start on first display, not when loading or evaluating the board.
    // Scrolling a virtual row back into view cannot replay its entrance.
    pub(super) fn sample(&self, window: &Window, cx: &App) -> Frame {
        let phase = self.phase.get();
        if matches!(phase, Phase::Idle) {
            return Frame::Still;
        }
        if cx.reduce_motion() {
            self.phase.set(Phase::Idle);
            return Frame::Still;
        }
        let now = cx.background_executor().now();
        let elapsed = if let Phase::Running(start) = phase {
            now.saturating_duration_since(start).as_secs_f32() * 1000.
        } else {
            self.phase.set(Phase::Running(now));
            0.
        };
        if elapsed >= self.duration_ms {
            self.phase.set(Phase::Idle);
            return Frame::Still;
        }
        window.request_animation_frame();
        if self.opening {
            Frame::Open(elapsed)
        } else {
            Frame::Filter(elapsed)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Frame {
    Still,
    Open(f32),
    Filter(f32),
}

impl Frame {
    pub(super) fn apply(self, index: usize, card: Div) -> Div {
        // Stagger the entrance, but reveal each filter result together.
        // Relative offsets leave the surrounding layout and scroll height intact.
        let (t, lift, fade) = match self {
            Self::Still => return card,
            Self::Open(ms) => ((ms - delay_ms(index)) / RISE_MS, 12., 0.75),
            // Existing cards must stay under the pointer when a filter changes.
            Self::Filter(ms) => (ms / FILTER_MS, 0., 0.16),
        };
        let rest = (1. - t.clamp(0., 1.)).powi(2);
        card.relative()
            .top(px(lift * rest))
            .opacity(1. - fade * rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, IntoElement, Render, TestAppContext, size};
    use std::time::Duration;

    #[gpui::test]
    fn a_board_requests_frames_only_until_settled_or_reduced(cx: &mut TestAppContext) {
        struct Board(Entrance);
        impl Render for Board {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.0.sample(window, cx);
                gpui::Empty
            }
        }
        cx.update(|cx| cx.set_reduce_motion(false));
        let window = cx.open_window(size(px(300.), px(100.)), |_, _| {
            Board(Entrance::new(36, true))
        });
        let tick = |cx: &mut TestAppContext, millis| {
            cx.executor().advance_clock(Duration::from_millis(millis));
            let callbacks = window
                .update(cx, |_, window, cx| window.simulate_next_frame(cx))
                .unwrap();
            cx.run_until_parked();
            callbacks
        };
        cx.run_until_parked();
        assert!(tick(cx, 100) > 0);
        assert_eq!(tick(cx, 250), 1);
        assert_eq!(tick(cx, 16), 0);
        for (animate, enabled, reduced) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            window
                .update(cx, |board, window, cx| {
                    cx.set_reduce_motion(reduced);
                    cx.set_animations_enabled(enabled);
                    assert_eq!(cx.reduce_motion(), reduced);
                    board.0 = Entrance::new(usize::from(animate), false);
                    window.refresh();
                })
                .unwrap();
            cx.run_until_parked();
            assert_eq!(tick(cx, 16), 0);
        }
    }
}
