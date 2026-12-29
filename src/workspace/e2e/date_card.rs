//! The calendar and time field under an input on a date or time.

use gpui::{Modifiers, point, px};

use super::*;
use crate::result_grid::NewValue;

/// `events (id, start, day, clock)` of one row, and one of NULLs.
fn launch_on_events(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
    launch_duckdb_seeded(
        cx,
        "",
        "mode = \"read-write\"",
        "CREATE TABLE events (id INTEGER PRIMARY KEY, start TIMESTAMP, day DATE, clock TIME); \
         INSERT INTO events VALUES \
         (1, '2024-02-29 12:34:56.5', '2024-02-29', '12:34:56'), (2, NULL, NULL, NULL);",
        "CREATE TABLE u (id INTEGER);",
    )
}

fn card_shows(cx: &mut VisualTestContext) -> bool {
    cx.debug_bounds("date-card").is_some()
}

/// Clicks 22 February 2024, a Thursday in the last week but one of the month,
/// which the calendar shows in weeks from Monday.
fn click_22_february(cx: &mut VisualTestContext) {
    let calendar = cx
        .debug_bounds("date-card-calendar")
        .expect("the calendar shows");
    let day = calendar.size.width / 7.;
    let at = point(calendar.left() + day * 3.5, calendar.bottom() - day * 1.5);
    cx.simulate_click(at, Modifiers::default());
    settle(cx);
}

/// Puts the keyboard in the time field, on its hours.
fn click_hours(cx: &mut VisualTestContext) {
    let time = cx.debug_bounds("date-card-time").expect("the time shows");
    let at = point(time.left() + px(12.), time.center().y);
    cx.simulate_click(at, Modifiers::default());
    settle(cx);
}

fn value(text: &str) -> Option<NewValue> {
    Some(NewValue::Value(text.to_string().into()))
}

/// A day clicked in the calendar goes into the cell's input, which keeps the
/// keyboard, and Enter writes it. The time field takes the keyboard, its Enter
/// writes too, and Escape there closes the card alone.
#[gpui::test]
fn a_date_cells_card_fills_its_input_and_enter_writes_it(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        let staged = |cx: &mut VisualTestContext, row: usize, col: usize| {
            grid.read_with(cx, |grid, _| {
                grid.delegate().pending_value(row, col).cloned()
            })
        };
        let edit = |cx: &mut VisualTestContext, row: usize, col: usize| {
            focus_grid(&grid, cx);
            ring_on(&grid, cx, row, col);
            cx.dispatch_action(crate::actions::EditCell);
            settle(cx);
        };
        let in_grid = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| grid.focus_handle(cx).is_focused(window))
        };

        // Opened and closed, nothing is staged.
        edit(cx, 0, 1);
        assert!(card_shows(cx));
        press(cx, "enter");
        assert!(!card_shows(cx));
        assert_eq!(staged(cx, 0, 1), None);

        edit(cx, 0, 1);
        click_22_february(cx);
        assert_eq!(staged(cx, 0, 1), None, "picked, not written");
        assert!(card_shows(cx));
        press(cx, "enter");
        assert_eq!(staged(cx, 0, 1), value("2024-02-22 12:34:56.500"));
        assert!(in_grid(cx));

        edit(cx, 0, 1);
        click_hours(cx);
        assert!(card_shows(cx), "the time field has the keyboard");
        cx.simulate_keystrokes("0 8");
        press(cx, "enter");
        assert_eq!(staged(cx, 0, 1), value("2024-02-22 08:34:56"));
        assert!(in_grid(cx) && !card_shows(cx));

        // Escape closes the card, then the edit. The text of the time picked
        // before goes with the edit.
        edit(cx, 0, 1);
        click_hours(cx);
        cx.simulate_keystrokes("up");
        press(cx, "escape");
        assert!(!card_shows(cx));
        assert!(!in_grid(cx), "the input stays open");
        press(cx, "escape");
        assert!(in_grid(cx));
        assert_eq!(staged(cx, 0, 1), value("2024-02-22 08:34:56"));

        // Typing moves the calendar, here to the month the click is in.
        edit(cx, 1, 2);
        cx.simulate_input("2024-02-01");
        settle(cx);
        click_22_february(cx);
        press(cx, "enter");
        assert_eq!(staged(cx, 1, 2), value("2024-02-22"));

        // A time alone has no calendar.
        edit(cx, 1, 3);
        assert!(cx.debug_bounds("date-card-calendar").is_none());
        click_hours(cx);
        cx.simulate_keystrokes("0 9 tab tab");
        settle(cx);
        assert!(!in_grid(cx), "tab past the seconds goes back to the text");
        cx.simulate_input("5");
        press(cx, "enter");
        assert_eq!(staged(cx, 1, 3), value("09:00:005"));
        quit(workspace, cx);
    });
}

