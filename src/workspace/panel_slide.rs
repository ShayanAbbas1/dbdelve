//! The split remembers a drag, so only the temporary layout sees intermediate widths.
use gpui::{App, Div, Pixels, div, prelude::*};
use std::time::Instant;

pub(crate) fn clipped_panel(panel: Div, width: Pixels, fraction: f32, closing: bool) -> Div {
    let panel = panel
        .relative()
        .flex_none()
        .w(width)
        // Block clicks on controls that are leaving the window.
        .when(closing, |pane| {
            pane.child(div().absolute().inset_0().occlude())
        });
    div()
        .flex_none()
        .w(width * fraction)
        .h_full()
        .overflow_hidden()
        .child(panel)
}

#[derive(Clone, Copy)]
pub(crate) struct PanelSlide {
    start: Instant,
    from: f32,
    to: f32,
}

impl PanelSlide {
    pub(super) fn toggle(previous: Option<Self>, hidden: bool, cx: &App) -> Option<Self> {
        cx.animations_enabled()
            .then(|| Self::begin(previous, hidden, cx.background_executor().now()))
    }

    // Recheck the preference during exit so switching motion off settles immediately.
    pub(super) fn fraction(active: &mut Option<Self>, cx: &App) -> Option<f32> {
        let slide = active.take()?;
        if !cx.animations_enabled() {
            return None;
        }
        let fraction = slide.sample(cx.background_executor().now())?;
        *active = Some(slide);
        Some(fraction)
    }

    pub(crate) fn begin(previous: Option<Self>, hidden: bool, now: Instant) -> Self {
        let to = if hidden { 0. } else { 1. };
        let from = previous
            .and_then(|slide| slide.sample(now))
            .unwrap_or(1. - to);
        Self::between(from, to, now)
    }

    /// Targets can include a folded strip between fully open and closed.
    pub(crate) fn between(from: f32, to: f32, now: Instant) -> Self {
        Self {
            start: now,
            from,
            to,
        }
    }

    /// Fraction exposed. None hands layout back to the settled pane.
    pub(crate) fn sample(self, now: Instant) -> Option<f32> {
        // A reversal near an edge only needs a fraction of the full 180 ms.
        let duration = 0.18 * (self.to - self.from).abs();
        let elapsed = now.duration_since(self.start).as_secs_f32();
        if elapsed >= duration {
            return None;
        }
        Some(self.to + (self.from - self.to) * (1. - elapsed / duration).powi(3))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reversing_continues_from_the_visible_width_and_stops_early() {
        let start = Instant::now();
        let close = PanelSlide::begin(None, true, start);
        assert_eq!(close.sample(start), Some(1.));
        let halfway = start + Duration::from_millis(90);
        let open = PanelSlide::begin(Some(close), false, halfway);
        assert_eq!(close.sample(halfway), Some(0.125));
        assert_eq!(open.sample(halfway), close.sample(halfway));
        assert!(open.sample(halfway + Duration::from_millis(10)) > open.sample(halfway));
        assert_eq!(open.sample(halfway + Duration::from_millis(160)), None);
        assert_eq!(close.sample(start + Duration::from_millis(180)), None);
        assert_eq!(
            PanelSlide::begin(Some(close), false, start).sample(start),
            None
        );
    }
}
