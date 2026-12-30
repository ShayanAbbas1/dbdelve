//! The split remembers a drag, so only the temporary layout sees intermediate widths.
use gpui::{Div, Pixels, div, prelude::*};
use std::time::Instant;

pub(super) fn clipped_tree(tree: Div, width: Pixels, fraction: f32, closing: bool) -> Div {
    let tree = tree
        .relative()
        .flex_none()
        .w(width)
        // Focus has already left. A click during exit must not return
        // it to a tree about to unmount.
        .when(closing, |pane| {
            pane.child(div().absolute().inset_0().occlude())
        });
    div()
        .flex_none()
        .w(width * fraction)
        .h_full()
        .overflow_hidden()
        .child(tree)
}

#[derive(Clone, Copy)]
pub(super) struct SidebarSlide {
    start: Instant,
    from: f32,
    to: f32,
}

impl SidebarSlide {
    pub(super) fn begin(previous: Option<Self>, hidden: bool, now: Instant) -> Self {
        let to = if hidden { 0. } else { 1. };
        let from = previous
            .and_then(|slide| slide.sample(now))
            .unwrap_or(1. - to);
        Self {
            start: now,
            from,
            to,
        }
    }

    /// Fraction exposed. None hands layout back to the settled pane.
    pub(super) fn sample(self, now: Instant) -> Option<f32> {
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
        let close = SidebarSlide::begin(None, true, start);
        assert_eq!(close.sample(start), Some(1.));
        let halfway = start + Duration::from_millis(90);
        let open = SidebarSlide::begin(Some(close), false, halfway);
        assert_eq!(close.sample(halfway), Some(0.125));
        assert_eq!(open.sample(halfway), close.sample(halfway));
        assert!(open.sample(halfway + Duration::from_millis(10)) > open.sample(halfway));
        assert_eq!(open.sample(halfway + Duration::from_millis(160)), None);
        assert_eq!(close.sample(start + Duration::from_millis(180)), None);
        assert_eq!(
            SidebarSlide::begin(Some(close), false, start).sample(start),
            None
        );
    }
}
