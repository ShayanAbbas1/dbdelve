//! On-demand lookup of one referenced row. Keeping the result outside the tab
//! leaves its scroll, filter, selection and draft untouched.

use super::*;
use crate::db::{ForeignKey, IncomingKey, QueryResult};
use crate::i18n::t;
use crate::session::Routed;

pub(super) struct KeyPreview {
    profile: String,
    generation: u64,
    tab: u64,
    cell: (usize, usize),
    rows: std::sync::Weak<QueryResult>,
    title: String,
    check: u64,
    cancel: CancelToken,
    pub(super) fields: Option<Result<Vec<result_grid::Field>, String>>,
}

impl Drop for KeyPreview {
    fn drop(&mut self) {
        // A dismissed lookup still reading metadata need never issue the SELECT.
        self.cancel.ask();
    }
}

fn unavailable() -> DbError {
    DbError {
        message: t("key_preview.unavailable").into(),
        position: None,
    }
}

/// The structure lists column pairs without their constraint names. Two
/// columns pointing at the same table may be independent keys. Only the
/// parent's grouped metadata can tell us which pairs belong together.
fn whole_key<'a>(
    parts: &'a [(ForeignKey, Option<String>)],
    active: &str,
    schema: &str,
    table: &str,
    incoming: &[IncomingKey],
) -> Result<Vec<&'a str>, DbError> {
    let predicate = |from: &str, to: &str| {
        parts
            .iter()
            .find(|(key, _)| key.column == from && key.referenced_column == to)
            .ok_or_else(unavailable)?
            .1
            .as_deref()
            .ok_or_else(|| DbError {
                message: t("key_preview.incomplete").into(),
                position: None,
            })
    };
    if let [(key, _)] = parts {
        return Ok(vec![predicate(active, &key.referenced_column)?]);
    }
    let mut matches = incoming.iter().filter(|key| {
        key.schema == schema && key.table == table && key.columns.iter().any(|col| col == active)
    });
    let key = matches.next().ok_or_else(unavailable)?;
    if matches.next().is_some() || key.columns.len() != key.referenced_columns.len() {
        return Err(unavailable());
    }
    key.columns
        .iter()
        .zip(&key.referenced_columns)
        .map(|(from, to)| predicate(from, to))
        .collect()
}

fn lookup_sql(engine: Engine, schema: &str, table: &str, predicates: &[&str]) -> Option<String> {
    if predicates.is_empty() {
        return None;
    }
    // Never silently display the first of several matches on an unenforced key.
    let sql = explorer::preview_sql(engine, schema, table, &predicates.join(" AND "), Some(2), 0);
    if !sql::is_generated_select(engine, &sql)
        || sql::gate(&sql::classify(engine, &sql), Mode::ReadOnly, &[]).is_some()
    {
        return None;
    }
    sql::paged(engine, &sql, &[])
}

