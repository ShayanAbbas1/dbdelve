//! The larger editor for a text or JSON value.

use super::*;
use crate::{
    actions::{EditCell, EditText, ImportRows},
    result_grid::NewValue,
};

const EDITOR: Option<&str> = Some("text-editor");

/// `notes (id, body, doc, n)`: a body of two lines with a document, a plain
/// one with none, and a body past what the editor opens.
fn launch_on_notes(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
    launch_duckdb_seeded(
        cx,
        "",
        "mode = \"read-write\"",
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body VARCHAR, doc VARCHAR, n INTEGER); \
         INSERT INTO notes VALUES (1, 'one' || chr(10) || 'two', '{\"a\":1}', 5), \
         (2, 'short', NULL, 6), (3, repeat('x', 1048577), NULL, 7);",
        "CREATE TABLE u (id INTEGER);",
    )
}

fn open_notes(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Grid {
    cx.update(|window, _| window.activate_window());
    let id = open_own_table(workspace, cx, "notes");
    let grid = relation_grid(workspace, cx, id);
    focus_grid(&grid, cx);
    grid
}

/// Moves to the cell and runs `action` on it.
fn on_cell(
    grid: &Grid,
    cx: &mut VisualTestContext,
    (row, col): (usize, usize),
    action: impl gpui::Action,
) {
    focus_grid(grid, cx);
    ring_on(grid, cx, row, col);
    cx.dispatch_action(action);
    settle(cx);
}

/// What the editor holds, which has to have the keyboard.
fn text(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
    let editor = workspace.read_with(cx, |workspace, _| {
        workspace
            .text_editor_in_front()
            .expect("the editor is open")
            .editor
            .clone()
    });
    cx.update(|window, cx| {
        assert!(editor.focus_handle(cx).is_focused(window));
        editor.read(cx).value().to_string()
    })
}

/// Types over all of the editor's text.
fn retype(cx: &mut VisualTestContext, text: &str) {
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input(text);
    settle(cx);
}

fn staged(grid: &Grid, cx: &mut VisualTestContext, row: usize, col: usize) -> Option<NewValue> {
    grid.read_with(cx, |grid, _| {
        grid.delegate().pending_value(row, col).cloned()
    })
}

fn pending(grid: &Grid, cx: &mut VisualTestContext) -> usize {
    grid.read_with(cx, |grid, _| grid.delegate().pending_count())
}

fn value(text: &str) -> Option<NewValue> {
    Some(NewValue::Value(text.to_string().into()))
}

fn in_grid(grid: &Grid, cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| grid.focus_handle(cx).is_focused(window))
}

/// Opens the row panel's inputs and puts the keyboard in one.
fn in_panel(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
    col: usize,
) -> Entity<gpui_component::input::TextareaState> {
    cx.simulate_keystrokes("secondary-k r");
    settle(cx);
    press(cx, "secondary-shift-e");
    let input = row_panel_input(workspace, cx, col);
    cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
    settle(cx);
    input
}

/// A cell's own input is one line and drops the breaks, so Enter over an
/// untouched value used to write it without them.
#[gpui::test]
fn a_value_of_several_lines_opens_in_the_editor_and_unchanged_stages_nothing(
    cx: &mut TestAppContext,
) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);

        on_cell(&grid, cx, (0, 1), EditCell);
        assert_eq!(front_dialog(&workspace, cx), EDITOR);
        assert_eq!(text(&workspace, cx), "one\ntwo");
        press(cx, "secondary-enter");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert!(in_grid(&grid, cx));
        assert_eq!(pending(&grid, cx), 0);

        // Stepping into it from the cell below only takes the ring there.
        on_cell(&grid, cx, (1, 1), EditCell);
        press(cx, "up");
        assert_eq!(ring_of(&grid, cx), Some((0, 1)));
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(pending(&grid, cx), 0);

        // Enter is a line break here, and Escape drops the text.
        on_cell(&grid, cx, (0, 1), EditCell);
        cx.simulate_keystrokes("secondary-a right enter");
        cx.simulate_input("three");
        settle(cx);
        assert_eq!(text(&workspace, cx), "one\ntwo\nthree");
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert!(in_grid(&grid, cx));
        assert_eq!(pending(&grid, cx), 0);
        quit(workspace, cx);
    });
}

