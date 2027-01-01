//! The dialog a schema export is chosen in: which tables, and their structure,
//! their rows or both.

use std::collections::HashMap;

use gpui::{ElementId, ScrollHandle, SharedString};
use gpui_component::checkbox::Checkbox;
use gpui_component::scroll::{Scrollbar, ScrollbarMode};

use super::schema::{Ordered, SchemaRequest, cycle_refusal, export_order};
use super::*;
use crate::db::{ForeignKey, ForeignKeyReplay, RelationKind};

pub(crate) struct SchemaExportDialog {
    pub(super) copy: Option<super::table_copy::TableCopy>,
    pub(crate) schema: String,
    /// Every plain table, in catalog order, and whether it is ticked.
    pub(crate) tables: Vec<(String, bool)>,
    /// The partitioned tables, named rather than offered.
    pub(crate) partitioned: Vec<String>,
    pub(crate) structure: bool,
    pub(crate) rows: bool,
    /// Each table's foreign keys, read on a session of its own when the dialog opens.
    pub(crate) keys: Loading<HashMap<String, Vec<ForeignKey>>>,
    /// Which read `keys` waits for, so a closed dialog's read is dropped.
    pub(crate) generation: u64,
    tables_scroll: ScrollHandle,
}

pub(crate) enum Loading<T> {
    Reading,
    Read(T),
    Failed(String),
}

impl SchemaExportDialog {
    pub(super) fn new(
        schema: String,
        tables: Vec<String>,
        partitioned: Vec<String>,
        generation: u64,
    ) -> Self {
        Self {
            copy: None,
            schema,
            tables: tables.into_iter().map(|table| (table, true)).collect(),
            partitioned,
            structure: true,
            rows: true,
            keys: Loading::Reading,
            generation,
            tables_scroll: ScrollHandle::default(),
        }
    }

    fn ticked(&self) -> impl Iterator<Item = &String> {
        self.tables
            .iter()
            .filter(|(_, ticked)| *ticked)
            .map(|(name, _)| name)
    }

    /// What Export would write, or why it is disabled.
    pub(crate) fn request(&self) -> Result<SchemaRequest, &'static str> {
        let tables: Vec<String> = self.ticked().cloned().collect();
        if tables.is_empty() {
            return Err(crate::i18n::t(
                "exports.schema_dialog.tick_at_least_one_table",
            ));
        }
        if !self.structure && !self.rows {
            return Err(crate::i18n::t(
                "exports.schema_dialog.tick_structure_rows_or_both",
            ));
        }
        Ok(SchemaRequest {
            tables,
            structure: self.structure,
            rows: self.rows,
            partitioned: self.partitioned.clone(),
        })
    }

    /// The dialog's warnings: partitioned tables, missing references and,
    /// rows only, cycles.
    pub(crate) fn warnings(&self, engine: Engine) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.partitioned.is_empty() {
            warnings.push(crate::i18n::tf(
                "exports.schema_dialog.partitioned_tables_are_not_exported_yet",
                &[("self_partitioned_join", &(self.partitioned.join(", ")))],
            ));
        }
        let Some(ordered) = self.ordered() else {
            return warnings;
        };
        if !ordered.missing.is_empty() {
            warnings.push(crate::i18n::tf(
                "exports.schema_dialog.referenced_but_not_exported",
                &[("ordered_missing_join", &(ordered.missing.join(", ")))],
            ));
        }
        // With the structure the keys come after the rows, and with the checks
        // off or none enforced no order of the rows fails.
        let order_matters = Target::built_in(engine)
            .exports_schema()
            .is_some_and(|export| {
                matches!(
                    export.foreign_keys,
                    ForeignKeyReplay::AddedAfterRows | ForeignKeyReplay::RefusesCycles
                )
            });
        if !self.structure && order_matters && !ordered.cyclic.is_empty() {
            warnings.push(crate::i18n::tf(
                "exports.schema_dialog.these_tables_reference_each_other_so_their",
                &[("ordered_cyclic_join", &(ordered.cyclic.join(", ")))],
            ));
        }
        warnings
    }

    /// Why the engine would refuse the file as ticked, said before the save
    /// panel rather than after it.
    pub(crate) fn refusal(&self, engine: Engine) -> Option<String> {
        let refuses = Target::built_in(engine)
            .exports_schema()
            .is_some_and(|export| export.foreign_keys == ForeignKeyReplay::RefusesCycles);
        if !refuses || !self.structure {
            return None;
        }
        let ordered = self.ordered()?;
        (!ordered.cyclic.is_empty()).then(|| cycle_refusal(&ordered.cyclic))
    }

    /// The ticked tables as the file would order them, once their keys are read.
    fn ordered(&self) -> Option<Ordered> {
        let Loading::Read(keys) = &self.keys else {
            return None;
        };
        let ticked = self
            .ticked()
            .map(|name| (name.clone(), keys.get(name).cloned().unwrap_or_default()))
            .collect();
        Some(export_order(&self.schema, ticked, self.rows))
    }

    fn landed(&mut self, generation: u64, keys: Result<HashMap<String, Vec<ForeignKey>>, String>) {
        if generation != self.generation {
            return;
        }
        self.keys = match keys {
            Ok(keys) => Loading::Read(keys),
            Err(error) => Loading::Failed(error),
        };
    }
}

