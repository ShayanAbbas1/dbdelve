//! Duplicate on the server, or carry one table's export to another open
//! connection. Both paths end at a fresh query tab, never at Execute.

use super::schema::{Output, SchemaRequest, write_schema};
use super::schema_dialog::{SchemaExportDialog, checkbox};
use super::*;
use crate::db::{RelationKind, Target};
use crate::sidebar::{NodeKind, SelectedNode};

pub(super) struct TableCopy {
    name: Option<Entity<InputState>>,
    source_generation: u64,
    reading: Option<(String, Arc<ExportProgress>)>,
    problem: Option<String>,
}

impl SchemaExportDialog {
    pub(crate) fn copy_destination(&self) -> Option<&str> {
        self.copy
            .as_ref()?
            .reading
            .as_ref()
            .map(|(id, _)| id.as_str())
    }
}

impl Drop for TableCopy {
    fn drop(&mut self) {
        if let Some((_, progress)) = &self.reading {
            progress.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

// The editor stores a rope, a syntax tree and an on-disk scratch buffer.
// Never give it an unbounded dump. The file exporter remains streaming.
const REVIEW_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct Review(Vec<u8>);

impl io::Write for Review {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > REVIEW_LIMIT - self.0.len() {
            return Err(io::Error::other(crate::i18n::t(
                "exports.table_copy.the_sql_exceeds_the_2_mib_editor",
            )));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CopyRequest {
    schema: String,
    table: String,
    rows: bool,
    name: Option<String>,
    target: Target,
    read_only: bool,
    database: Option<String>,
}

impl CopyRequest {
    fn prepare(self, connection: Connection, progress: &ExportProgress) -> Result<String, Ended> {
        let Self {
            schema,
            table,
            rows,
            name,
            target,
            read_only,
            database,
        } = self;
        if let Some(name) = name {
            if name.len() > REVIEW_LIMIT {
                return Err(Ended::Failed(
                    crate::i18n::t("exports.table_copy.the_new_table_name_is_too_long").into(),
                ));
            }
            return target
                .duplicate_table_sql(&connection, &schema, &table, &name, rows)
                .map_err(Ended::Failed);
        }
        if target.copy_names_database() && database.is_none() {
            return Err(Ended::Failed(
                crate::i18n::t("exports.table_copy.select_a_destination_database").into(),
            ));
        }
        let mut review = Review::default();
        write_schema(
            &connection,
            &schema,
            &SchemaRequest {
                tables: vec![table],
                rows,
                structure: true,
                partitioned: vec![],
            },
            read_only,
            target.engine,
            Output::Review(&mut review, database.as_deref()),
            progress,
        )?;
        let draft = String::from_utf8(review.0).map_err(|_| {
            Ended::Failed(crate::i18n::t("exports.table_copy.invalid_sql_encoding").into())
        })?;
        let statements = sql::queued_statements(target.engine, &draft, None);
        if statements.is_empty() || statements.len() > 128 {
            return Err(Ended::Failed(
                crate::i18n::t("exports.table_copy.this_copy_exceeds_the_editor_limit_of").into(),
            ));
        }
        if target.copy_names_database()
            && statements.len()
                != 1 + progress
                    .rows
                    .load(Ordering::Relaxed)
                    .div_ceil(crate::export::TABLE_COPY_BATCH)
        {
            return Err(Ended::Failed(
                crate::i18n::t("exports.table_copy.the_editor_cannot_separate_this_table_s").into(),
            ));
        }
        Ok(draft)
    }

    fn validate(&self, destination: &Profile) -> Result<(), &'static str> {
        if destination.config.engine() != self.target.engine
            || !destination.config.target().copies_table()
            || destination.connection().is_none()
        {
            return Err(crate::i18n::t(
                "exports.table_copy.open_a_destination_connection_using_the_same",
            ));
        }
        let name = self.name.as_deref().unwrap_or(&self.table);
        if self.name.is_some() {
            self.target
                .check_table_name(&self.schema, &self.table, name)?;
        }
        let qualified = self.name.is_some()
            || self
                .target
                .table_export()
                .is_some_and(|export| export.names.qualifies(&self.schema));
        let schema = if qualified {
            self.schema.clone()
        } else {
            destination
                .schema_in()
                .or_else(|| destination.active_database())
                .unwrap_or_else(|| self.schema.clone())
        };
        if destination.catalog_of(None).is_some_and(|catalog| {
            destination
                .config
                .target()
                .copy_name_taken(catalog, &schema, name)
        }) {
            return Err(crate::i18n::t(
                "exports.table_copy.this_name_already_exists_at_the_destination",
            ));
        }
        Ok(())
    }
}

impl Workspace {
    pub(crate) fn open_table_copy(
        &mut self,
        node: &SelectedNode,
        duplicate: bool,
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
                crate::i18n::t("exports.table_copy.choose_a_plain_table_on_the_active").into(),
                cx,
            );
            return;
        }
        let name = duplicate.then(|| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx)
                    .placeholder(crate::i18n::t("exports.table_copy.new_table_name"));
                input.set_value(format!("{}_copy", node.name), window, cx);
                input
            })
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
            reading: None,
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
        let duplicate = copy.name.is_some();
        let mut panel = dialog(t)
            .child(section_label(
                t,
                if duplicate {
                    crate::i18n::t("exports.table_copy.duplicate_table")
                } else {
                    crate::i18n::t("exports.table_copy.copy_table_to")
                },
            ))
            .child(format!(
                "{} · {}.{}",
                source.name, open.schema, open.tables[0].0
            ));
        if copy.reading.is_some() {
            panel = panel.child(crate::i18n::t(
                "exports.table_copy.preparing_sql_for_review",
            ));
        } else {
            let hint = match &copy.name {
                Some(input) => {
                    panel = panel.child(Input::new(input).w_full());
                    source.config.target().duplicate_table_note()
                }
                None => {
                    crate::i18n::t("exports.table_copy.choose_an_open_connection_using_the_same")
                }
            };
            panel = panel
                .child(checkbox(
                    "copy-rows",
                    crate::i18n::t("exports.table_copy.include_all_rows"),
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
                .child(crate::i18n::t(
                    "exports.table_copy.review_the_sql_in_a_new_tab",
                ));
            let mut choices = div()
                .id("table-copy-targets")
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_XS))
                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                .overflow_y_scroll();
            let mut count = 0;
            for profile in &self.profiles {
                if (profile.id == source.id) != duplicate
                    || profile.config.engine() != source.config.engine()
                    || !profile.config.target().copies_table()
                    || profile.connection().is_none()
                {
                    continue;
                }
                let id = profile.id.clone();
                let generation = profile.generation;
                let label = if duplicate {
                    crate::i18n::t("db.review_sql").to_owned()
                } else {
                    crate::i18n::tf(
                        "exports.table_copy.review_on",
                        &[
                            ("profile_name", &profile.name),
                            (
                                "value2",
                                &(profile
                                    .active_database()
                                    .map(|name| format!(" · {name}"))
                                    .unwrap_or_default()),
                            ),
                        ],
                    )
                };
                let choice = button(
                    ("review-table", count),
                    label,
                    if duplicate {
                        Tone::Primary
                    } else {
                        Tone::Quiet
                    },
                    Control::Standard,
                    t,
                )
                .on_click(cx.listener(move |workspace, _, window, cx| {
                    workspace.prepare_table_copy(id.clone(), generation, window, cx)
                }));
                choices = choices.child(
                    div()
                        .debug_selector(move || format!("review-table-{count}"))
                        .child(choice),
                );
                count += 1usize;
            }
            if count == 0 {
                panel = panel.child(crate::i18n::t(
                    "exports.table_copy.no_compatible_destination_is_open",
                ));
            } else {
                panel = panel.child(choices);
            }
            if let Some(problem) = &copy.problem {
                panel = panel.child(div().text_color(t.danger).child(problem.clone()));
            }
        }
        panel = panel.child(
            button(
                "cancel-table-copy",
                crate::i18n::t("menu.cancel"),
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

    fn prepare_table_copy(
        &mut self,
        id: String,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(open) = &profile.session.schema_export else {
            return;
        };
        let Some(copy) = &open.copy else { return };
        if copy.reading.is_some() {
            return;
        }
        let source = profile.id.clone();
        let issued = copy.source_generation;
        let number = open.generation;
        let mut request = CopyRequest {
            schema: open.schema.clone(),
            table: open.tables[0].0.clone(),
            rows: open.rows,
            name: copy
                .name
                .as_ref()
                .map(|name| name.read(cx).value().to_string()),
            target: profile.config.target(),
            read_only: profile.mode == Mode::ReadOnly,
            database: None,
        };
        let checked = (|| {
            if issued != profile.generation || (source == id) != request.name.is_some() {
                return Err(crate::i18n::t(
                    "exports.table_copy.the_source_changed_reopen_this_dialog",
                ));
            }
            let destination = self
                .profiles
                .iter()
                .find(|p| p.id == id && p.generation == generation)
                .ok_or(crate::i18n::t("exports.table_copy.the_destination_changed"))?;
            request.validate(destination)?;
            if request.name.is_none() && request.target.copy_names_database() {
                request.database = Some(destination.active_database().ok_or(crate::i18n::t(
                    "exports.table_copy.select_a_database_on_the_destination_first",
                ))?);
            }
            if request.rows && request.name.is_none() {
                self.cleared(relation_refetch(
                    request.target.engine,
                    &request.schema,
                    &request.table,
                    "",
                    &[],
                    &[],
                )?)?;
            }
            let binding = crate::session::Binding::for_target(
                destination.config.target(),
                destination.active_database().as_deref(),
                None,
            );
            Ok((
                profile.connection().ok_or(crate::i18n::t(
                    "exports.table_copy.the_connection_is_closed",
                ))?,
                binding,
            ))
        })();
        let (connection, binding) = match checked {
            Ok(connection) => connection,
            Err(reason) => {
                self.edit_schema_export(
                    |open| open.copy.as_mut().unwrap().problem = Some(reason.into()),
                    cx,
                );
                return;
            }
        };
        self.mark_activity(&source, cx);
        if id != source {
            self.mark_activity(&id, cx);
        }
        self.dialog_focus.focus(window, cx);
        let progress = Arc::new(ExportProgress::default());
        self.edit_schema_export(
            |open| open.copy.as_mut().unwrap().reading = Some((id.clone(), progress.clone())),
            cx,
        );
        let task = spawn_blocking(cx.background_executor(), move || {
            request.prepare(connection, &progress)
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
                copy.reading = None;
                cx.notify();
                let sql = match result {
                    Ok(sql) => sql,
                    Err(Ended::Failed(problem)) => {
                        copy.problem = Some(problem);
                        return;
                    }
                    Err(Ended::Cancelled) => return,
                };
                if !workspace
                    .profile()
                    .is_some_and(|profile| profile.id == source)
                    || !workspace
                        .issued_to(&id, generation)
                        .is_some_and(|profile| profile.connection().is_some())
                    || !workspace.make_front(&id, cx)
                {
                    workspace.note(
                        crate::i18n::t(
                            "exports.table_copy.the_connection_changed_no_copy_was_opened",
                        )
                        .into(),
                        cx,
                    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_editor_limit_is_in_bytes_and_never_truncates_a_statement() {
        let mut review = Review(vec![b' '; REVIEW_LIMIT - 2]);
        assert!(review.write_all("李".as_bytes()).is_err());
        review.write_all("é".as_bytes()).unwrap();
        assert_eq!(review.0.len(), REVIEW_LIMIT);
        assert!(review.write_all(b";").is_err());
    }
    #[test]
    fn sqlite_copies_only_the_requested_table_and_rows_after_review() {
        let dir = tempfile::tempdir().unwrap();
        let open = |file: &str| {
            let path = dir.path().join(file);
            std::fs::write(&path, []).unwrap();
            Connection::open(db::ConnectionConfig::Sqlite {
                path: path.to_string_lossy().into_owned(),
                statement_timeout: 0,
            })
            .unwrap()
        };
        let source = open("source.db");
        let target = Target::built_in(Engine::Sqlite);
        let run = |connection: &Connection, statement: &str| {
            connection
                .query(statement, &CancelToken::default(), Fetch::default())
                .unwrap()
        };
        run(
            &source,
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT, payload BLOB, amount INTEGER GENERATED ALWAYS AS (id + 2) STORED)",
        );
        run(
            &source,
            "INSERT INTO notes(id, body, payload) VALUES (1, 'I''m a ;', X'00FF'), (2, NULL, X'')",
        );
        run(&source, "CREATE INDEX by_body ON notes(body)");
        run(
            &source,
            "CREATE TRIGGER after_notes AFTER INSERT ON notes BEGIN SELECT 1; END",
        );
        let request = |name: Option<&str>, rows| CopyRequest {
            schema: "main".into(),
            table: "notes".into(),
            name: name.map(str::to_owned),
            rows,
            target,
            read_only: true,
            database: None,
        };
        let before = run(&source, "SELECT * FROM notes ORDER BY id").rows;
        for (name, rows) in [
            (Some("n\"1"), true),
            (Some("empty"), false),
            (None, true),
            (None, false),
        ] {
            let destination = if name.is_some() {
                source.clone()
            } else {
                open(if rows { "full.db" } else { "empty.db" })
            };
            let draft = request(name, rows)
                .prepare(source.clone(), &ExportProgress::default())
                .unwrap();
            assert!(
                !draft.contains("TRIGGER") && !draft.contains("INDEX"),
                "{draft}"
            );
            let table = target.engine.qualified("main", name.unwrap_or("notes"));
            assert!(
                destination
                    .query(
                        &format!("SELECT * FROM {table}"),
                        &CancelToken::default(),
                        Fetch::default()
                    )
                    .is_err()
            );
            for range in sql::queued_statements(target.engine, &draft, None) {
                run(&destination, &draft[range]);
            }
            let after = run(&destination, &format!("SELECT * FROM {table} ORDER BY id")).rows;
            if rows {
                assert_eq!(before, after, "{draft}");
                assert_eq!(
                    run(
                        &destination,
                        &format!("SELECT typeof(payload) FROM {table} WHERE id=1")
                    )
                    .rows[0]
                        .get(0),
                    Some("blob")
                );
            } else {
                assert!(after.is_empty());
            }
        }
        run(&source, "INSERT INTO notes(id, body) VALUES (3, X'01')");
        assert!(
            matches!(request(None, true).prepare(source.clone(), &ExportProgress::default()), Err(Ended::Failed(problem)) if problem.contains("storage class"))
        );
        run(
            &source,
            "CREATE TABLE generated_blob(id INTEGER, derived BLOB GENERATED ALWAYS AS ('hello') STORED)",
        );
        run(&source, "INSERT INTO generated_blob(id) VALUES (1)");
        let generated = CopyRequest {
            table: "generated_blob".into(),
            ..request(None, true)
        };
        let sql = generated
            .prepare(source.clone(), &ExportProgress::default())
            .unwrap();
        assert!(sql.contains("VALUES (1)"), "{sql}");
        run(&source, "CREATE TABLE dynamic_values(v)");
        run(&source, "INSERT INTO dynamic_values VALUES (42), (1.25)");
        let dynamic = |rows| CopyRequest {
            table: "dynamic_values".into(),
            ..request(None, rows)
        };
        assert!(
            dynamic(false)
                .prepare(source.clone(), &ExportProgress::default())
                .is_ok()
        );
        assert!(
            matches!(dynamic(true).prepare(source.clone(), &ExportProgress::default()), Err(Ended::Failed(problem)) if problem.contains("storage class"))
        );
        let cancelled = ExportProgress::default();
        cancelled.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            request(None, true).prepare(source, &cancelled),
            Err(Ended::Cancelled)
        );
    }
}
