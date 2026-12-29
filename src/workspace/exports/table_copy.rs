//! Prepare a server-side duplicate for review in a new query tab.

use super::schema_dialog::{SchemaExportDialog, checkbox};
use super::*;
use crate::db::RelationKind;
use crate::sidebar::{NodeKind, SelectedNode};

pub(super) struct TableCopy {
    name: Entity<InputState>,
    source_generation: u64,
    reading: bool,
    problem: Option<String>,
}

impl Workspace {
    pub(crate) fn open_table_copy(
        &mut self,
        node: &SelectedNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(schema) = &node.schema else { return };
        if node.kind != NodeKind::Relation(RelationKind::Table)
            || !self.make_front(&node.profile, cx)
        {
            return;
        }
        let Some(profile) = self.profile_mut() else {
            return;
        };
        if !profile.config.target().copies_table()
            || profile.connection().is_none()
            || export_moved_refusal(node.database.as_deref(), profile.active_database()).is_some()
            || !profile
                .catalog_of(None)
                .and_then(|catalog| catalog_relation(catalog, schema, &node.name))
                .is_some_and(|table| {
                    table.kind == RelationKind::Table && table.partition_of.is_none()
                })
        {
            self.note(
                "Choose a plain table on the active database of an open connection.".into(),
                cx,
            );
            return;
        }
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("New table name");
            input.set_value(format!("{}_copy", node.name), window, cx);
            input
        });
        profile.session.last_schema_export += 1;
        let mut dialog = SchemaExportDialog::new(
            schema.clone(),
            vec![node.name.clone()],
            vec![],
            profile.session.last_schema_export,
        );
        dialog.copy = Some(TableCopy {
            name,
            source_generation: profile.generation,
            reading: false,
            problem: None,
        });
        profile.session.schema_export = Some(dialog);
        cx.notify();
    }

    pub(super) fn render_table_copy(
        &self,
        open: &SchemaExportDialog,
        copy: &TableCopy,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = popup_theme(cx);
        let source = self.profile().expect("the dialog belongs to a profile");
        let mut panel = dialog(t)
            .child(section_label(t, "Duplicate Table"))
            .child(format!(
                "{} · {}.{}",
                source.name, open.schema, open.tables[0].0
            ));
        if copy.reading {
            panel = panel.child("Preparing SQL for review…");
        } else {
            let hint = source.config.target().duplicate_table_note();
            panel = panel
                .child(Input::new(&copy.name).w_full())
                .child(checkbox(
                    "copy-rows",
                    "Include all rows",
                    open.rows,
                    |dialog, rows| dialog.rows = rows,
                    cx,
                ))
                .child(
                    div()
                        .text_color(t.text_muted)
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child(hint),
                )
                .child(
                    "Review the SQL in a new tab. Select all and Run to execute the full script.",
                );
            panel = panel.child(
                div().debug_selector(|| "review-table-0".to_string()).child(
                    button(
                        ("review-table", 0usize),
                        "Review SQL",
                        Tone::Primary,
                        Control::Standard,
                        t,
                    )
                    .on_click(cx.listener(move |workspace, _, window, cx| {
                        workspace.prepare_table_copy(window, cx)
                    })),
                ),
            );
            if let Some(problem) = &copy.problem {
                panel = panel.child(div().text_color(t.danger).child(problem.clone()));
            }
        }
        panel = panel.child(
            button(
                "cancel-table-copy",
                "Cancel",
                Tone::Quiet,
                Control::Standard,
                t,
            )
            .on_click(cx.listener(|workspace, _, _, cx| {
                workspace.cancel_schema_export(cx);
            })),
        );
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(panel)
            .into_any_element()
    }

    fn prepare_table_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(open) = &profile.session.schema_export else {
            return;
        };
        let Some(copy) = &open.copy else { return };
        if copy.reading {
            return;
        }
        let source = profile.id.clone();
        let issued = copy.source_generation;
        let number = open.generation;
        let schema = open.schema.clone();
        let table = open.tables[0].0.clone();
        let rows = open.rows;
        let name = copy.name.read(cx).value().to_string();
        let target = profile.config.target();
        let binding =
            crate::session::Binding::for_target(target, profile.active_database().as_deref(), None);
        let checked = (|| {
            if issued != profile.generation {
                return Err("The source changed. Reopen this dialog.");
            }
            target.check_table_name(&schema, &table, &name)?;
            if profile
                .catalog_of(None)
                .is_some_and(|catalog| target.copy_name_taken(catalog, &schema, &name))
            {
                return Err("This table already exists. Choose a different name.");
            }
            profile.connection().ok_or("The connection is closed.")
        })();
        let connection = match checked {
            Ok(connection) => connection,
            Err(reason) => {
                self.edit_schema_export(
                    |open| open.copy.as_mut().unwrap().problem = Some(reason.into()),
                    cx,
                );
                return;
            }
        };
        self.dialog_focus.focus(window, cx);
        self.edit_schema_export(|open| open.copy.as_mut().unwrap().reading = true, cx);
        let task = spawn_blocking(cx.background_executor(), move || {
            target.duplicate_table_sql(&connection, &schema, &table, &name, rows)
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = task.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                let Some(profile) = workspace.issued_to(&source, issued) else {
                    return;
                };
                let Some(open) = profile
                    .session
                    .schema_export
                    .as_mut()
                    .filter(|open| open.generation == number)
                else {
                    return;
                };
                let Some(copy) = &mut open.copy else { return };
                copy.reading = false;
                cx.notify();
                let sql = match result {
                    Ok(sql) => sql,
                    Err(problem) => {
                        copy.problem = Some(problem);
                        return;
                    }
                };
                if !workspace
                    .profile()
                    .is_some_and(|profile| profile.id == source)
                {
                    workspace.note("The connection changed. No copy was opened.".into(), cx);
                    return;
                }
                if let Some(tab) = workspace.create_query_tab(binding, sql, window, cx) {
                    if let Some(profile) = workspace.issued_to(&source, issued) {
                        profile.session.schema_export = None;
                    }
                    workspace.activate_tab(tab, window, cx);
                }
            });
        })
        .detach();
    }
}