#[gpui::test]
fn text_saved_from_the_editor_is_staged_and_applied_with_its_line_breaks(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);

        // It opens with what the cell's input holds, and hands back to it.
        on_cell(&grid, cx, (1, 1), EditCell);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("typed");
        press(cx, "secondary-e");
        assert_eq!(text(&workspace, cx), "typed");
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert!(!in_grid(&grid, cx), "the cell's input has the keyboard");
        press(cx, "secondary-e");
        assert_eq!(text(&workspace, cx), "typed");
        cx.simulate_keystrokes("secondary-a right enter");
        cx.simulate_input("again");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("typed\nagain"));
        assert!(in_grid(&grid, cx));

        // Opened again it is the staged text, and unchanged it stays that.
        on_cell(&grid, cx, (1, 1), EditCell);
        assert_eq!(text(&workspace, cx), "typed\nagain");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("typed\nagain"));
        assert_eq!(pending(&grid, cx), 1);

        // A NULL left alone stays one.
        on_cell(&grid, cx, (1, 2), EditText);
        assert_eq!(text(&workspace, cx), "");
        press(cx, "secondary-enter");
        assert_eq!(pending(&grid, cx), 1);

        // The statement under review carries the text as it was typed.
        cx.dispatch_action(crate::actions::ApplyEdits);
        settle(cx);
        let review = front_review_sql(&workspace, cx).expect("a review");
        assert!(review.contains("'typed\nagain'"), "{review}");
        workspace.update(cx, |workspace, cx| workspace.run_apply_review(cx));
        settle(cx);
        assert_eq!(pending(&grid, cx), 0);
        assert_eq!(cell_of(&grid, cx, 1, 1).as_deref(), Some("typed\nagain"));
        quit(workspace, cx);
    });
}

/// A text column's JSON is told by its value. What is not JSON is marked, and
/// is still the value.
#[gpui::test]
fn json_is_marked_where_it_breaks_and_formatted_only_when_asked(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        let marked = |cx: &mut VisualTestContext| {
            let shown = cx.debug_bounds("text-editor-problem").is_some();
            workspace.read_with(cx, |workspace, _| {
                let open = workspace.text_editor_in_front().unwrap();
                assert_eq!(open.problem.is_some(), shown);
            });
            shown
        };

        on_cell(&grid, cx, (0, 2), EditText);
        retype(cx, "  1");
        press(cx, "enter");
        assert_eq!(text(&workspace, cx), "  1\n  ", "JSON keeps the indent");
        press(cx, "escape");

        on_cell(&grid, cx, (0, 2), EditText);
        assert_eq!(text(&workspace, cx), "{\"a\":1}", "as it is stored");
        assert!(!marked(cx));
        click_selector(cx, "text-editor-format");
        assert_eq!(text(&workspace, cx), "{\n  \"a\": 1\n}");
        press(cx, "secondary-z");
        assert_eq!(text(&workspace, cx), "{\"a\":1}");
        press(cx, "secondary-shift-f");
        assert_eq!(text(&workspace, cx), "{\n  \"a\": 1\n}");

        // Pasted, since typing pairs the brackets.
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("{\"a\": x}".into()));
        cx.simulate_keystrokes("secondary-a secondary-v");
        settle(cx);
        assert!(marked(cx));
        press(cx, "secondary-shift-f");
        assert_eq!(text(&workspace, cx), "{\"a\": x}", "nothing to format");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 0, 2), value("{\"a\": x}"));

        // Plain text has no Format, and no indent: that would be stored, on
        // an empty line unseen.
        on_cell(&grid, cx, (1, 1), EditText);
        assert!(cx.debug_bounds("text-editor-format").is_none());
        retype(cx, "  a");
        press(cx, "enter");
        press(cx, "enter");
        cx.simulate_input("b");
        assert_eq!(text(&workspace, cx), "  a\n\nb");
        quit(workspace, cx);
    });
}

#[gpui::test]
fn the_row_panels_field_opens_the_editor_and_gets_its_text_back(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        ring_on(&grid, cx, 1, 1);
        let mut input = in_panel(&workspace, cx, 1);
        let holds = |cx: &mut VisualTestContext, input: &Entity<_>| {
            cx.update(|window, cx| {
                assert!(input.focus_handle(cx).is_focused(window));
                let input: &gpui_component::input::TextareaState = input.read(cx);
                input.value().to_string()
            })
        };

        // Typed and not staged: opening the editor over it stages nothing.
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("typed");
        press(cx, "secondary-e");
        assert_eq!(text(&workspace, cx), "typed");
        assert_eq!(pending(&grid, cx), 0);
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(holds(cx, &input), "typed");
        assert_eq!(pending(&grid, cx), 0);

        // The panel builds its fields again as its tab comes back.
        press(cx, "secondary-e");
        cx.dispatch_action(crate::actions::NewQuery);
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), None);
        press(cx, "ctrl-shift-tab");
        press(cx, "escape");
        input = row_panel_input(&workspace, cx, 1);
        assert_eq!(holds(cx, &input), "typed");
        assert_eq!(pending(&grid, cx), 0);
        // The next Escape is the field's, as it was.
        press(cx, "escape");
        assert_eq!(pending(&grid, cx), 0);

        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        click_selector(cx, "edit-row-text-1");
        retype(cx, "saved");
        click_selector(cx, "text-editor-save");
        assert_eq!(staged(&grid, cx, 1, 1), value("saved"));
        assert_eq!(holds(cx, &input), "saved");

        // Staged from the grid, the field shows it and does not write its own
        // text back as it is left.
        on_cell(&grid, cx, (1, 1), EditText);
        assert_eq!(text(&workspace, cx), "saved");
        retype(cx, "from the grid");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("from the grid"));
        let shown = input.read_with(cx, |input, _| input.value());
        assert_eq!(shown, "from the grid");
        quit(workspace, cx);
    });
}

