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

/// A result that just fits gains a scrollbar as the inspector opens. Its
/// last cell must follow the moving edge on that frame, including handoff.
#[cfg(debug_assertions)]
#[gpui::test]
fn query_row_panel_keeps_the_last_column_in_view_throughout_the_slide(cx: &mut TestAppContext) {
    use gpui::{px, size};

    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite(cx);
        cx.update(|_, cx| cx.set_reduce_motion(false));
        cx.simulate_resize(size(px(1500.), px(900.)));
        run_in_front(
            &workspace,
            cx,
            "select 1 as a, 2 as b, 3 as c, 4 as d, 5 as e, 6 as f, 7 as g, 8 as h, 9 as i",
        );
        let grid = query_tab(&workspace, cx, |tab, _, _| tab.shown().1.clone());
        let track =
            |cx: &mut VisualTestContext| cx.debug_bounds("table-scrollbar-horizontal").unwrap();
        let last = |cx: &mut VisualTestContext| cx.debug_bounds("column-header-8").unwrap().right();
        let cells = grid.read_with(cx, |table, _| {
            (1..=9)
                .map(|i| table.col_width(i).unwrap())
                .sum::<gpui::Pixels>()
        });
        let inset = track(cx).left() + cells - last(cx);
        let slack = track(cx).size.width - cells;
        cx.simulate_resize(size(px(1500.) - slack + px(60.), px(900.)));
        settle(cx);
        let original = last(cx) + inset;
        let bottom = track(cx).bottom();
        let status = cx.debug_bounds("status-bar").unwrap();
        let scroll = grid.read_with(cx, |table, _| table.horizontal_scroll_handle.clone());
        assert_eq!(scroll.offset().x, px(0.));
        ring_on(&grid, cx, 0, 8);
        for ms in [40, 40, 40, 80, 250] {
            advance_motion(cx, ms);
            assert_eq!(cx.debug_bounds("row-panel-slide").is_some(), ms == 40);
            assert!(
                (last(cx) + inset - track(cx).right()).abs() <= px(1.),
                "selected cell tracks the panel"
            );
            assert_eq!(track(cx).bottom(), bottom);
            assert_eq!(cx.debug_bounds("status-bar"), Some(status));
        }
        assert!(scroll.offset().x < px(0.));
        grid.update(cx, |table, cx| table.clear_selection(cx));
        settle(cx);
        for ms in [40, 40, 40, 80] {
            advance_motion(cx, ms);
            assert_eq!(cx.debug_bounds("row-panel-slide").is_some(), ms == 40);
            let expected = original.min(track(cx).right());
            if expected == original {
                assert!(cx.debug_bounds("column-header-0").is_some());
            }
            assert!((last(cx) + inset - expected).abs() <= px(1.));
            assert_eq!(track(cx).bottom(), bottom);
            assert_eq!(cx.debug_bounds("status-bar"), Some(status));
        }
        assert_eq!(scroll.offset().x, px(0.));

        // No animation frame or pointer movement to finish the scroll.
        cx.update(|_, cx| cx.set_animations_enabled(false));
        ring_on(&grid, cx, 0, 8);
        assert!(cx.debug_bounds("row-panel-slide").is_none());
        assert!((last(cx) + inset - track(cx).right()).abs() <= px(1.));
        grid.update(cx, |table, cx| table.clear_selection(cx));
        settle(cx);
        assert!(cx.debug_bounds("row-panel-slide").is_none());
        assert!(cx.debug_bounds("column-header-0").is_some());
        assert_eq!(scroll.offset().x, px(0.));
        quit(workspace, cx);
    });
}
