use super::*;

fn projects(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    workspace.read_with(cx, |workspace, _| {
        workspace
            .projects
            .iter()
            .map(|project| format!("{}: {}", project.name, project.connections.join(" ")))
            .collect()
    })
}

/// Made, moved, folded and deleted from the palette, with what is saved read
/// back at the end.
#[gpui::test]
fn a_project_is_made_moved_and_deleted_inside_another(cx: &mut TestAppContext) {
    store::tests::with_home(|| {
        let (workspace, cx) = launch_connections(
            cx,
            BIRDS,
            "",
            &format!(
                "[[projects]]\nname = \"Clients\"\nconnections = [\"a\"]\n\
                 [[projects]]\nname = \"Acme\"\nconnections = [\"b\"]\n{}{}",
                sqlite_profile("a", "Orders", ""),
                sqlite_profile("b", "Ledger", ""),
            ),
        );

        // The field opens on the project it goes in, with its name to type.
        run_command(&workspace, cx, Command::NameProjectIn(1));
        cx.simulate_input("Dev");
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert_eq!(
            projects(&workspace, cx),
            ["Clients: a", "Acme: b", "Acme/Dev: "]
        );

        // Moved with what is nested in it, by picking the project it goes in.
        run_command(&workspace, cx, Command::ChooseParentProject(1));
        cx.simulate_input("clients");
        settle(cx);
        cx.simulate_keystrokes("enter");
        settle(cx);
        assert_eq!(
            projects(&workspace, cx),
            ["Clients: a", "Clients/Acme: b", "Clients/Acme/Dev: "]
        );

        // Folding the outer one hides all of it; opening the palette unfolds
        // every project the connection in front is in.
        run_command(&workspace, cx, Command::SwitchConnection);
        assert!(cx.debug_bounds("palette-label-Ledger").is_some());
        click_selector(cx, "palette-label-Clients");
        settle(cx);
        assert!(cx.debug_bounds("palette-label-Acme").is_none());
        assert!(cx.debug_bounds("palette-label-Ledger").is_none());
        cx.simulate_keystrokes("escape");
        settle(cx);
        workspace.update(cx, |workspace, cx| {
            let ledger = workspace.profiles.iter().position(|p| p.id == "b").unwrap();
            workspace.activate(ledger, cx);
        });
        run_command(&workspace, cx, Command::SwitchConnection);
        assert!(cx.debug_bounds("palette-label-Ledger").is_some());
        cx.simulate_keystrokes("escape");
        settle(cx);

        // Deleted, what it held moves up to where it was.
        run_command(
            &workspace,
            cx,
            Command::DeleteProject("Clients/Acme".into()),
        );
        assert_eq!(projects(&workspace, cx), ["Clients: a b", "Clients/Dev: "]);
        run_command(&workspace, cx, Command::DeleteProject("Clients".into()));
        assert_eq!(projects(&workspace, cx), ["Dev: "]);

        quit(workspace, cx);
        let saved = store::peek_profiles(&[]).expect("profiles.toml reads back");
        let saved: Vec<_> = saved.projects.into_iter().map(|p| p.name).collect();
        assert_eq!(saved, ["Dev"]);
    });
}