#[gpui::test]
fn the_new_row_forms_field_opens_the_editor_and_escape_leaves_the_form(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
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

        // Closed without a change the column is still left out.
        press(cx, "secondary-e");
        assert_eq!(front_dialog(&workspace, cx), EDITOR);
        press(cx, "secondary-enter");
        assert_eq!(sent(cx), None);
        press(cx, "secondary-e");
        retype(cx, "dropped");
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(sent(cx), None, "and the form stays");

        click_selector(cx, "insert-text-1");
        cx.simulate_input("one");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("two");
        settle(cx);
        press(cx, "secondary-enter");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(sent(cx), Some(Some("one\ntwo".into())));
        cx.update(|window, cx| assert!(input.focus_handle(cx).is_focused(window)));
        press(cx, "escape");
        workspace.read_with(cx, |workspace, _| {
            let session = &workspace.profile().unwrap().session;
            assert!(session.insert_form.is_none());
        });

        // A form opened on another tab takes the place of this one.
        let form_gone = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let session = &mut workspace.profile_mut().unwrap().session;
                session.insert_form = None;
                cx.notify();
            });
            settle(cx);
        };
        for typed in [false, true] {
            focus_grid(&grid, cx);
            cx.dispatch_action(crate::actions::NewRow);
            settle(cx);
            click_selector(cx, "insert-text-1");
            if typed {
                cx.simulate_input("kept");
            }
            form_gone(cx);
            assert_eq!(front_dialog(&workspace, cx).is_some(), typed);
        }
        press(cx, "secondary-enter");
        assert_eq!(text(&workspace, cx), "kept");
        assert!(shown_notice(&workspace, cx).unwrap().contains("not saved"));
        quit(workspace, cx);
    });
}

/// The mode asked for over the editor: declined, the text is still there to
/// save; allowed, it is saved without being asked for again.
#[gpui::test]
fn a_save_the_mode_refuses_keeps_the_text(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        let read_only = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                workspace.set_mode(crate::sql::Mode::ReadOnly, cx)
            });
            settle(cx);
        };
        on_cell(&grid, cx, (1, 1), EditText);
        retype(cx, "kept");
        read_only(cx);
        press(cx, "secondary-enter");
        assert_eq!(front_dialog(&workspace, cx), Some("pending-run"));
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), EDITOR);
        assert_eq!(text(&workspace, cx), "kept");
        assert_eq!(pending(&grid, cx), 0);

        press(cx, "secondary-enter");
        workspace.update(cx, |workspace, cx| workspace.approve_pending_run(cx));
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(staged(&grid, cx, 1, 1), value("kept"));
        assert!(in_grid(&grid, cx));

        // The same from the panel, whose field is not left with other text.
        let input = in_panel(&workspace, cx, 1);
        press(cx, "secondary-e");
        retype(cx, "panel");
        read_only(cx);
        press(cx, "secondary-enter");
        press(cx, "escape");
        assert_eq!(text(&workspace, cx), "panel");
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(staged(&grid, cx, 1, 1), value("kept"));
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).value(), "kept");
            assert!(input.focus_handle(cx).is_focused(window));
        });
        quit(workspace, cx);
    });
}

