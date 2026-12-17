//! Highlighted text the mouse can select and copy.
//!
//! `gpui_base::SelectableText` lays its text out in one style, so a JSON value
//! drawn through it would lose its syntax colors, and it paints a selection
//! only when something else repaints the window, so a drag shows nothing
//! until the button is released. This is the same element, laid out from a
//! `StyledText` that keeps the colors and repainting as the selection moves;
//! the window's `TextSelectionLayer` does the rest.

use std::{ops::Range, rc::Rc};

use gpui::{
    App, BorderStyle, Bounds, Corners, Edges, Element, ElementId, GlobalElementId, HighlightStyle,
    Hitbox, HitboxBehavior, InspectorElementId, IntoElement, LayoutId, PaintQuad, Pixels, Point,
    SharedString, StyledText, Subscription, Window, transparent_black,
};
use gpui_base::{
    TextSelection, TextSelectionHandle, TextSelectionRegistration, TextSelectionRun, Theme,
};

/// A run of highlighted text that owns its own selection.
pub(crate) struct SelectableStyledText {
    id: ElementId,
    text: SharedString,
    styled: StyledText,
    document_order: u64,
}

impl SelectableStyledText {
    /// Lays `text` out with `highlights`, ranges in bytes as
    /// `StyledText::with_highlights` takes them.
    ///
    /// # Example
    ///
    /// ```ignore
    /// SelectableStyledText::new("value", text.clone(), json_highlights(&text, syntax))
    /// ```
    pub(crate) fn new(
        id: impl Into<ElementId>,
        text: SharedString,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
    ) -> Self {
        Self {
            id: id.into(),
            styled: StyledText::new(text.clone()).with_highlights(highlights),
            text,
            document_order: 0,
        }
    }

    /// Places this run in reading order among the window's selectable text,
    /// so a selection across several runs is copied in the order they are
    /// drawn rather than in the order they happen to be registered.
    pub(crate) fn document_order(mut self, order: u64) -> Self {
        self.document_order = order;
        self
    }
}

impl IntoElement for SelectableStyledText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SelectableStyledText {
    type RequestLayoutState = TextSelectionHandle;
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        // Kept across frames, so a selection survives the repaint it causes,
        // but only while the text is the same: the same id can be drawn over
        // another value, and a selection must not carry over onto it.
        let handle = window.with_element_state(
            global_id.expect("SelectableStyledText has an id"),
            |retained: Option<(SharedString, TextSelectionHandle, Rc<Subscription>)>, window| {
                let (text, handle, repaint) = retained
                    .filter(|(text, ..)| *text == self.text)
                    .unwrap_or_else(|| {
                        let handle = TextSelectionHandle::new(self.text.clone(), cx);
                        // The layer moves the selection on every mouse move but
                        // repaints nothing, so without this a drag is invisible
                        // until the button comes up.
                        let repaint = Rc::new(handle.refresh_window_on_change(window, cx));
                        (self.text.clone(), handle, repaint)
                    });
                (handle.clone(), (text, handle, repaint))
            },
        );
        let (layout_id, ()) = self
            .styled
            .request_layout(global_id, inspector_id, window, cx);
        (layout_id, handle)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        handle: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled
            .prepaint(global_id, inspector_id, bounds, &mut (), window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let registration = TextSelectionRegistration::new(hitbox.clone(), bounds)
            .with_document_order(self.document_order)
            .with_text_bounds(vec![bounds])
            .with_rendered_element(handle, window, cx);
        handle.register(registration, window, cx);
        hitbox
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        handle: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.styled.layout().clone();
        let selected_before = TextSelection::selected_text(window, cx);
        let projection = handle.update_runs(
            &[
                TextSelectionRun::new(self.text.clone(), layout.clone(), bounds)
                    .with_document_order(self.document_order),
            ],
            cx,
        );
        if selected_before != TextSelection::selected_text(window, cx) {
            window.refresh();
        }
        let color = Theme::global(cx).tokens.colors.selection;
        for range in projection.ranges().iter().flatten() {
            let (Some(start), Some(end)) = (
                layout.position_for_index(range.start),
                layout.position_for_index(range.end),
            ) else {
                continue;
            };
            for bounds in selection_quads(start, end, layout.bounds(), layout.line_height()) {
                window.paint_quad(PaintQuad {
                    bounds,
                    background: color.into(),
                    corner_radii: Corners::default(),
                    border_widths: Edges::default(),
                    border_color: transparent_black(),
                    border_style: BorderStyle::default(),
                });
            }
        }
        self.styled.paint(
            global_id,
            inspector_id,
            bounds,
            &mut (),
            &mut (),
            window,
            cx,
        );
    }
}

/// The selection's background between two caret positions: the rest of the
/// first line, every whole line between, and the start of the last.
fn selection_quads(
    start: Point<Pixels>,
    end: Point<Pixels>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
) -> Vec<Bounds<Pixels>> {
    if start.y == end.y {
        return vec![Bounds::from_corners(
            start,
            Point::new(end.x, end.y + line_height),
        )];
    }
    let mut quads = vec![Bounds::from_corners(
        start,
        Point::new(bounds.right(), start.y + line_height),
    )];
    if end.y > start.y + line_height {
        quads.push(Bounds::from_corners(
            Point::new(bounds.left(), start.y + line_height),
            Point::new(bounds.right(), end.y),
        ));
    }
    quads.push(Bounds::from_corners(
        Point::new(bounds.left(), end.y),
        Point::new(end.x, end.y + line_height),
    ));
    quads
}

#[cfg(test)]
mod tests {
    use gpui::{point, px, size};

    use super::*;

    #[test]
    fn a_selection_over_three_lines_fills_the_middle_one_whole() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(60.)));
        let quads = selection_quads(
            point(px(40.), px(0.)),
            point(px(10.), px(40.)),
            bounds,
            px(20.),
        );
        assert_eq!(quads.len(), 3);
        assert_eq!(quads[0].right(), px(100.));
        assert_eq!(quads[1].left(), px(0.));
        assert_eq!(quads[1].right(), px(100.));
        assert_eq!(quads[2].right(), px(10.));
    }

    #[test]
    fn a_selection_on_one_line_is_one_quad() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(20.)));
        let quads = selection_quads(
            point(px(10.), px(0.)),
            point(px(30.), px(0.)),
            bounds,
            px(20.),
        );
        assert_eq!(quads.len(), 1);
        assert_eq!(quads[0].size.width, px(20.));
    }
}