/// `down` still writes the text and steps to the next row.
#[gpui::test]
fn down_in_a_date_cell_steps_to_the_next_row(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 2);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        click_22_february(cx);
        press(cx, "down");
        grid.read_with(cx, |grid, _| {
            let grid = grid.delegate();
            assert_eq!(grid.active(), Some((1, 2)));
            assert_eq!(grid.pending_value(0, 2).cloned(), value("2024-02-22"));
        });
        assert!(card_shows(cx), "the next cell's");
        quit(workspace, cx);
    });
}

#[gpui::test]
fn a_date_field_of_the_row_panel_has_the_card(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        let staged = |cx: &mut VisualTestContext| {
            grid.read_with(cx, |grid, _| grid.delegate().pending_value(0, 1).cloned())
        };
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 1);
        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let focus = |col: usize, cx: &mut VisualTestContext| {
            let input = row_panel_input(&workspace, cx, col);
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
        };
        let focused = |cx: &mut VisualTestContext| {
            let input = row_panel_input(&workspace, cx, 1);
            cx.update(|window, cx| input.focus_handle(cx).is_focused(window))
        };
        focus(1, cx);

        click_22_february(cx);
        assert!(focused(cx));
        assert_eq!(staged(cx), value("2024-02-22 12:34:56.500"), "at once");
        press(cx, "enter");
        assert_eq!(staged(cx), value("2024-02-22 12:34:56.500"));
        assert!(!card_shows(cx));

        // The field entered again has it back, and a time is staged as it
        // changes.
        focus(2, cx);
        focus(1, cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);
        assert_eq!(staged(cx), value("2024-02-22 08:34:56"));
        press(cx, "escape");
        assert!(!card_shows(cx) && focused(cx));
        quit(workspace, cx);
    });
}

#[gpui::test]
fn a_date_field_of_the_new_row_form_has_the_card(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        open_own_table(&workspace, cx, "events");
        cx.dispatch_action(crate::actions::NewRow);
        settle(cx);
        let sent = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                let form = workspace.profile().unwrap().session.insert_form.as_ref();
                let field = &form.expect("the form is open").fields[1];
                crate::session::insert_value(
                    field.nulled,
                    field.touched,
                    &field.input.read(cx).value(),
                )
            })
        };
        let input = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            form.unwrap().fields[1].input.clone()
        });
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);

        // With no day there is nothing to put a time in, so it waits.
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);
        assert_eq!(sent(cx), None);
        press(cx, "escape");
        assert!(!card_shows(cx));
        assert_eq!(sent(cx), None, "the form stays");

        cx.simulate_input("2024-02-01");
        settle(cx);
        click_22_february(cx);
        let waited = Some(Some("2024-02-22 08:00:00".into()));
        assert_eq!(sent(cx), waited, "the time that waited for a day");
        click_hours(cx);
        cx.simulate_keystrokes("0 7");
        press(cx, "enter");
        assert_eq!(sent(cx), Some(Some("2024-02-22 07:00:00".into())));
        assert!(!card_shows(cx));
        cx.update(|window, cx| assert!(input.focus_handle(cx).is_focused(window)));
        quit(workspace, cx);
    });
}