/// Taking the keyboard out of the row is not leaving it: only the user's own
/// move to another row sends what was saved.
#[gpui::test]
fn in_row_mode_the_editor_sends_nothing_until_the_row_is_left(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite_holding(cx, COUNTED_BIRDS);
        cx.update(|window, _| window.activate_window());
        let (id, grid) = open_in_row_mode(&workspace, cx);
        let name = || on_disk("select name from birds where id = 1").unwrap();
        let before = name();

        on_cell(&grid, cx, (0, 1), EditText);
        retype(cx, "robin");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("red");
        settle(cx);
        assert_eq!(name(), before);
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 0, 1), value("robin\nred"));
        assert_eq!(name(), before);

        on_cell(&grid, cx, (0, 1), EditText);
        press(cx, "escape");
        assert_eq!(name(), before);
        press(cx, "down");
        settle(cx);
        assert_eq!(name(), "robin\nred");

        // Closing the tab sends the row first, and still asks about the text.
        stage(&grid, cx, 0, 2, NewValue::Value("7".into()));
        on_cell(&grid, cx, (0, 1), EditText);
        retype(cx, "unsaved");
        close(&workspace, cx, Tab::Object(id));
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), Some("discard"));
        assert_eq!(
            on_disk("select n from birds where id = 1").as_deref(),
            Some("7")
        );
        press(cx, "escape");
        assert_eq!(text(&workspace, cx), "unsaved");
        quit(workspace, cx);
    });
}

/// The table's keys, Run, Apply and the palette are all bound where the editor
/// has the keyboard, and none of them may act on what it covers.
#[gpui::test]
fn keys_pressed_in_the_editor_do_not_reach_what_it_covers(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        stage(&grid, cx, 0, 3, NewValue::Value("9".into()));
        on_cell(&grid, cx, (1, 1), EditText);
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("a\nb".into()));
        cx.simulate_keystrokes("secondary-a secondary-v");
        cx.simulate_keystrokes("end pagedown pageup home tab");
        for keys in [
            "secondary-s",
            "secondary-r",
            "secondary-w",
            "secondary-e",
            "secondary-shift-enter",
            "secondary-shift-e",
            "secondary-shift-i",
            "secondary-shift-j",
            "secondary-shift-m",
            "secondary-shift-d",
            "secondary-shift-o",
            "secondary-j",
            "secondary-k w",
            "secondary-k s",
            "secondary-k right",
            "secondary-p",
            "secondary-shift-p",
            "secondary-f",
            "secondary-,",
        ] {
            press(cx, keys);
            assert_eq!(front_dialog(&workspace, cx), EDITOR, "{keys}");
            workspace.read_with(cx, |workspace, _| {
                assert!(workspace.palette.is_none(), "{keys}");
                assert!(!workspace.settings_open, "{keys}");
            });
        }
        cx.dispatch_action(ImportRows);
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), EDITOR);
        // Nor with another dialog over the editor.
        cx.dispatch_action(crate::actions::About);
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), Some("about"));
        press(cx, "secondary-shift-p");
        workspace.read_with(cx, |workspace, _| assert!(workspace.palette.is_none()));
        press(cx, "escape");
        assert_eq!(front_dialog(&workspace, cx), EDITOR);
        // At the end of the text the arrow must not go on to Cancel.
        press(cx, "right");
        press(cx, "space");
        assert_eq!(ring_of(&grid, cx), Some((1, 1)));
        assert_eq!(pending(&grid, cx), 1);
        assert!(text(&workspace, cx).contains("a\n"));
        press(cx, "escape");
        assert!(in_grid(&grid, cx));
        assert_eq!(pending(&grid, cx), 1);
        quit(workspace, cx);
    });
}

#[gpui::test]
fn only_text_the_editor_can_hold_is_opened(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        on_cell(&grid, cx, (0, 3), EditText);
        assert_eq!(front_dialog(&workspace, cx), None, "a number");
        on_cell(&grid, cx, (2, 1), EditText);
        assert_eq!(front_dialog(&workspace, cx), None, "past the limit");
        assert!(shown_notice(&workspace, cx).unwrap().contains("too large"));
        assert_eq!(pending(&grid, cx), 0);
        quit(workspace, cx);
    });
}

#[gpui::test]
fn an_open_text_cell_has_a_button_for_the_editor(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        // Few and narrow columns: a grid that scrolls to the cell moves the
        // button from under the click.
        let (workspace, cx) = launch_on_sqlite_holding(cx, BIRDS);
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "birds");
        let grid = relation_grid(&workspace, cx, id);
        on_cell(&grid, cx, (1, 0), EditCell);
        assert!(cx.debug_bounds("edit-cell-text").is_none(), "a number");
        press(cx, "escape");
        on_cell(&grid, cx, (1, 1), EditCell);
        click_selector(cx, "edit-cell-text");
        assert_eq!(text(&workspace, cx), "tit");
        click_selector(cx, "text-editor-cancel");
        assert_eq!(front_dialog(&workspace, cx), None);
        assert!(!in_grid(&grid, cx), "back in the cell's input");
        assert_eq!(pending(&grid, cx), 0);
        quit(workspace, cx);
    });
}

