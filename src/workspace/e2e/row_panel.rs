use super::*;

/// The panel follows the cell the ring is on until the user scrolls that
/// cell's field away. Going from row to row then leaves the panel where it is,
/// so one field can be compared across rows; a move to another column still
/// brings that column's field into view.
#[gpui::test]
fn the_row_panel_stays_where_it_was_scrolled_when_the_row_changes(cx: &mut TestAppContext) {
    use gpui::{point, px};

    store::tests::with_home(|| {
        let columns: Vec<String> = (0..60).map(|at| format!("{at} as c{at}")).collect();
        let columns = columns.join(", ");
        let (workspace, cx) = launch_on_sqlite_holding(
            cx,
            &format!("create table wide as select {columns} union all select {columns};"),
        );
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        let id = open_own_table(&workspace, cx, "wide");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 0);
        // Finish the reveal before aiming the wheel at the first field.
        // settle() draws frames without advancing the test clock.
        advance_motion(cx, 200);
        let top = |cx: &mut VisualTestContext| cx.debug_bounds("row-field-0").unwrap().top();

        let opened = top(cx);
        press(cx, "down");
        assert_eq!(ring_of(&grid, cx), Some((1, 0)));
        assert_eq!(top(cx), opened, "its field is in view already");

        let position = cx.debug_bounds("row-field-0").unwrap().center();
        cx.simulate_mouse_move(position, None, gpui::Modifiers::default());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-900.))),
            ..Default::default()
        });
        settle(cx);
        let scrolled = top(cx);
        assert_eq!(scrolled, opened - px(900.));

        press(cx, "up");
        assert_eq!(ring_of(&grid, cx), Some((0, 0)));
        assert_eq!(top(cx), scrolled, "a key to another row");
        ring_on(&grid, cx, 1, 0);
        assert_eq!(top(cx), scrolled, "a click on another row");

        press(cx, "right");
        assert_eq!(ring_of(&grid, cx), Some((1, 1)));
        assert!(top(cx) > scrolled, "another column's field is followed");
        quit(workspace, cx);
    });
}

/// The filter matches values too, so the same column can be in another place
/// in the next row. Where it was drawn is what says whether it was in view.
#[gpui::test]
fn the_row_panel_follows_a_field_the_filter_puts_elsewhere_in_the_next_row(
    cx: &mut TestAppContext,
) {
    use gpui::px;

    store::tests::with_home(|| {
        let row = |rest: &str| {
            let values: Vec<String> = (0..59).map(|at| format!("'{rest}' as c{at}")).collect();
            format!("select {}, 'match' as c59", values.join(", "))
        };
        let (workspace, cx) = launch_on_sqlite_holding(
            cx,
            &format!(
                "create table wide as {} union all {};",
                row("other"),
                row("match")
            ),
        );
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        let id = open_own_table(&workspace, cx, "wide");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 59);
        cx.update(|window, cx| {
            let search = workspace.read(cx).row_panel.search.focus_handle(cx);
            search.focus(window, cx);
        });
        cx.simulate_input("match");
        settle(cx);
        assert!(cx.debug_bounds("row-field-0").is_none(), "filtered out");
        focus_grid(&grid, cx);

        press(cx, "down");
        assert_eq!(ring_of(&grid, cx), Some((1, 59)));
        assert!(
            cx.debug_bounds("row-field-0").is_some(),
            "every field matches"
        );
        let field = cx.debug_bounds("row-field-59").unwrap();
        assert!(field.bottom() <= px(800.), "its field is followed");
        quit(workspace, cx);
    });
}