/// Now fills a cell of another year and moves the calendar to this month, so a
/// day picked next is one of this month's and keeps the time Now set.
#[gpui::test]
fn now_replaces_a_cells_value_and_the_calendar_follows(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 1);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        let now = || chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let before = now();
        let button = cx.debug_bounds("date-card-now").expect("the button shows");
        cx.simulate_click(button.center(), Modifiers::default());
        settle(cx);
        let after = now();

        // The second week shown, which is all of the month's own days.
        let calendar = cx.debug_bounds("date-card-calendar").unwrap();
        let day = calendar.size.width / 7.;
        let at = point(calendar.left() + day * 3.5, calendar.top() + day * 3.5);
        cx.simulate_click(at, Modifiers::default());
        settle(cx);
        press(cx, "enter");

        let staged = grid.read_with(cx, |grid, _| grid.delegate().pending_value(0, 1).cloned());
        let Some(NewValue::Value(staged)) = staged else {
            panic!("nothing staged");
        };
        let (month, time) = (&staged[..7], &staged[11..]);
        assert!(month == &before[..7] || month == &after[..7], "{staged}");
        // Unless midnight fell between the two readings.
        if before[..10] == after[..10] {
            assert!(
                (&before[11..]..=&after[11..]).contains(&time),
                "{before} {staged} {after}"
            );
        }
        quit(workspace, cx);
    });
}

/// The time field starts on midnight, so Enter there has to take it as shown.
/// A datetime with no day has nowhere to put a time and stays NULL.
#[gpui::test]
fn enter_in_the_time_field_of_a_null_takes_midnight(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        for (col, expected) in [(3, value("00:00:00")), (1, None)] {
            focus_grid(&grid, cx);
            ring_on(&grid, cx, 1, col);
            cx.dispatch_action(crate::actions::EditCell);
            settle(cx);
            click_hours(cx);
            press(cx, "enter");
            let staged =
                grid.read_with(cx, |grid, _| grid.delegate().pending_value(1, col).cloned());
            assert_eq!(staged, expected, "column {col}");
        }
        quit(workspace, cx);
    });
}

/// Pasted text is what a day is picked into, its offset and fraction kept, and
/// text the card cannot read is written as pasted.
#[gpui::test]
fn text_pasted_over_a_date_is_kept_but_for_what_is_picked(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        for (text, picks, expected) in [
            (
                "2024-02-01T07:08:09.25+02",
                true,
                "2024-02-22T07:08:09.25+02",
            ),
            ("infinity", false, "infinity"),
        ] {
            focus_grid(&grid, cx);
            ring_on(&grid, cx, 0, 1);
            cx.dispatch_action(crate::actions::EditCell);
            settle(cx);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.into()));
            cx.simulate_keystrokes("secondary-a secondary-v");
            settle(cx);
            if picks {
                click_22_february(cx);
            }
            press(cx, "enter");
            let staged = grid.read_with(cx, |grid, _| grid.delegate().pending_value(0, 1).cloned());
            assert_eq!(staged, value(expected));
        }
        quit(workspace, cx);
    });
}

/// Tab goes from field to field of the form, past the cards that open on the
/// way, and leaves nothing behind to insert.
#[gpui::test]
fn tab_walks_the_new_row_form_past_its_date_cards(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        open_own_table(&workspace, cx, "events");
        cx.dispatch_action(crate::actions::NewRow);
        settle(cx);
        let inputs: Vec<_> = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            let fields = &form.expect("the form is open").fields;
            fields.iter().map(|field| field.input.clone()).collect()
        });
        cx.update(|window, cx| inputs[0].update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        let mut reached = vec![0];
        for _ in 0..20 {
            cx.simulate_keystrokes("tab");
            settle(cx);
            let on = cx.update(|window, cx| {
                inputs
                    .iter()
                    .position(|input| input.focus_handle(cx).is_focused(window))
            });
            if let Some(on) = on.filter(|on| reached.last() != Some(on)) {
                reached.push(on);
            }
        }
        assert_eq!(reached.get(..4), Some(&[0, 1, 2, 3][..]), "{reached:?}");
        workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            assert!(form.unwrap().fields.iter().all(|field| !field.touched));
        });
        quit(workspace, cx);
    });
}