/// Line breaks and other characters an input could tidy up are part of the
/// value: they stay where nothing was typed over them.
#[gpui::test]
fn windows_line_breaks_and_control_characters_survive_an_edit(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite_holding(
            cx,
            "create table birds (id integer primary key, name text not null, n integer); \
             insert into birds values \
             (1, 'a' || char(13, 10, 9) || 'b' || char(13) || 'c', 'a' || char(10) || 'b');",
        );
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "birds");
        let grid = relation_grid(&workspace, cx, id);
        on_cell(&grid, cx, (0, 1), EditCell);
        assert_eq!(text(&workspace, cx), "a\r\n\tb\rc");
        press(cx, "secondary-enter");
        assert_eq!(pending(&grid, cx), 0);
        on_cell(&grid, cx, (0, 1), EditCell);
        cx.simulate_keystrokes("secondary-a right");
        cx.simulate_input("d");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 0, 1), value("a\r\n\tb\rcd"));

        // A column of any type can hold text, and its line breaks.
        on_cell(&grid, cx, (0, 2), EditCell);
        assert_eq!(text(&workspace, cx), "a\nb");
        quit(workspace, cx);
    });
}

/// The tab in front, and what it is asked on the way out.
fn close(workspace: &Entity<Workspace>, cx: &mut VisualTestContext, tab: Tab) {
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.ask_before_close(tab, window, cx)
    });
    settle(cx);
}

/// Each tab keeps its own editor, and closing a tab asks before its text goes,
/// in front or not.
#[gpui::test]
fn two_tabs_keep_their_text_and_a_close_asks_first(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_duckdb_seeded(
            cx,
            "",
            "mode = \"read-write\"",
            "CREATE TABLE a (id INTEGER PRIMARY KEY, body VARCHAR); INSERT INTO a VALUES (1, 'a'); \
             CREATE TABLE b (id INTEGER PRIMARY KEY, body VARCHAR); INSERT INTO b VALUES (1, 'b');",
            "CREATE TABLE u (id INTEGER);",
        );
        cx.update(|window, _| window.activate_window());
        let open = |cx: &mut VisualTestContext, table: &str, typed: &str| {
            let id = open_own_table(&workspace, cx, table);
            let grid = relation_grid(&workspace, cx, id);
            on_cell(&grid, cx, (0, 1), EditText);
            retype(cx, typed);
            Tab::Object(id)
        };
        // Untouched, the editor is no reason to ask.
        let id = open_own_table(&workspace, cx, "a");
        let grid = relation_grid(&workspace, cx, id);
        on_cell(&grid, cx, (0, 1), EditText);
        close(&workspace, cx, Tab::Object(id));
        assert_eq!(front_dialog(&workspace, cx), None);

        let first = open(cx, "a", "text of a");
        let second = open(cx, "b", "text of b");
        let front = |cx: &mut VisualTestContext, tab: Tab| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.activate_tab(tab, window, cx)
            });
            settle(cx);
        };
        front(cx, first);
        assert_eq!(text(&workspace, cx), "text of a");
        front(cx, second);
        assert_eq!(text(&workspace, cx), "text of b");

        // A palette opened on a tab without one does not come along.
        cx.dispatch_action(crate::actions::NewQuery);
        settle(cx);
        press(cx, "secondary-shift-p");
        workspace.read_with(cx, |workspace, _| assert!(workspace.palette.is_some()));
        front(cx, second);
        workspace.read_with(cx, |workspace, _| assert!(workspace.palette.is_none()));
        assert_eq!(text(&workspace, cx), "text of b");

        // Nor do the settings, which would be left open behind it.
        cx.dispatch_action(crate::actions::NewQuery);
        settle(cx);
        press(cx, "secondary-,");
        workspace.read_with(cx, |workspace, _| assert!(workspace.settings_open));
        front(cx, second);
        workspace.read_with(cx, |workspace, _| assert!(!workspace.settings_open));
        assert_eq!(text(&workspace, cx), "text of b");

        // Cancelled, nothing is lost.
        let question = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                let session = &workspace.profile().unwrap().session;
                let pending = session.pending_discard.as_ref().unwrap();
                workspace.discard_question(pending, cx).1
            })
        };
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_tabs(vec![first, second], window, cx)
        });
        settle(cx);
        assert_eq!(
            question(cx),
            "2 tabs have unsaved text or cell edits. Closing them discards them."
        );
        press(cx, "escape");
        close(&workspace, cx, second);
        assert_eq!(front_dialog(&workspace, cx), Some("discard"));
        assert_eq!(
            question(cx),
            "This tab has unsaved text or cell edits. Closing it discards them."
        );
        press(cx, "escape");
        assert_eq!(text(&workspace, cx), "text of b");

        // The one behind, then the one in front.
        for tab in [first, second] {
            close(&workspace, cx, tab);
            assert_eq!(front_dialog(&workspace, cx), Some("discard"));
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.confirm_discard_close(window, cx)
            });
            settle(cx);
            workspace.read_with(cx, |workspace, _| {
                let session = &workspace.profile().unwrap().session;
                assert!(!session.strip_tabs().contains(&tab));
                assert!(session.text_editors.iter().all(|open| open.tab != tab));
            });
        }
        quit(workspace, cx);
    });
}