impl Workspace {
    /// The dialog over `schema`'s plain tables, every one ticked. A view, a
    /// partitioned table and its partitions, or anything else the catalog
    /// lists is left out, as the file's header says; a partitioned table is
    /// named in the dialog too. Each table's foreign keys are read behind it, so
    /// it can say what the tables ticked point at and leave unwritten.
    ///
    /// `database` is the one the schema was listed under. The export names no
    /// database and reads the connection's own, so, as a relation's export,
    /// it is refused when that is no longer the one: a switch that landed
    /// while the menu or the palette was up would otherwise write another
    /// database's schema of the same name.
    pub(crate) fn open_schema_export(
        &mut self,
        database: Option<String>,
        schema: String,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        if let Some(refusal) =
            super::export_moved_refusal(database.as_deref(), profile.active_database())
        {
            self.note(refusal, cx);
            return;
        }
        let engine = profile.config.engine();
        let refused = |reason: &str| {
            crate::i18n::tf(
                "exports.schema.the_schema_was_not_exported",
                &[("reason", &reason)],
            )
        };
        if profile.config.target().exports_schema().is_none() {
            let reason = crate::i18n::t("exports.schema.this_engine_s_structure_does_not_run");
            self.note(refused(reason), cx);
            return;
        }
        let Some(catalog) = self.catalog() else {
            self.note(
                refused(crate::i18n::t(
                    "exports.schema_dialog.its_tables_have_not_been_read_yet",
                )),
                cx,
            );
            return;
        };
        let relations = catalog
            .schemas
            .iter()
            .find(|each| each.name == schema)
            .map(|found| found.relations.as_slice())
            .unwrap_or_default();
        let of_kind = |kind: RelationKind| -> Vec<String> {
            relations
                .iter()
                .filter(|relation| relation.kind == kind && relation.partition_of.is_none())
                .map(|relation| relation.name.clone())
                .collect()
        };
        // ponytail: a partitioned table and its partitions are named, not
        // written: that needs each partition's `PARTITION OF … FOR VALUES`,
        // which Postgres `ddl`'s ponytail says `relpartbound` holds.
        let (tables, partitioned) = (
            of_kind(RelationKind::Table),
            of_kind(RelationKind::PartitionedTable),
        );
        if tables.is_empty() {
            self.note(
                refused(crate::i18n::t("exports.schema_dialog.it_has_no_tables")),
                cx,
            );
            return;
        }
        let refusal = tables.iter().find_map(|table| {
            relation_refetch(engine, &schema, table, "", &[], &[])
                .and_then(|refetch| self.cleared(refetch))
                .err()
        });
        if let Some(reason) = refusal {
            self.note(refused(reason), cx);
            return;
        }
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let Some(connection) = profile.connection() else {
            self.note(
                refused(crate::i18n::t("exports.schema.the_connection_is_not_open")),
                cx,
            );
            return;
        };
        let (id, generation) = (profile.id.clone(), profile.generation);
        profile.session.last_schema_export += 1;
        let read = profile.session.last_schema_export;
        profile.session.schema_export = Some(SchemaExportDialog::new(
            schema.clone(),
            tables.clone(),
            partitioned,
            read,
        ));
        cx.notify();

        let task = spawn_blocking(cx.background_executor(), move || {
            read_keys(&connection, &schema, &tables)
        });
        cx.spawn(async move |workspace, cx| {
            let keys = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                if let Some(dialog) = &mut profile.session.schema_export {
                    dialog.landed(read, keys);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn edit_schema_export(
        &mut self,
        edit: impl FnOnce(&mut SchemaExportDialog),
        cx: &mut Context<Self>,
    ) {
        if let Some(dialog) = self
            .profile_mut()
            .and_then(|profile| profile.session.schema_export.as_mut())
        {
            edit(dialog);
            cx.notify();
        }
    }

    /// Export, once the keys are read and something is ticked: the save
    /// panel asks where, and the export runs as the dialog left it.
    pub(crate) fn answer_schema_export(&mut self, cx: &mut Context<Self>) {
        // Unconditional, as `answer_pending_export`'s is.
        cx.notify();
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let Some(dialog) = &profile.session.schema_export else {
            return;
        };
        if dialog.copy.is_some() || matches!(dialog.keys, Loading::Reading) {
            return;
        }
        let Ok(request) = dialog.request() else {
            return;
        };
        if dialog.refusal(profile.config.engine()).is_some() {
            return;
        }
        let schema = dialog.schema.clone();
        profile.session.schema_export = None;
        let (id, generation) = (profile.id.clone(), profile.generation);
        let chosen = choose_path(&schema, ExportFormat::Inserts.extension(), cx);
        cx.spawn(async move |workspace, cx| {
            let Some(path) = chosen.await else {
                return;
            };
            _ = workspace.update(cx, |workspace, cx| {
                workspace.start_schema_export(&id, generation, schema, request, path, cx);
            });
        })
        .detach();
    }

    pub(crate) fn cancel_schema_export(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .is_some_and(|profile| profile.session.schema_export.take().is_some());
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub(crate) fn render_schema_export(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let profile = self.profile()?;
        let open = profile.session.schema_export.as_ref()?;
        if let Some(copy) = &open.copy {
            return Some(self.render_table_copy(open, copy, cx));
        }
        let request = open.request();
        let reading = matches!(open.keys, Loading::Reading);
        let refusal = open.refusal(profile.config.engine());
        let exports = !reading && request.is_ok() && refusal.is_none();
        let mut notes = match &open.keys {
            Loading::Reading => vec![(
                crate::i18n::t("exports.schema_dialog.reading_each_table_s_foreign_keys").into(),
                t.text_muted,
            )],
            Loading::Failed(error) => vec![(
                crate::i18n::tf(
                    "exports.schema_dialog.could_not_read_the_foreign_keys",
                    &[("error", &error)],
                ),
                t.danger,
            )],
            Loading::Read(_) => Vec::new(),
        };
        notes.extend(
            open.warnings(profile.config.engine())
                .into_iter()
                .map(|warning| (warning, t.text)),
        );
        notes.extend(refusal.map(|reason| (reason, t.danger)));
        if let Err(reason) = request {
            notes.push((reason.to_string(), t.text_muted));
        }
        let muted = |text: String| {
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(text)
        };
        let select = |id: &'static str, label: &'static str, on: bool| {
            button(id, label, Tone::Quiet, Control::Compact, t).on_click(cx.listener(
                move |workspace, _, _, cx| {
                    workspace.edit_schema_export(
                        |dialog| {
                            for (_, ticked) in &mut dialog.tables {
                                *ticked = on;
                            }
                        },
                        cx,
                    );
                },
            ))
        };
        let (select_all, select_none) = (
            select(
                "schema-export-all",
                crate::i18n::t("exports.schema_dialog.select_all"),
                true,
            ),
            select(
                "schema-export-none",
                crate::i18n::t("exports.schema_dialog.select_none"),
                false,
            ),
        );

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(
                            t,
                            crate::i18n::t("exports.schema_dialog.export_schema_as_sql"),
                        ))
                        .child(muted(open.schema.clone()))
                        .child(
                            div()
                                .flex()
                                .gap(px(layout::SPACE_MD))
                                .child(checkbox(
                                    "schema-export-structure",
                                    crate::i18n::t("toolbar.structure"),
                                    open.structure,
                                    |dialog, on| dialog.structure = on,
                                    cx,
                                ))
                                .child(checkbox(
                                    "schema-export-rows",
                                    crate::i18n::t("exports.schema_dialog.rows"),
                                    open.rows,
                                    |dialog, on| dialog.rows = on,
                                    cx,
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(layout::SPACE_SM))
                                .child(select_all)
                                .child(select_none),
                        )
                        // The bar shows at rest, not only while scrolling: a
                        // list cut off at a row boundary reads as complete.
                        .child(
                            div()
                                .relative()
                                .child(
                                    div()
                                        .id("schema-export-tables")
                                        .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                        .overflow_y_scroll()
                                        .track_scroll(&open.tables_scroll)
                                        .flex()
                                        .flex_col()
                                        .gap(px(layout::SPACE_XS))
                                        .children(open.tables.iter().enumerate().map(
                                            |(index, (name, ticked))| {
                                                checkbox(
                                                    ("schema-export-table", index),
                                                    name.clone(),
                                                    *ticked,
                                                    move |dialog, on| {
                                                        if let Some((_, ticked)) =
                                                            dialog.tables.get_mut(index)
                                                        {
                                                            *ticked = on;
                                                        }
                                                    },
                                                    cx,
                                                )
                                            },
                                        )),
                                )
                                .child(
                                    Scrollbar::vertical(&open.tables_scroll)
                                        .mode(ScrollbarMode::Always),
                                ),
                        )
                        .children(
                            notes
                                .into_iter()
                                .map(|(note, color)| muted(note).text_color(color)),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    button(
                                        "cancel-schema-export",
                                        crate::i18n::t("menu.cancel"),
                                        Tone::Quiet,
                                        Control::Standard,
                                        t,
                                    )
                                    .on_click(cx.listener(
                                        |workspace, _, _, cx| {
                                            workspace.cancel_schema_export(cx);
                                        },
                                    )),
                                )
                                // Quiet while disabled, as Run is in the
                                // apply review.
                                .child(
                                    button(
                                        "schema-export",
                                        crate::i18n::t("diagram_view.export"),
                                        if exports { Tone::Primary } else { Tone::Quiet },
                                        Control::Standard,
                                        t,
                                    )
                                    .disabled(!exports)
                                    .on_click(cx.listener(
                                        |workspace, _, _, cx| {
                                            workspace.answer_schema_export(cx);
                                        },
                                    )),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// Dressed as the import dialog's.
pub(super) fn checkbox(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    edit: impl Fn(&mut SchemaExportDialog, bool) + 'static,
    cx: &mut Context<Workspace>,
) -> Checkbox {
    Checkbox::new(id)
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .font_weight(FontWeight::MEDIUM)
        .label(label.into())
        .checked(checked)
        .on_click(cx.listener(move |workspace, on: &bool, _, cx| {
            let on = *on;
            workspace.edit_schema_export(|dialog| edit(dialog, on), cx);
        }))
}

/// Each of `tables`' foreign keys, on a session of its own, as the export
/// reads them again.
fn read_keys(
    connection: &Connection,
    schema: &str,
    tables: &[String],
) -> Result<HashMap<String, Vec<ForeignKey>>, String> {
    let own = connection.apart().map_err(|error| error.to_string())?;
    tables
        .iter()
        .map(|name| {
            let structure = own
                .structure(schema, name)
                .map_err(|error| format!("{name}: {error}"))?;
            Ok((name.clone(), structure.foreign_keys))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(table: &str) -> ForeignKey {
        ForeignKey {
            column: "ref_id".into(),
            referenced_schema: "s".into(),
            referenced_table: table.into(),
            referenced_column: "id".into(),
        }
    }

    fn dialog(keys: &[(&str, Vec<ForeignKey>)]) -> SchemaExportDialog {
        let mut dialog = SchemaExportDialog::new(
            "s".into(),
            keys.iter().map(|(name, _)| name.to_string()).collect(),
            Vec::new(),
            1,
        );
        dialog.landed(
            1,
            Ok(keys
                .iter()
                .map(|(name, keys)| (name.to_string(), keys.clone()))
                .collect()),
        );
        dialog
    }

    fn tick(dialog: &mut SchemaExportDialog, table: &str, ticked: bool) {
        for (name, on) in &mut dialog.tables {
            if name == table {
                *on = ticked;
            }
        }
    }

    #[test]
    fn nothing_ticked_exports_nothing() {
        let mut dialog = dialog(&[("a", vec![]), ("b", vec![])]);
        assert_eq!(
            dialog.request(),
            Ok(SchemaRequest {
                tables: vec!["a".into(), "b".into()],
                structure: true,
                rows: true,
                partitioned: Vec::new(),
            })
        );
        dialog.structure = false;
        dialog.rows = false;
        assert_eq!(dialog.request(), Err("Tick Structure, Rows or both."));
        dialog.rows = true;
        tick(&mut dialog, "a", false);
        tick(&mut dialog, "b", false);
        assert_eq!(dialog.request(), Err("Tick at least one table."));
    }

    #[test]
    fn the_dialog_names_tables_a_ticked_one_points_at() {
        let mut dialog = dialog(&[("customers", vec![]), ("orders", vec![key("customers")])]);
        assert_eq!(dialog.warnings(Engine::Postgres), Vec::<String>::new());
        tick(&mut dialog, "customers", false);
        assert_eq!(
            dialog.warnings(Engine::Postgres),
            vec!["Referenced but not exported: customers.".to_string()]
        );
    }

    #[test]
    fn a_rows_only_cycle_is_warned_where_order_matters() {
        let mut dialog = dialog(&[("a", vec![key("b")]), ("b", vec![key("a")])]);
        let cycle = "These tables reference each other, so their rows may not run back in this order: a, b.";
        // With the structure, the keys come after the rows.
        assert_eq!(dialog.warnings(Engine::Postgres), Vec::<String>::new());
        dialog.structure = false;
        assert_eq!(dialog.warnings(Engine::Postgres), vec![cycle.to_string()]);
        assert_eq!(dialog.warnings(Engine::MySql), Vec::<String>::new());
    }

    #[test]
    fn partitioned_tables_are_named_as_not_exported_and_carried_to_the_header() {
        let mut dialog = SchemaExportDialog::new(
            "s".into(),
            vec!["a".into()],
            vec!["events".into(), "logs".into()],
            1,
        );
        let note = "Partitioned tables are not exported yet: events, logs.".to_string();
        // Before the keys are read, as the catalog already said.
        assert_eq!(dialog.warnings(Engine::Postgres), vec![note.clone()]);
        dialog.landed(1, Ok(HashMap::new()));
        assert_eq!(dialog.warnings(Engine::Postgres), vec![note]);
        assert_eq!(
            dialog.request().map(|request| request.partitioned),
            Ok(vec!["events".to_string(), "logs".to_string()])
        );
    }

    #[test]
    fn a_cycle_an_engine_refuses_disables_export_with_the_reason() {
        let mut dialog = dialog(&[("plain", vec![]), ("employees", vec![key("employees")])]);
        let reason = "employees reference each other or themselves, so no order of them runs back.";
        assert_eq!(dialog.refusal(Engine::DuckDb).as_deref(), Some(reason));
        assert_eq!(dialog.refusal(Engine::Postgres), None);
        tick(&mut dialog, "employees", false);
        assert_eq!(dialog.refusal(Engine::DuckDb), None);
        tick(&mut dialog, "employees", true);
        // Rows alone run back in any order the engine checks as they land.
        dialog.structure = false;
        assert_eq!(dialog.refusal(Engine::DuckDb), None);
    }

    #[test]
    fn keys_landing_for_a_closed_dialog_are_dropped() {
        let mut dialog = SchemaExportDialog::new("s".into(), vec!["a".into()], Vec::new(), 2);
        dialog.landed(1, Ok(HashMap::new()));
        assert!(matches!(dialog.keys, Loading::Reading));
        dialog.landed(2, Err("gone".into()));
        assert!(matches!(&dialog.keys, Loading::Failed(error) if error == "gone"));
    }
}
