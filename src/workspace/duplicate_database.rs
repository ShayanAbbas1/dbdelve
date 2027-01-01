//! A copy is a new, editable query, never an implicit run.

use super::*;

impl Workspace {
    pub(crate) fn duplicate_database(
        &mut self,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(connection) = profile.connection() else {
            self.note(
                crate::i18n::t("duplicate_database.connect_before_duplicating_a_database").into(),
                cx,
            );
            return;
        };
        let target = profile.config.target();
        let source = database
            .or_else(|| profile.active_database())
            .unwrap_or_default();
        if !target.duplicate_to_file() && source.is_empty() {
            self.note(
                crate::i18n::t("duplicate_database.select_a_database_to_duplicate_first").into(),
                cx,
            );
            return;
        }
        let (id, generation) = (profile.id.clone(), profile.generation);
        let file = target
            .duplicate_to_file()
            .then(|| exports::choose_path("copy", "sqlite", cx));
        cx.spawn_in(window, async move |workspace, cx| {
            let file = match file {
                Some(chosen) => match chosen.await {
                    Some(path) => Some(path),
                    None => return,
                },
                None => None,
            };
            let result = spawn_blocking(cx.background_executor(), move || {
                target.duplicate_sql(&connection, &source, file.as_deref())
            })
            .await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                if !workspace
                    .profile()
                    .is_some_and(|profile| profile.id == id && profile.generation == generation)
                {
                    workspace.note(
                        crate::i18n::t(
                            "duplicate_database.the_active_connection_changed_discarded_the_draft",
                        )
                        .into(),
                        cx,
                    );
                    return;
                }
                match result {
                    Ok(sql) => {
                        if let Some(tab) = workspace.create_query_tab(None, sql, window, cx) {
                            workspace.activate_tab(tab, window, cx);
                        }
                    }
                    Err(message) => workspace.note(message, cx),
                }
            });
        })
        .detach();
    }
}