/// Its row is the old target's, and a save would be applied to the new one.
#[gpui::test]
fn another_target_closes_the_editor(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite_holding(cx, BIRDS);
        cx.update(|window, _| window.activate_window());
        let id = open_own_table(&workspace, cx, "birds");
        let grid = relation_grid(&workspace, cx, id);
        on_cell(&grid, cx, (0, 1), EditText);
        retype(cx, "finch");
        workspace.update_in(cx, |workspace, window, cx| {
            let profile = workspace.profile_mut().unwrap();
            let mut config = profile.config.clone();
            let ConnectionConfig::Sqlite { path, .. } = &mut config else {
                panic!("the profile is SQLite");
            };
            path.push_str(".other");
            let (profile_id, name) = (profile.id.clone(), profile.name.clone());
            workspace.save_profile(&profile_id, name, config, None, window, cx);
        });
        settle(cx);
        workspace.read_with(cx, |workspace, _| {
            let session = &workspace.profile().unwrap().session;
            assert!(session.text_editors.is_empty());
        });
        assert_eq!(pending(&grid, cx), 0);
        assert!(shown_notice(&workspace, cx).unwrap().contains("discarded"));
        quit(workspace, cx);
    });
}

/// The switch closes what was read from the old database, the editor with it.
#[gpui::test]
fn a_database_switch_waits_for_unsaved_text(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        on_cell(&grid, cx, (1, 1), EditText);
        retype(cx, "unsaved");
        let switched = workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_database("other".into(), window, cx)
        });
        assert!(!switched);
        settle(cx);
        assert_eq!(text(&workspace, cx), "unsaved");
        assert!(shown_notice(&workspace, cx).unwrap().contains("unsaved"));

        // A reconnect that finds the database gone can only say so.
        workspace.update(cx, |workspace, cx| {
            let profile = workspace.profile_mut().unwrap();
            profile.left_database = true;
            profile.session.notice = Some("It is gone.".into());
            cx.notify();
        });
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), None);
        assert_eq!(
            shown_notice(&workspace, cx).as_deref(),
            Some("It is gone. The unsaved text of its text editors was discarded.")
        );
        quit(workspace, cx);
    });
}

/// Rows from an earlier session are asked about before the editor opens, which
/// then does so on the same cell, from the grid and from the panel's field.
#[gpui::test]
fn restored_rows_are_asked_about_before_the_editor_opens(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        let restore = |cx: &mut VisualTestContext| {
            grid.update(cx, |table, cx| {
                let stored = table.delegate().stored();
                *table.delegate_mut() =
                    crate::result_grid::ResultGrid::restored(&stored, crate::sql::Mode::ReadWrite);
                table.refresh(cx);
            });
            settle(cx);
        };
        let answer = |cx: &mut VisualTestContext| {
            assert_eq!(front_dialog(&workspace, cx), Some("stale-edit"));
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.edit_stale_anyway(window, cx)
            });
            settle(cx);
        };

        // Enter on a value of several lines, which only the editor takes.
        restore(cx);
        on_cell(&grid, cx, (0, 1), EditCell);
        answer(cx);
        assert_eq!(text(&workspace, cx), "one\ntwo");
        press(cx, "escape");

        restore(cx);
        ring_on(&grid, cx, 1, 1);
        in_panel(&workspace, cx, 1);
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("typed");
        press(cx, "secondary-e");
        answer(cx);
        assert_eq!(text(&workspace, cx), "typed");
        assert_eq!(pending(&grid, cx), 0);
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("typed"));

        // Text in another field than the one it opens on is staged as well,
        // whether that field loses the keyboard before the click or after.
        for blurred_first in [true, false] {
            restore(cx);
            ring_on(&grid, cx, 1, 1);
            let input = row_panel_input(&workspace, cx, 1);
            cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
            settle(cx);
            cx.simulate_keystrokes("secondary-a");
            cx.simulate_input("other");
            if blurred_first {
                cx.update(|window, cx| window.blur(cx));
                settle(cx);
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.edit_cell_text((1, 2), true, window, cx)
                });
                settle(cx);
            } else {
                click_selector(cx, "edit-row-text-2");
            }
            answer(cx);
            assert_eq!(front_dialog(&workspace, cx), EDITOR);
            assert_eq!(staged(&grid, cx, 1, 1), value("other"));
            press(cx, "escape");
        }
        quit(workspace, cx);
    });
}

