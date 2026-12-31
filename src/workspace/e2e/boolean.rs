use super::*;
use crate::result_grid::NewValue;

const TASKS: &str = "create table tasks (id integer primary key, done boolean, note text); \
                     insert into tasks values (1, 0, 'n');";

/// A boolean column's type is enough for its list, so a query tab's cell, row
/// panel and New row form offer it too. The cell opens on the value it holds:
/// Enter there stages nothing, Escape puts the list away before the edit, a
/// name typed takes its entry, and any other text is written as typed.
#[gpui::test]
fn a_boolean_cell_offers_its_two_values_on_a_query_tab(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite_holding(cx, TASKS);
        run_in_front(&workspace, cx, "select * from tasks");
        let grid = query_tab(&workspace, cx, |tab, _, _| tab.results.clone());
        let staged = |cx: &mut VisualTestContext| {
            grid.read_with(cx, |grid, _| grid.delegate().pending_value(0, 1).cloned())
        };
        let edit = |cx: &mut VisualTestContext| {
            focus_grid(&grid, cx);
            ring_on(&grid, cx, 0, 1);
            cx.dispatch_action(crate::actions::EditCell);
            settle(cx);
        };
        let editing = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| !grid.focus_handle(cx).is_focused(window))
        };
        let value = |value: &'static str| Some(NewValue::Value(value.into()));

        edit(cx);
        assert!(cx.debug_bounds("choice-1").is_some());
        press(cx, "enter");
        assert_eq!(staged(cx), None, "the value it held");

        edit(cx);
        press(cx, "escape");
        assert!(cx.debug_bounds("choice-1").is_none());
        assert!(editing(cx), "the list alone is put away");
        press(cx, "escape");
        assert!(!editing(cx));
        assert_eq!(staged(cx), None);

        for (typed, written) in [("true", "1"), ("5", "5")] {
            edit(cx);
            cx.simulate_keystrokes("secondary-a");
            cx.simulate_input(typed);
            press(cx, "enter");
            assert_eq!(staged(cx), value(written));
        }
        edit(cx);
        click_choice(cx, "choice-1");
        assert_eq!(staged(cx), value("1"));

        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let input = row_panel_input(&workspace, cx, 1);
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        click_choice(cx, "choice-NULL");
        assert_eq!(staged(cx), Some(NewValue::Null));

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.discard_edits(&crate::actions::DiscardEdits, window, cx)
        });
        settle(cx);
        new_row_directly(&workspace, cx);
        settle(cx);
        let input = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            form.expect("the form is open").fields[1].input.clone()
        });
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        cx.simulate_input("f");
        press(cx, "enter");
        assert_eq!(input.read_with(cx, |input, _| input.value()), "0");
        quit(workspace, cx);
    });
}

/// An object tab knows the relation's structure, so its cell and its New row
/// form offer the list from there, `NULL` only where the column takes it.
#[gpui::test]
fn a_boolean_that_takes_no_null_is_not_offered_it(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite_holding(
            cx,
            "create table tasks (id integer primary key, done boolean not null); \
             insert into tasks values (1, 0);",
        );
        let id = open_own_table(&workspace, cx, "tasks");
        let grid = relation_grid(&workspace, cx, id);
        focus_grid(&grid, cx);
        ring_on(&grid, cx, 0, 1);
        cx.dispatch_action(crate::actions::EditCell);
        settle(cx);
        assert!(cx.debug_bounds("choice-1").is_some());
        assert!(cx.debug_bounds("choice-NULL").is_none());
        press(cx, "escape");
        press(cx, "escape");

        new_row_directly(&workspace, cx);
        settle(cx);
        let input = workspace.read_with(cx, |workspace, _| {
            let form = workspace.profile().unwrap().session.insert_form.as_ref();
            form.expect("the form is open").fields[1].input.clone()
        });
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        assert!(cx.debug_bounds("choice-NULL").is_none());
        click_choice(cx, "choice-1");
        assert_eq!(input.read_with(cx, |input, _| input.value()), "1");
        quit(workspace, cx);
    });
}

/// A boolean's list can open on the result's type, before the structure says
/// which keywords the column takes. Once it does, an open list offers those
/// alone, in the cell and in the row panel, and one put away stays away.
#[gpui::test]
fn an_open_booleans_keywords_follow_the_structure_landing_late(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_on_sqlite_holding(
            cx,
            "create table tasks (id integer primary key, done boolean not null); \
             insert into tasks values (1, 0);",
        );
        let id = open_own_table(&workspace, cx, "tasks");
        let grid = relation_grid(&workspace, cx, id);
        let forget = |cx: &mut VisualTestContext| {
            grid.update(cx, |table, cx| {
                table.delegate_mut().mark_columns(&[], &[]);
                table.delegate_mut().mark_booleans(&[]);
                cx.notify();
            });
            settle(cx);
        };
        let land = |cx: &mut VisualTestContext| {
            workspace.update(cx, |workspace, cx| {
                let profile = workspace.profile().expect("a profile is in front");
                let (profile_id, generation) = (profile.id.clone(), profile.generation);
                workspace.mark_columns(&profile_id, generation, id, cx);
            });
            settle(cx);
        };
        let follows = |cx: &mut VisualTestContext| {
            cx.simulate_keystrokes("secondary-a");
            cx.simulate_input("nu");
            settle(cx);
            assert!(cx.debug_bounds("choice-NULL").is_some(), "not known yet");
            land(cx);
            assert!(cx.debug_bounds("choice-NULL").is_none());
            cx.simulate_keystrokes("backspace backspace");
            settle(cx);
            assert!(cx.debug_bounds("choice-1").is_some());
            assert!(cx.debug_bounds("choice-NULL").is_none());
        };
        let edit = |cx: &mut VisualTestContext| {
            forget(cx);
            focus_grid(&grid, cx);
            ring_on(&grid, cx, 0, 1);
            cx.dispatch_action(crate::actions::EditCell);
            settle(cx);
            assert!(cx.debug_bounds("choice-NULL").is_some());
        };

        edit(cx);
        follows(cx);
        press(cx, "escape");
        press(cx, "escape");

        edit(cx);
        press(cx, "escape");
        land(cx);
        assert!(cx.debug_bounds("choice-1").is_none(), "put away");
        press(cx, "escape");

        forget(cx);
        cx.simulate_keystrokes("secondary-k r");
        settle(cx);
        press(cx, "secondary-shift-e");
        let input = row_panel_input(&workspace, cx, 1);
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        settle(cx);
        follows(cx);
        quit(workspace, cx);
    });
}