/// A key the table has a use for does nothing in the time field: the ring, the
/// edit and the keyboard stay where they are.
#[gpui::test]
fn the_tables_keys_do_not_leave_the_time_field(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 1);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("1,2".into()));
        for key in [
            "end",
            "pagedown",
            "home",
            "pageup",
            "secondary-backspace",
            "secondary-c",
            "secondary-v",
        ] {
            press(cx, key);
            grid.read_with(cx, |grid, _| {
                let grid = grid.delegate();
                assert_eq!(grid.active(), Some((0, 1)), "{key}");
                assert_eq!(grid.pending_count(), 0, "{key}");
            });
            assert!(card_shows(cx), "{key}");
            assert_eq!(front_dialog(&workspace, cx), None, "{key}");
        }
        press(cx, "enter");
        grid.read_with(cx, |grid, _| {
            let staged = grid.delegate().pending_value(0, 1).cloned();
            assert_eq!(staged, value("2024-02-29 08:34:56"));
        });
        quit(workspace, cx);
    });
}

/// A time set on a NULL datetime waits for its day, through Enter and through
/// the day being typed.
#[gpui::test]
fn a_time_set_before_its_day_is_not_lost(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        let staged = |cx: &mut VisualTestContext| {
            grid.read_with(cx, |grid, _| grid.delegate().pending_value(1, 1).cloned())
        };
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 1, 1);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        press(cx, "enter");
        assert!(card_shows(cx), "it has no day to go with yet");
        assert_eq!(staged(cx), None);

        cx.simulate_keystrokes("tab tab");
        settle(cx);
        // A digit corrected, which reads as no day and then as another.
        cx.simulate_input("2024-02-01");
        settle(cx);
        press(cx, "backspace");
        cx.simulate_input("2");
        settle(cx);
        press(cx, "enter");
        assert_eq!(staged(cx), value("2024-02-02 08:00:00"));

        // A time typed after the day is the one meant.
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        press(cx, "secondary-a");
        press(cx, "backspace");
        click_hours(cx);
        cx.simulate_keystrokes("0 9 tab tab");
        settle(cx);
        cx.simulate_input("2024-02-01 07:30");
        press(cx, "enter");
        assert_eq!(staged(cx), value("2024-02-01 07:30"));

        // Over text that is no day, it waits as well.
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        press(cx, "secondary-a");
        cx.simulate_input("infinity");
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        press(cx, "enter");
        assert!(card_shows(cx));
        quit(workspace, cx);
    });
}

/// A time the connection's mode refuses is staged once the mode allows it and
/// the field is left, as typed text is.
#[gpui::test]
fn a_time_refused_by_the_mode_is_staged_as_the_field_is_left(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        // Blurs are raised only in an active window.
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        let staged = |cx: &mut VisualTestContext| {
            grid.read_with(cx, |grid, _| grid.delegate().pending_value(0, 1).cloned())
        };
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 1);
        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let focus = |col: usize, cx: &mut VisualTestContext| {
            let input = row_panel_input(&workspace, cx, col);
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
        };
        focus(1, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_mode(crate::sql::Mode::ReadOnly, cx)
        });
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0");
        settle(cx);
        assert_eq!(staged(cx), None);
        workspace.update(cx, |workspace, cx| workspace.approve_pending_run(cx));
        for _ in 0..3 {
            settle(cx);
        }
        focus(2, cx);
        assert_eq!(staged(cx), value("2024-02-29 00:34:56"));

        // The digit that completes the hour is the time field's too.
        focus(1, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_mode(crate::sql::Mode::ReadOnly, cx)
        });
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("1");
        settle(cx);
        assert!(in_dialog(&workspace, cx));
        workspace.update(cx, |workspace, cx| workspace.approve_pending_run(cx));
        for _ in 0..3 {
            settle(cx);
        }
        cx.simulate_keystrokes("8");
        settle(cx);
        let text = row_panel_input(&workspace, cx, 1).read_with(cx, |input, _| input.value());
        assert_eq!(text, "2024-02-29 18:34:56");
        assert_eq!(staged(cx), value("2024-02-29 18:34:56"));
        quit(workspace, cx);
    });
}