impl Workspace {
    pub(crate) fn preview_foreign_key(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(tab) = profile.session.active_object() else {
            return;
        };
        let ObjectBody::Relation {
            structure: StructureState::Loaded(structure),
            results,
            ..
        } = &tab.body
        else {
            return;
        };
        let grid = results.read(cx).delegate();
        let Some((row, col)) = grid.active() else {
            return;
        };
        if !grid.can_preview_key(row, col) {
            return;
        }
        let engine = profile.config.engine();
        let active = grid.columns()[col].name.clone();
        let mut keys = structure
            .foreign_keys
            .iter()
            .filter(|key| key.column == active);
        let Some(key) = keys.next() else { return };
        let routed = profile.connection_for(Tab::Object(tab.id));
        let error = if keys.next().is_some() {
            Some(t("key_preview.unavailable"))
        } else if !routed.is_available() {
            Some(t("session.the_connection_is_not_open"))
        } else {
            None
        };
        let schema = key.referenced_schema.clone();
        let table = key.referenced_table.clone();
        let parts: Vec<_> = structure
            .foreign_keys
            .iter()
            .filter(|key| key.referenced_schema == schema && key.referenced_table == table)
            .map(|key| {
                let data_type = structure
                    .columns
                    .iter()
                    .find(|column| column.name == key.column)
                    .map(|column| column.data_type.as_str());
                // A filter bar trims user input. A key's whitespace and even
                // the empty string are significant, so compare the literal directly.
                let predicate = grid.column_named(&key.column).and_then(|col| {
                    let value = grid.key_value(row, col)?;
                    // A staged edit has its own literal, not the stored cell's type.
                    if grid.pending_value(row, col).is_some() {
                        return sql::sql_equality(
                            engine.spec(),
                            &key.referenced_column,
                            &value,
                            data_type,
                        );
                    }
                    let storage = grid
                        .result()
                        .cell_types
                        .get(row)
                        .and_then(|tags| tags.get(col))
                        .copied();
                    sql::key_equality(engine, &key.referenced_column, &value, data_type, storage)
                });
                (key.clone(), predicate)
            })
            .collect();
        let source_schema = tab.schema.clone();
        let source_table = tab.name.clone();
        let id = profile.id.clone();
        let generation = profile.generation;
        let bound = !matches!(routed, Routed::Own(_));
        let cancel = if bound {
            CancelToken::alongside()
        } else {
            CancelToken::default()
        };
        let check = self.reference_checks + 1;
        self.key_preview = Some(KeyPreview {
            profile: id.clone(),
            generation,
            tab: tab.id,
            cell: (row, col),
            rows: Arc::downgrade(&grid.shared_result()),
            title: engine.qualified(&schema, &table),
            check,
            cancel: cancel.clone(),
            fields: error.map(|message| Err(message.to_string())),
        });
        self.reference_checks = check;
        cx.notify();
        if error.is_some() {
            return;
        }
        let task = self.run_routed(
            &id,
            generation,
            routed,
            move |connection| {
                let incoming = if parts.len() > 1 {
                    connection.incoming_keys_cancellable(&schema, &table, &cancel)?
                } else {
                    Vec::new()
                };
                let predicates =
                    whole_key(&parts, &active, &source_schema, &source_table, &incoming)?;
                let sql =
                    lookup_sql(engine, &schema, &table, &predicates).ok_or_else(|| DbError {
                        message: t("key_preview.unsafe").into(),
                        position: None,
                    })?;
                if cancel.is_asked() {
                    return Err(unavailable());
                }
                if bound {
                    connection.generated_bound(None, &sql, &cancel, None, None)
                } else {
                    connection.generated(&sql, &cancel, None, None)
                }
            },
            cx,
        );
        cx.spawn(async move |workspace, cx| {
            let result = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(view) = workspace
                    .key_preview
                    .as_mut()
                    .filter(|view| view.check == check)
                else {
                    return;
                };
                view.fields = Some(match result {
                    Err(error) => Err(error.message),
                    Ok(result) if result.rows.is_empty() => Err(t("key_preview.missing").into()),
                    Ok(result) if result.rows.len() != 1 => Err(t("key_preview.multiple").into()),
                    Ok(result) => Ok(ResultGrid::new(result, Mode::ReadOnly)
                        .with_engine(engine)
                        .fields(0)),
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn dismiss_stale_key_preview(&mut self, cx: &App) {
        let Some(view) = &self.key_preview else {
            return;
        };
        if let Some(profile) = self.profile()
            && profile.id == view.profile
            && profile.generation == view.generation
            && let Some(tab) = profile.session.active_object()
            && tab.id == view.tab
            && let ObjectBody::Relation { results, .. } = &tab.body
        {
            let grid = results.read(cx).delegate();
            if grid.active() == Some(view.cell) && std::ptr::eq(grid.result(), view.rows.as_ptr()) {
                return;
            }
        }
        self.key_preview = None;
    }

    pub(super) fn close_key_preview(&mut self, cx: &mut Context<Self>) {
        self.key_preview = None;
        cx.notify();
    }

    pub(super) fn render_key_preview(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = self.key_preview.as_ref()?;
        let theme = popup_theme(cx);
        let text = px(layout::chrome(layout::TEXT_SM));
        let body = div()
            .id(("key-preview", view.check as usize))
            .text_size(text)
            .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
            .overflow_y_scroll();
        let body = match &view.fields {
            None => body
                .text_color(theme.text_muted)
                .child(t("key_preview.reading")),
            Some(Err(message)) => body.child(message.clone()),
            Some(Ok(fields)) => {
                body.children(fields.iter().enumerate().map(|(index, field)| {
                    div()
                        .py(px(layout::SPACE_SM))
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .flex()
                                .gap(px(layout::SPACE_SM))
                                .child(div().text_color(theme.text_muted).child(field.name.clone()))
                                .children(field.data_type.clone().map(|ty| {
                                    div().ml_auto().text_color(theme.text_faint).child(ty)
                                })),
                        )
                        .child(views::field_value(
                            div()
                                .font_family(fonts(cx).grid.clone())
                                .text_size(px(layout::grid(layout::TEXT_SM))),
                            field,
                            format!("key-preview-{}-{index}", view.check).into(),
                            index as u64,
                            theme,
                            cx,
                        ))
                }))
            }
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(theme)
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(view.title.clone()),
                        )
                        .child(body)
                        .child(
                            div().flex().justify_end().child(
                                self.choice(
                                    "key-preview",
                                    0,
                                    button(
                                        "close-key-preview",
                                        t("palette.close"),
                                        Tone::Primary,
                                        Control::Standard,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |workspace, _, _, cx| workspace.close_key_preview(cx),
                                    )),
                                    theme,
                                ),
                            ),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_preview_checks_and_pages_a_cross_schema_read() {
        let engine = Engine::SqlServer;
        let sql = lookup_sql(engine, "other", "birds", &["\"id\" = 7"]).unwrap();
        assert!(sql.contains("\"other\".\"birds\""));
        assert!(sql.ends_with("FETCH NEXT 2 ROWS ONLY"));
        assert!(lookup_sql(engine, "other", "birds", &[]).is_none());
        assert!(lookup_sql(engine, "other", "birds", &["1=1; DELETE FROM t"]).is_none());
    }

    #[test]
    fn key_preview_only_spells_valid_storage_values_as_numbers() {
        for engine in [Engine::Sqlite, Engine::Turso] {
            let predicate = |tag, value: &str| {
                sql::key_equality(
                    engine,
                    "id",
                    &NewValue::Value(value.to_string().into()),
                    None,
                    Some(tag),
                )
            };
            assert_eq!(predicate("integer", "7").as_deref(), Some("\"id\" = 7"));
            assert_eq!(predicate("text", "7").as_deref(), Some("\"id\" = '7'"));
            assert_eq!(predicate("real", "7.0").as_deref(), Some("\"id\" = 7.0"));
            assert!(predicate("integer", "7 OR 1=1").is_none());
            assert!(predicate("integer", "9223372036854775808").is_none());
            assert!(predicate("real", "NaN").is_none());
            assert!(predicate("real", "1e9999").is_none());
        }
    }

    #[test]
    fn key_preview_keeps_two_keys_to_the_same_table_separate() {
        let part = |column: &str, predicate: &str| {
            (
                ForeignKey {
                    column: column.into(),
                    referenced_schema: "people".into(),
                    referenced_table: "users".into(),
                    referenced_column: "id".into(),
                },
                Some(predicate.to_string()),
            )
        };
        let incoming = |column: &str| IncomingKey {
            schema: "shop".into(),
            table: "orders".into(),
            columns: vec![column.into()],
            referenced_columns: vec!["id".into()],
        };
        let parts = [part("buyer", "id = 2"), part("seller", "id = 1")];
        let incoming = [incoming("seller"), incoming("buyer")];
        assert_eq!(
            whole_key(&parts, "buyer", "shop", "orders", &incoming).unwrap(),
            ["id = 2"]
        );
        assert!(whole_key(&parts, "buyer", "shop", "orders", &[]).is_err());
    }
}