/// Left in the cell's input, the start of what the editor holds would be sent
/// as another tab comes to the front.
#[gpui::test]
fn text_typed_in_the_cell_waits_in_the_editor(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_edit_mode(crate::session::EditMode::Row, cx)
        });
        settle(cx);
        let type_and_open = |cx: &mut VisualTestContext| {
            on_cell(&grid, cx, (1, 1), EditCell);
            cx.simulate_keystrokes("secondary-a");
            cx.simulate_input("x");
            press(cx, "secondary-e");
            assert_eq!(text(&workspace, cx), "x");
        };

        type_and_open(cx);
        retype(cx, "xyz");
        cx.dispatch_action(crate::actions::NewQuery);
        settle(cx);
        press(cx, "ctrl-shift-tab");
        let shown = grid.read_with(cx, |grid, _| grid.delegate().edit_seed(1, 1).into_owned());
        assert_eq!(shown, "short", "nothing was sent");
        assert_eq!(text(&workspace, cx), "xyz");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("xyz"));
        grid.update(cx, |grid, _| grid.delegate_mut().discard_pending());

        // Closed without a save, it is back in the cell's input.
        type_and_open(cx);
        press(cx, "escape");
        press(cx, "enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("x"));
        quit(workspace, cx);
    });
}

/// A reconnect marks the rows stale, and read again they would be other rows
/// to the editor, whose text could then only be copied.
#[gpui::test]
fn unsaved_text_holds_off_a_read_nobody_asked_for(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        let reload = |cx: &mut VisualTestContext| {
            let rows = grid.read_with(cx, |grid, _| grid.delegate().rows_id());
            workspace.update(cx, |workspace, cx| {
                let profile = workspace.profile_mut().unwrap();
                let Tab::Object(id) = profile.session.active else {
                    panic!("the table is in front");
                };
                profile.session.mark_stale(id);
                workspace.load_relation(id, cx);
            });
            settle(cx);
            rows != grid.read_with(cx, |grid, _| grid.delegate().rows_id())
        };
        let idle_waits = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.idle_blocked(workspace.active.unwrap(), cx)
            })
        };

        on_cell(&grid, cx, (1, 1), EditText);
        assert!(!idle_waits(cx));
        assert!(reload(cx), "untouched, it holds nothing off");
        assert_eq!(
            front_dialog(&workspace, cx),
            None,
            "what is typed now could not be saved"
        );
        assert!(
            cx.update(|window, cx| grid.focus_handle(cx).is_focused(window)),
            "the keyboard is back on the grid"
        );

        on_cell(&grid, cx, (1, 1), EditText);
        retype(cx, "typed");
        assert!(idle_waits(cx));
        assert!(!reload(cx));
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("typed"));

        // Typed while a read is out, the text keeps the rows it came from, and
        // the tab is still owed the read.
        grid.update(cx, |grid, _| grid.delegate_mut().discard_pending());
        on_cell(&grid, cx, (1, 1), EditText);
        let rows = grid.read_with(cx, |grid, _| grid.delegate().rows_id());
        // In one update, so the read cannot land before the text is there.
        workspace.update_in(cx, |workspace, window, cx| {
            let profile = workspace.profile_mut().unwrap();
            let Tab::Object(id) = profile.session.active else {
                panic!("the table is in front");
            };
            profile.session.mark_stale(id);
            workspace.load_relation(id, cx);
            let session = &workspace.profile().unwrap().session;
            assert!(session.running(Tab::Object(id)));
            let editor = workspace.text_editor_in_front().unwrap().editor.clone();
            editor.update(cx, |editor, cx| editor.set_value("meanwhile", window, cx));
            // Refused until the read is back, which leaves the text there.
            workspace.save_text(window, cx);
        });
        settle(cx);
        assert_eq!(
            grid.read_with(cx, |grid, _| grid.delegate().rows_id()),
            rows
        );
        let notice = shown_notice(&workspace, cx).unwrap();
        assert!(notice.contains("were not shown"), "{notice}");
        press(cx, "secondary-enter");
        assert_eq!(staged(&grid, cx, 1, 1), value("meanwhile"));
        grid.update(cx, |grid, _| grid.delegate_mut().discard_pending());
        workspace.update(cx, |workspace, cx| {
            let Tab::Object(id) = workspace.profile().unwrap().session.active else {
                panic!("the table is in front");
            };
            workspace.load_relation(id, cx)
        });
        settle(cx);
        assert_ne!(
            grid.read_with(cx, |grid, _| grid.delegate().rows_id()),
            rows
        );

        // Read again all the same, the index can be another record.
        grid.update(cx, |grid, _| grid.delegate_mut().discard_pending());
        on_cell(&grid, cx, (1, 1), EditText);
        retype(cx, "late");
        workspace.update(cx, |workspace, cx| {
            let Tab::Object(id) = workspace.profile().unwrap().session.active else {
                panic!("the table is in front");
            };
            workspace.requery_relation(id, |_, _, _, _| true, cx)
        });
        settle(cx);
        press(cx, "secondary-enter");
        assert_eq!(text(&workspace, cx), "late");
        assert_eq!(pending(&grid, cx), 0);
        assert!(shown_notice(&workspace, cx).unwrap().contains("not saved"));
        quit(workspace, cx);
    });
}