/// Scrolled out of its panel the card is not drawn, and a window whose focus
/// is not drawn has no working key.
#[gpui::test]
fn a_time_field_scrolled_out_of_sight_gives_the_keyboard_back(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let columns: String = (0..40).map(|n| format!(", c{n} INTEGER")).collect();
        let (workspace, cx) = launch_duckdb_seeded(
            cx,
            "",
            "mode = \"read-write\"",
            &format!("CREATE TABLE wide (id INTEGER PRIMARY KEY, moment TIMESTAMP{columns});"),
            "CREATE TABLE u (id INTEGER);",
        );
        open_own_table(&workspace, cx, "wide");
        cx.dispatch_action(crate::actions::NewRow);
        settle(cx);
        let input = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            form.unwrap().fields[1].input.clone()
        });
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        click_hours(cx);
        let card = cx.debug_bounds("date-card").unwrap();
        cx.simulate_event(gpui::ScrollWheelEvent {
            // Below the card, which keeps the wheel to itself.
            position: point(card.center().x, card.bottom() + px(60.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-900.))),
            ..Default::default()
        });
        for _ in 0..30 {
            settle(cx);
        }
        assert!(!card_shows(cx), "scrolled away");
        cx.update(|window, cx| assert!(input.focus_handle(cx).is_focused(window)));
        quit(workspace, cx);
    });
}

/// The same day typed under a waiting time in the other two places, and left
/// for another field there.
#[gpui::test]
fn a_typed_day_takes_the_waiting_time_in_the_panel_and_the_form(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 1, 1);
        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let input = row_panel_input(&workspace, cx, 1);
        let other = row_panel_input(&workspace, cx, 2);
        for leave_by_enter in [true, false] {
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
            press(cx, "secondary-a");
            press(cx, "backspace");
            click_hours(cx);
            cx.simulate_keystrokes("0 8");
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
            let day = if leave_by_enter {
                "2024-02-01"
            } else {
                "2024-02-03"
            };
            cx.simulate_input(day);
            settle(cx);
            match leave_by_enter {
                true => press(cx, "enter"),
                false => {
                    cx.update(|window, cx| other.update(cx, |input, cx| input.focus(window, cx)));
                    settle(cx);
                }
            }
            let full = format!("{day} 08:00:00");
            grid.read_with(cx, |grid, _| {
                let staged = grid.delegate().pending_value(1, 1).cloned();
                assert_eq!(staged, value(&full));
            });
            assert_eq!(input.read_with(cx, |input, _| input.value()), full);
        }

        cx.dispatch_action(crate::actions::NewRow);
        settle(cx);
        let inputs = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            let fields = &form.unwrap().fields;
            [fields[1].input.clone(), fields[2].input.clone()]
        });
        for leave_by_enter in [true, false] {
            let focus = |at: usize, cx: &mut VisualTestContext| {
                cx.update(|window, cx| inputs[at].update(cx, |input, cx| input.focus(window, cx)));
                settle(cx);
            };
            focus(0, cx);
            press(cx, "secondary-a");
            press(cx, "backspace");
            click_hours(cx);
            cx.simulate_keystrokes("0 8");
            focus(0, cx);
            cx.simulate_input("2024-02-01");
            settle(cx);
            match leave_by_enter {
                true => press(cx, "enter"),
                false => focus(1, cx),
            }
            let text = inputs[0].read_with(cx, |input, _| input.value());
            assert_eq!(text, "2024-02-01 08:00:00", "enter: {leave_by_enter}");
        }
        quit(workspace, cx);
    });
}

/// A time left waiting in the panel is not for a day the grid is given.
#[gpui::test]
fn a_waiting_time_is_not_added_to_a_day_set_in_the_grid(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 1, 1);
        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let input = row_panel_input(&workspace, cx, 1);
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);

        focus_grid(&grid, cx);
        ring_on(&grid, cx, 1, 1);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        cx.simulate_input("2024-02-01");
        press(cx, "enter");
        ring_on(&grid, cx, 0, 1);
        settle(cx);
        grid.read_with(cx, |grid, _| {
            let staged = grid.delegate().pending_value(1, 1).cloned();
            assert_eq!(staged, value("2024-02-01"));
        });
        quit(workspace, cx);
    });
}

/// The mode prompt declined leaves the time picked, in a cell and in the
/// panel, and asks no second time.
#[gpui::test]
fn a_declined_mode_prompt_keeps_the_time(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 1);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_mode(crate::sql::Mode::ReadOnly, cx)
        });
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        press(cx, "enter");
        assert!(in_dialog(&workspace, cx));
        press(cx, "escape");
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), None);
        press(cx, "enter");
        assert!(in_dialog(&workspace, cx), "enter commits the same edit");
        workspace.update(cx, |workspace, cx| workspace.approve_pending_run(cx));
        settle(cx);
        grid.read_with(cx, |grid, _| {
            let staged = grid.delegate().pending_value(0, 1).cloned();
            assert_eq!(staged, value("2024-02-29 08:34:56"));
        });

        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let input = row_panel_input(&workspace, cx, 1);
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        workspace.update(cx, |workspace, cx| {
            workspace.set_mode(crate::sql::Mode::ReadOnly, cx)
        });
        settle(cx);
        click_hours(cx);
        cx.simulate_keystrokes("1");
        settle(cx);
        assert!(in_dialog(&workspace, cx));
        press(cx, "escape");
        for _ in 0..3 {
            settle(cx);
        }
        assert_eq!(front_dialog(&workspace, cx), None, "asked once");
        let text = input.read_with(cx, |input, _| input.value());
        assert_eq!(text, "2024-02-29 01:34:56");
        quit(workspace, cx);
    });
}

/// A waiting time is given up with the card put away over a typed day, and
/// with the value replaced by NULL. Neither comes back as the field is entered
/// again or given another day.
#[gpui::test]
fn a_waiting_time_given_up_does_not_come_back(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_events(cx);
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "events");
        let grid = relation_grid(&workspace, cx, id);
        let staged = |cx: &mut VisualTestContext| {
            grid.read_with(cx, |grid, _| grid.delegate().pending_value(1, 1).cloned())
        };
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 1, 1);
        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let enter = |col: usize, cx: &mut VisualTestContext| {
            let input = row_panel_input(&workspace, cx, col);
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
        };
        enter(1, cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        enter(1, cx);
        cx.simulate_input("2024-02-01");
        settle(cx);
        press(cx, "escape");
        for _ in 0..2 {
            enter(2, cx);
            assert_eq!(staged(cx), value("2024-02-01"));
            enter(1, cx);
        }

        press(cx, "secondary-a");
        press(cx, "backspace");
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.stage_row_field(1, 1, NewValue::Null, window, cx)
        });
        enter(1, cx);
        cx.simulate_input("2024-02-03");
        settle(cx);
        enter(2, cx);
        assert_eq!(staged(cx), value("2024-02-03"));

        // Nor over text with no day to read.
        let stage = |text: &str, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.stage_row_field(1, 1, value(text).unwrap(), window, cx)
            });
            settle(cx);
        };
        stage("infinity", cx);
        enter(1, cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);
        stage("-infinity", cx);
        let calendar = cx.debug_bounds("date-card-calendar").unwrap();
        cx.simulate_click(calendar.center(), Modifiers::default());
        settle(cx);
        let Some(NewValue::Value(text)) = staged(cx) else {
            panic!("nothing staged");
        };
        assert!(text.ends_with(" 00:00:00"), "{text}");

        cx.dispatch_action(crate::actions::NewRow);
        settle(cx);
        let input = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            form.unwrap().fields[1].input.clone()
        });
        let enter = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
        };
        enter(cx);
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_insert_null(1, window, cx)
        });
        enter(cx);
        cx.simulate_input("2024-02-03");
        settle(cx);
        press(cx, "enter");
        assert_eq!(input.read_with(cx, |input, _| input.value()), "2024-02-03");

        // Nor to a day picked with the keyboard never having left the field.
        press(cx, "secondary-a");
        press(cx, "backspace");
        click_hours(cx);
        cx.simulate_keystrokes("0 8");
        settle(cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_insert_null(1, window, cx)
        });
        settle(cx);
        let calendar = cx.debug_bounds("date-card-calendar").unwrap();
        cx.simulate_click(calendar.center(), Modifiers::default());
        settle(cx);
        let text = input.read_with(cx, |input, _| input.value());
        assert!(text.ends_with(" 00:00:00"), "{text}");
        quit(workspace, cx);
    });
}