/// A quit takes the text of every tab of every connection with it, in front or
/// not, whether it is Quit or the one window closing.
#[gpui::test]
fn leaving_the_app_asks_about_unsaved_text(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let other = store::dbdelve_directory().unwrap().join("other.duckdb");
        let (workspace, cx) = launch_duckdb_seeded(
            cx,
            "",
            &format!(
                "mode = \"read-write\"\n[[profiles]]\nid = \"other\"\nname = \"Other\"\n\
                 host = \"\"\ndatabase = \"\"\nuser = \"\"\nengine = \"duckdb\"\npath = {:?}\n",
                other.display().to_string()
            ),
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body VARCHAR); \
             INSERT INTO notes VALUES (1, 'a');",
            "CREATE TABLE u (id INTEGER);",
        );
        let app_quit = app_quit_reached(cx);
        let grid = open_notes(&workspace, cx);
        let tab = workspace.read_with(cx, |workspace, _| {
            workspace.profile().unwrap().session.active
        });
        on_cell(&grid, cx, (0, 1), EditText);
        assert!(cx.simulate_close(), "nothing typed, nothing to ask");
        retype(cx, "draft");

        let asks_and_cancels = |cx: &mut VisualTestContext| {
            press(cx, "secondary-q");
            assert!(!app_quit.get(), "the app did not quit");
            assert_eq!(front_dialog(&workspace, cx), Some("quit"));
            press(cx, "escape");
            assert_ne!(front_dialog(&workspace, cx), Some("quit"));
            assert!(!cx.simulate_close());
            settle(cx);
            assert_eq!(front_dialog(&workspace, cx), Some("quit"));
            press(cx, "escape");
            assert_ne!(front_dialog(&workspace, cx), Some("quit"));
        };
        asks_and_cancels(cx);
        cx.simulate_input("ed");
        settle(cx);
        assert_eq!(text(&workspace, cx), "drafted", "still being edited");

        // On a tab in the background, then on a connection in the background.
        cx.dispatch_action(crate::actions::NewQuery);
        settle(cx);
        asks_and_cancels(cx);
        workspace.update(cx, |workspace, cx| workspace.activate(1, cx));
        settle(cx);
        asks_and_cancels(cx);

        workspace.update(cx, |workspace, cx| workspace.activate(0, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_tab(tab, window, cx)
        });
        settle(cx);
        assert_eq!(text(&workspace, cx), "drafted");

        assert!(!cx.simulate_close());
        settle(cx);
        assert!(cx.simulate_close(), "asked and asked again, it goes");
        quit(workspace, cx);
    });
}

/// An update done installing is not the user asking a second time, and a
/// question whose cause is gone does not wait for the next one.
#[gpui::test]
fn the_quit_question_is_answered_only_by_the_user(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_notes(cx);
        let grid = open_notes(&workspace, cx);
        on_cell(&grid, cx, (1, 1), EditText);
        retype(cx, "draft");
        press(cx, "secondary-q");
        workspace.update(cx, |workspace, cx| {
            workspace.leave_when_done(crate::workspace::Leaving::Restart(None), cx)
        });
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), Some("quit"), "still asked");
        workspace.read_with(cx, |workspace, _| {
            assert!(
                matches!(workspace.leaving, crate::workspace::Leaving::Restart(None)),
                "its Quit restarts"
            );
        });

        // As a Commit landing under it ends the transaction it was over.
        workspace.update(cx, |workspace, cx| {
            let session = &mut workspace.profile_mut().unwrap().session;
            session.text_editors.clear();
            cx.notify();
        });
        settle(cx);
        assert_eq!(front_dialog(&workspace, cx), None);
        on_cell(&grid, cx, (1, 1), EditText);
        retype(cx, "another");
        assert_eq!(front_dialog(&workspace, cx), EDITOR);
        assert_eq!(text(&workspace, cx), "another");
        quit(workspace, cx);
    });
}
