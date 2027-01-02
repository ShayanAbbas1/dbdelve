//! Import Rows: the dialog's life on the workspace, from the file prompt
//! through the background checks of the file to the run that sends it.
//!
//! Everything here finds its dialog by profile id rather than through the
//! profile in front: a check or a chunk lands whenever it lands, and the
//! profile in front by then may be another one.

use std::time::{Duration, Instant};

use gpui::PathPromptOptions;

use super::import_dialog::{import_blocked, new_preview, show_preview, show_preview_row};
use super::*;
use crate::import_rows::{
    Delimiter, Format, Options, Outcome, Plan, Run, Spellings, Step, TargetColumn, detect, pasted,
    prepare, send,
};
use crate::session::{ImportDialog, ImportInputs, ImportPhase, ImportSource};

/// How long the options sit still before the file is read again, so a word
/// typed into a field re-reads once rather than per keystroke.
const RECHECK_DELAY: Duration = Duration::from_millis(150);

impl Workspace {
    /// The palette's and File menu's way in: into the table the object tab in
    /// front shows.
    pub(crate) fn import_rows(
        &mut self,
        _: &ImportRows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((database, schema, table)) = self.import_target(cx) {
            self.import_rows_into(database, schema, table, window, cx);
        }
    }

    /// Import Rows over what the clipboard holds rather than a file. It opens
    /// the same dialog, so nothing is written before the user has seen it.
    pub(crate) fn import_rows_from_clipboard(
        &mut self,
        _: &ImportRowsFromClipboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((database, schema, table)) = self.import_target(cx) else {
            return;
        };
        if !self.import_slot_free(cx) {
            return;
        }
        let Some((profile, generation)) = self
            .profile()
            .map(|profile| (profile.id.clone(), profile.generation))
        else {
            return;
        };
        let (text, metadata) = match views::read_clipboard(cx) {
            Some((text, metadata)) => (Some(text), metadata),
            None => (None, None),
        };
        let documents = self.engine().takes_new_fields();
        let request = self.import_requests;
        let reading = cx.background_executor().spawn(async move {
            text.and_then(|text| pasted(&text, metadata.as_deref(), documents))
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let read = reading.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                if workspace.import_requests != request {
                    return;
                }
                // A database switched meanwhile has a same-named table that is
                // not the one asked for.
                let Some(found) = workspace.issued_to(&profile, generation) else {
                    return;
                };
                // Opened while the paste was read: the user's, not the paste's to replace.
                if found.session.import_rows.is_some() {
                    return;
                }
                match read {
                    Some((format, bytes, problems)) => {
                        let source = ImportSource::Clipboard(problems);
                        workspace.open_import(
                            profile, database, schema, table, source, format, bytes, window, cx,
                        );
                    }
                    None => {
                        found.session.notice = Some(
                            crate::i18n::t("import_rows.the_clipboard_holds_no_rows_to_import")
                                .into(),
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn importable_object(&self, cx: &App) -> Option<&ObjectTab> {
        let profile = self.profile()?;
        profile.session.active_object().filter(|tab| {
            tab.takes_imports(profile.config.target()) && profile.session.shows_table(cx)
        })
    }

    /// The table the object tab in front shows, with the database it is in
    /// when that is not the connection's own, if rows can be imported into
    /// it, or a notice saying why not.
    fn import_target(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(Option<String>, String, String)> {
        if let Some(tab) = self.importable_object(cx) {
            return Some((tab.database.clone(), tab.schema.clone(), tab.name.clone()));
        }
        let message = match self
            .profile()
            .and_then(|profile| profile.session.active_object())
        {
            Some(tab) if tab.takes_imports(self.target()) => {
                crate::i18n::t("import_rows.switch_to_table_to_import_rows")
            }
            Some(_) => crate::i18n::t("import_rows.this_view_takes_no_imported_rows"),
            None => crate::i18n::t("import_rows.open_a_table_to_import_rows_into"),
        };
        self.note(message.into(), cx);
        None
    }

    /// Offer the file prompt for an import into `schema.table`, opening
    /// nothing else: the dialog reads the table's columns itself.
    pub(crate) fn import_rows_into(
        &mut self,
        database: Option<String>,
        schema: String,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.import_slot_free(cx) {
            let database = self.elsewhere(database);
            self.prompt_import_file(database, schema, table, window, cx);
        }
    }

    /// Whether a new import may open. Silent when a dialog is already open,
    /// which is in front of the user.
    fn import_slot_free(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.require(Mode::ReadWrite, cx) {
            return false;
        }
        self.clear_notice();
        let Some(profile) = self.profile() else {
            return false;
        };
        // A session holds one dialog, and replacing a running one would drop
        // its connection mid-import.
        if let Some(running) = self.running_import_into(&profile.id) {
            self.note(
                crate::i18n::tf(
                    "import_rows.an_import_into_is_running",
                    &[("running", &running)],
                ),
                cx,
            );
            return false;
        }
        if profile.session.import_rows.is_some() {
            return false;
        }
        self.import_requests += 1;
        true
    }

    /// Whether the import dialog covers the tab in front, where whatever acts
    /// on that tab's buffer or grid would act out of sight, or open under it.
    pub(crate) fn import_covers(&self) -> bool {
        self.profile()
            .is_some_and(|profile| profile.session.import_rows.is_some())
    }

    /// `` `schema.table` ``, while `profile` has an import running. What would
    /// end the run's session or the dialog it reports to is refused meanwhile:
    /// a reconnect, a database switch, a second import.
    pub(crate) fn running_import_into(&self, profile: &str) -> Option<String> {
        let found = self.profiles.iter().find(|found| found.id == profile)?;
        let dialog = found.session.import_rows.as_ref()?;
        matches!(dialog.phase, ImportPhase::Running { .. })
            .then(|| format!("`{}.{}`", dialog.schema, dialog.table))
    }

    /// Ask for a file to import into `schema.table`. A dismissed picker does
    /// nothing.
    pub(crate) fn prompt_import_file(
        &mut self,
        database: Option<String>,
        schema: String,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((profile, generation)) = self
            .profile()
            .map(|profile| (profile.id.clone(), profile.generation))
        else {
            return;
        };
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::i18n::t("settings.button.import").into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let chosen = chosen.await;
            _ = workspace.update_in(cx, |workspace, window, cx| match chosen {
                Ok(Ok(Some(paths))) => {
                    if workspace.issued_to(&profile, generation).is_none() {
                        return;
                    }
                    if let Some(path) = paths.into_iter().next() {
                        workspace
                            .open_import_file(profile, database, schema, table, path, window, cx);
                    }
                }
                Ok(Err(error)) => workspace.note(error.to_string(), cx),
                Ok(Ok(None)) | Err(_) => {}
            });
        })
        .detach();
    }

    /// Read `path` and open `profile`'s dialog on it, in place of whatever
    /// the dialog held.
    // The table is named by its database, schema and name, and the dialog
    // opened on it carries all three: a struct would be a type these two
    // functions and the dialog's field list spell out one more time.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_import_file(
        &mut self,
        profile: String,
        database: Option<String>,
        schema: String,
        table: String,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(format) = detect(&path) else {
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            self.note(
                crate::i18n::tf("import_rows.is_not_a_csv_tsv_or_json", &[("name", &name)]),
                cx,
            );
            return;
        };
        let Some(generation) = self
            .profiles
            .iter()
            .find(|found| found.id == profile)
            .map(|found| found.generation)
        else {
            return;
        };
        self.import_requests += 1;
        let request = self.import_requests;
        // ponytail: whole file in memory; stream rows if multi-GB imports matter
        let read = spawn_blocking(cx.background_executor(), {
            let path = path.clone();
            move || std::fs::read(&path)
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let read = read.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                if workspace.import_requests != request
                    || workspace.issued_to(&profile, generation).is_none()
                {
                    return;
                }
                match read {
                    Ok(bytes) => {
                        let source = ImportSource::File(path);
                        workspace.open_import(
                            profile, database, schema, table, source, format, bytes, window, cx,
                        );
                    }
                    Err(error) => {
                        if let Some(found) = workspace.profiles.iter_mut().find(|p| p.id == profile)
                        {
                            found.session.notice = Some(crate::i18n::tf(
                                "import_rows.could_not_read",
                                &[("path", &(path.display())), ("error", &error)],
                            ));
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// Open `profile`'s dialog on `bytes`, in place of whatever it held, then
    /// read the table's columns for it.
    #[allow(clippy::too_many_arguments)]
    fn open_import(
        &mut self,
        profile: String,
        database: Option<String>,
        schema: String,
        table: String,
        source: ImportSource,
        format: Format,
        bytes: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(found) = self.profiles.iter_mut().find(|p| p.id == profile) else {
            return;
        };
        let engine = found.config.engine();
        let session = &mut found.session;
        if session
            .import_rows
            .as_ref()
            .is_some_and(|dialog| matches!(dialog.phase, ImportPhase::Running { .. }))
        {
            return;
        }
        let options = Options::detected(format, &bytes);
        session.editor_needs_focus = true;
        session.import_rows = Some(ImportDialog {
            database,
            schema,
            table,
            structure: StructureState::Loading,
            inputs: import_inputs(&profile, &options, window, cx),
            options,
            source,
            bytes: bytes.into(),
            mappings: Vec::new(),
            prepared: None,
            plan: None,
            checks: 0,
            checking: false,
            phase: ImportPhase::Editing,
            error: None,
            committed: 0,
            preview: new_preview(window, cx),
            sql: cx.new(|cx| {
                EditorState::new(window, cx)
                    .language(engine.syntax().highlighter())
                    .soft_wrap(false)
            }),
            sql_stale: false,
            showing_sql: false,
            preview_start: 0,
            problem_at: 0,
            focused_mapping: None,
            mapping_scroll: gpui::ScrollHandle::new(),
        });
        self.load_import_columns(&profile, cx);
    }

    /// Read the columns of the table `profile`'s dialog imports into, with the
    /// defaults needed to check unmapped columns, and check the file
    /// against them once they land. Again after a reconnect, which may have
    /// moved the profile to another server or database.
    pub(crate) fn load_import_columns(&mut self, profile: &str, cx: &mut Context<Self>) {
        let Some(found) = self.profiles.iter_mut().find(|found| found.id == profile) else {
            return;
        };
        let connecting = matches!(found.state, ProfileState::Connecting { .. });
        let generation = found.generation;
        let routed = found.route(
            found
                .session
                .import_rows
                .as_ref()
                .and_then(ImportDialog::binding),
        );
        let Some(dialog) = found
            .session
            .import_rows
            .as_mut()
            .filter(|dialog| matches!(dialog.phase, ImportPhase::Editing))
        else {
            return;
        };
        if !routed.is_available() {
            // The connect landing loads them.
            if !connecting {
                dialog.structure = StructureState::Failed(
                    crate::i18n::t("session.the_connection_is_not_open").into(),
                );
                self.recheck_import(profile, cx);
            }
            return;
        }
        let (schema, table, file) = (
            dialog.schema.clone(),
            dialog.table.clone(),
            dialog.bytes.clone(),
        );
        let structure = self.run_routed(
            profile,
            generation,
            routed,
            move |connection| connection.import_structure(&schema, &table),
            cx,
        );
        let profile = profile.to_string();
        cx.spawn(async move |workspace, cx| {
            let structure = structure.await;
            _ = workspace.update(cx, |workspace, cx| {
                // The file a dialog holds is its identity.
                let Some(dialog) = workspace
                    .import_dialog_mut(&profile)
                    .filter(|dialog| Arc::ptr_eq(&dialog.bytes, &file))
                else {
                    return;
                };
                dialog.structure = match structure {
                    Ok(structure) => StructureState::Loaded(structure),
                    Err(error) => StructureState::Failed(error.message),
                };
                workspace.recheck_import(&profile, cx);
            });
        })
        .detach();
    }

    fn import_dialog_mut(&mut self, profile: &str) -> Option<&mut ImportDialog> {
        self.profiles
            .iter_mut()
            .find(|found| found.id == profile)?
            .session
            .import_rows
            .as_mut()
    }

    /// Read the file again under the dialog's options and mappings. The last
    /// answer stays on screen until this one lands.
    pub(crate) fn recheck_import(&mut self, profile: &str, cx: &mut Context<Self>) {
        let Some(found) = self.profiles.iter_mut().find(|found| found.id == profile) else {
            return;
        };
        let engine = found.config.engine();
        let Some(dialog) = found.session.import_rows.as_mut() else {
            return;
        };
        dialog.checks += 1;
        dialog.checking = true;
        cx.notify();
        let (targets, skips) = match &dialog.structure {
            StructureState::Loaded(structure) => (
                TargetColumn::from_structure(structure, engine),
                engine.skips_duplicates_into(structure),
            ),
            StructureState::Failed(message) => {
                dialog.prepared = Some(Err(message.clone()));
                dialog.plan = None;
                dialog.checking = false;
                return;
            }
            // `load_import_columns` checks again when the columns land.
            StructureState::Loading => return,
        };
        let (check, bytes, options) = (dialog.checks, dialog.bytes.clone(), dialog.options.clone());
        let pasted_problems = match &dialog.source {
            ImportSource::Clipboard(problems) if options.format == Format::Json => problems.clone(),
            _ => Vec::new(),
        };
        let previous = match &dialog.prepared {
            Some(Ok(prepared)) => Some((prepared.columns.clone(), dialog.mappings.clone())),
            _ => None,
        };
        let (schema, table) = (dialog.schema.clone(), dialog.table.clone());
        let profile = profile.to_string();
        cx.spawn(async move |workspace, cx| {
            cx.background_executor().timer(RECHECK_DELAY).await;
            // The file a dialog holds is its identity: a dialog reopened
            // counts its checks from zero again.
            let file = bytes.clone();
            let newest = |dialog: &&mut ImportDialog| {
                dialog.checks == check && Arc::ptr_eq(&dialog.bytes, &file)
            };
            let current = workspace.update(cx, |workspace, _| {
                workspace
                    .import_dialog_mut(&profile)
                    .filter(newest)
                    .is_some()
            });
            if !matches!(current, Ok(true)) {
                return;
            }
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    let previous = previous
                        .as_ref()
                        .map(|(columns, mappings)| (columns.as_slice(), mappings.as_slice()));
                    let mut prepared = prepare(&bytes, &options, &targets, previous, engine)?;
                    if !pasted_problems.is_empty() {
                        let problems = &mut Arc::make_mut(&mut prepared.checked).problems;
                        problems.extend(pasted_problems);
                        problems.sort_by_key(|problem| problem.row);
                    }
                    let checked = prepared.checked.clone();
                    let plan = Plan::new(engine, schema, table, checked, &options, skips);
                    Ok::<_, String>((prepared, plan))
                })
                .await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(dialog) = workspace.import_dialog_mut(&profile).filter(newest) else {
                    return;
                };
                match prepared {
                    Ok((prepared, plan)) => {
                        dialog.mappings = prepared.mappings.clone();
                        dialog.plan = Some(Arc::new(plan));
                        dialog.prepared = Some(Ok(Arc::new(prepared)));
                        dialog.problem_at = 0;
                        show_preview(dialog, cx);
                    }
                    Err(message) => {
                        dialog.prepared = Some(Err(message));
                        dialog.plan = None;
                    }
                }
                dialog.checking = false;
                dialog.sql_stale = true;
                cx.notify();
            });
        })
        .detach();
    }

    /// Change `profile`'s dialog and read the file again under the change.
    /// `edit` says whether it changed anything; nothing changes while the
    /// import runs.
    pub(crate) fn edit_import(
        &mut self,
        profile: &str,
        edit: impl FnOnce(&mut ImportDialog) -> bool,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.import_dialog_mut(profile) else {
            return;
        };
        if matches!(dialog.phase, ImportPhase::Editing) && edit(dialog) {
            self.recheck_import(profile, cx);
        }
    }

    pub(crate) fn show_import_sql(&mut self, profile: &str, sql: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.import_dialog_mut(profile) {
            dialog.showing_sql = sql;
            cx.notify();
        }
    }

    /// Point at a file column's mapping and scroll it into view.
    pub(crate) fn focus_import_mapping(
        &mut self,
        profile: &str,
        column: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(dialog) = self.import_dialog_mut(profile) {
            dialog.focused_mapping = Some(column);
            dialog.mapping_scroll.scroll_to_item(column);
            cx.notify();
        }
    }

    /// Show the dialog's problem `index` where it is: its row in the preview,
    /// or the mapping of the file column it belongs to.
    pub(crate) fn jump_to_problem(&mut self, profile: &str, index: usize, cx: &mut Context<Self>) {
        let Some(dialog) = self.import_dialog_mut(profile) else {
            return;
        };
        let Some(Ok(prepared)) = &dialog.prepared else {
            return;
        };
        let Some(problem) = prepared.checked.problems.get(index) else {
            return;
        };
        let (row, column) = (problem.row, problem.column);
        dialog.problem_at = index;
        match (row, column) {
            (Some(row), _) => {
                dialog.showing_sql = false;
                show_preview_row(dialog, row, cx);
                cx.notify();
            }
            (None, Some(column)) => self.focus_import_mapping(profile, column, cx),
            (None, None) => cx.notify(),
        }
    }

    /// Every statement the import would send, onto the clipboard. Written off
    /// the main thread: it is the whole file again, as SQL.
    pub(crate) fn copy_import_sql(&mut self, profile: &str, cx: &mut Context<Self>) {
        let Some(plan) = self
            .import_dialog_mut(profile)
            .and_then(|dialog| dialog.plan.clone())
        else {
            return;
        };
        let copy = views::copy_when_ready(cx);
        let script = cx.background_executor().spawn(async move { plan.script() });
        let profile = profile.to_string();
        cx.spawn(async move |workspace, cx| {
            let script = script.await;
            _ = workspace.update(cx, |workspace, cx| match script {
                Ok(sql) => {
                    copy(sql, cx);
                }
                Err(message) => {
                    if let Some(dialog) = workspace.import_dialog_mut(&profile) {
                        dialog.error = Some(message);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Write the newest check's first statement into the SQL view, which a
    /// check landing without a window cannot. Only while the view is shown:
    /// the statement can be a whole chunk, and a check lands per keystroke.
    pub(crate) fn sync_import_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self
            .profile_mut()
            .and_then(|profile| profile.session.import_rows.as_mut())
            .filter(|dialog| dialog.sql_stale && dialog.showing_sql)
        else {
            return;
        };
        dialog.sql_stale = false;
        // A plan with no statement to show is a file whose problems the footer
        // already names.
        let sql = dialog
            .plan
            .as_ref()
            .and_then(|plan| plan.preview_sql().ok())
            .unwrap_or_default();
        dialog
            .sql
            .update(cx, |editor, cx| editor.set_value(sql, window, cx));
    }

    /// Run the plan on screen. Does nothing unless the last check found no
    /// problems and is still the newest.
    pub(crate) fn start_import(&mut self, cx: &mut Context<Self>) {
        let ready = self
            .profile()
            .and_then(|profile| profile.session.import_rows.as_ref())
            .is_some_and(|dialog| {
                matches!(dialog.phase, ImportPhase::Editing)
                    && dialog.plan.is_some()
                    && import_blocked(dialog).is_none()
            });
        if !ready || !self.require(Mode::ReadWrite, cx) {
            return;
        }
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let id = profile.id.clone();
        let Some(dialog) = profile.session.import_rows.as_ref() else {
            return;
        };
        let routed = profile.route(dialog.binding());
        let Some(dialog) = profile.session.import_rows.as_mut() else {
            return;
        };
        if !routed.is_available() {
            dialog.error = Some(crate::i18n::t("session.the_connection_is_not_open").into());
            cx.notify();
            return;
        }
        let Some(plan) = dialog.plan.clone() else {
            return;
        };
        tracing::info!(
            format = ?dialog.options.format,
            from = match dialog.source {
                ImportSource::File(_) => "file",
                ImportSource::Clipboard(_) => "clipboard",
            },
            rows = plan.chunks.iter().map(|chunk| chunk.len()).sum::<usize>(),
            "import started"
        );
        let started = Instant::now();
        dialog.error = None;
        dialog.phase = ImportPhase::Running {
            run: Run::for_plan(&plan),
            plan,
            connection: None,
            cancel: CancelToken::default(),
            started,
            cancelling: false,
        };
        cx.notify();

        // The import's own session is opened apart from the one the table's
        // database is read over, so the profile's own tabs wait on nothing.
        let apart = spawn_blocking(cx.background_executor(), move || {
            routed
                .resolve()
                .and_then(|(connection, _)| connection.apart())
        });
        cx.spawn({
            let id = id.clone();
            async move |workspace, cx| {
                let apart = apart.await;
                _ = workspace.update(cx, |workspace, cx| {
                    let Some(dialog) = workspace.running_import(&id, started) else {
                        return;
                    };
                    match apart {
                        Ok(own) => {
                            if let ImportPhase::Running { connection, .. } = &mut dialog.phase {
                                *connection = Some(own);
                            }
                            workspace.import_step(id, started, cx);
                        }
                        Err(error) => {
                            tracing::warn!("import failed: its own connection did not open");
                            tracing::debug!(
                                "import failed: {}",
                                crate::db::loggable_error(&error.message)
                            );
                            dialog.phase = ImportPhase::Editing;
                            dialog.error = Some(error.message);
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();

        // The same tick as `execute_unchecked`'s: nothing else redraws the
        // elapsed time while a chunk is out.
        cx.spawn(async move |workspace, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let running = workspace.update(cx, |workspace, cx| {
                    let running = workspace.running_import(&id, started).is_some();
                    if running {
                        cx.notify();
                    }
                    running
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// The import `started` began, found by its start rather than by the
    /// profile's generation: it runs on a session of its own, and a reconnect
    /// of the profile's is refused until it ends.
    fn running_import(&mut self, profile: &str, started: Instant) -> Option<&mut ImportDialog> {
        self.import_dialog_mut(profile).filter(|dialog| {
            matches!(dialog.phase, ImportPhase::Running { started: at, .. } if at == started)
        })
    }

    /// Send the run's next submission, or end the run when there is none.
    fn import_step(&mut self, profile: String, started: Instant, cx: &mut Context<Self>) {
        let Some((mode, confirmed, target)) = self
            .profiles
            .iter()
            .find(|found| found.id == profile)
            .map(|found| {
                (
                    found.effective_mode(),
                    found.confirmed.clone(),
                    found.config.target(),
                )
            })
        else {
            return;
        };
        let Some(dialog) = self.running_import(&profile, started) else {
            return;
        };
        let ImportPhase::Running {
            plan,
            run,
            connection,
            cancel,
            ..
        } = &dialog.phase
        else {
            return;
        };
        let Some(step) = run.next() else {
            self.finish_import(profile, cx);
            return;
        };
        let Some(connection) = connection.clone() else {
            return;
        };
        let (plan, cancel) = (plan.clone(), cancel.clone());
        let sent = spawn_blocking(cx.background_executor(), move || {
            let sql = plan.sql(step).map_err(|message| DbError {
                message,
                position: None,
            })?;
            send(&connection, target, &sql, mode, &confirmed, &cancel)
        });
        cx.spawn(async move |workspace, cx| {
            let landed = sent.await;
            _ = workspace.update(cx, |workspace, cx| {
                // Gone with its profile, and its session with it, which
                // rolls back whatever transaction it held open.
                let Some(dialog) = workspace.running_import(&profile, started) else {
                    return;
                };
                if let ImportPhase::Running { run, .. } = &mut dialog.phase {
                    run.landed(step, landed);
                }
                cx.notify();
                workspace.import_step(profile, started, cx);
            });
        })
        .detach();
    }

    pub(crate) fn cancel_import(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self
            .profile_mut()
            .and_then(|profile| profile.session.import_rows.as_mut())
        {
            stop_import(dialog, cx);
        }
    }

    /// Escape's step: closes the dialog, except while it runs, when only
    /// Cancel stops it.
    pub(crate) fn close_import(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(profile) = self.profile_mut() else {
            return false;
        };
        let session = &mut profile.session;
        let Some(dialog) = &session.import_rows else {
            return false;
        };
        if matches!(dialog.phase, ImportPhase::Editing) {
            session.import_rows = None;
            self.refocus_front();
            cx.notify();
        }
        true
    }

    /// Drop `profile`'s dialog, stopping what it is running, and say what a
    /// stopped run left behind. Dropping its session rolls back an open
    /// transaction.
    pub(crate) fn abandon_import(
        &mut self,
        profile: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let found = self.profiles.iter_mut().find(|found| found.id == profile)?;
        let mut dialog = found.session.import_rows.take()?;
        cx.notify();
        let ImportPhase::Running { plan, run, .. } = &dialog.phase else {
            return None;
        };
        let stopped = stopped_note(
            &format!("`{}.{}`", dialog.schema, dialog.table),
            plan.atomic(),
            run.inserted(),
            plan.chunks.iter().map(|chunk| chunk.len()).sum(),
        );
        stop_import(&mut dialog, cx);
        Some(stopped)
    }

    /// Say how the run ended. Only a failure keeps the dialog, on the error.
    fn finish_import(&mut self, profile: String, cx: &mut Context<Self>) {
        let in_front = self.profile().is_some_and(|active| active.id == profile);
        let Some(found) = self.profiles.iter_mut().find(|found| found.id == profile) else {
            return;
        };
        let session = &mut found.session;
        let Some(dialog) = session.import_rows.as_mut() else {
            return;
        };
        let ImportPhase::Running { plan, run, .. } = &dialog.phase else {
            return;
        };
        let Some(outcome) = run.outcome().cloned() else {
            return;
        };
        let summary = outcome.summary(plan);
        let format = dialog.options.format;
        match &outcome {
            Outcome::Imported { rows, .. } => tracing::info!(?format, rows, "import finished"),
            Outcome::Cancelled { committed } => {
                tracing::info!(?format, committed, "import cancelled")
            }
            Outcome::CommitUnconfirmed(_) => tracing::warn!(?format, "import commit unconfirmed"),
            // Its message can quote the cell values of the row that failed.
            Outcome::Failed { committed, .. } | Outcome::Unconfirmed { committed, .. } => {
                tracing::warn!(?format, committed, "import failed");
            }
        }
        let (schema, table) = (dialog.schema.clone(), dialog.table.clone());
        let (changed, closes) = match outcome {
            Outcome::Imported { .. } => (true, true),
            // Refresh and require fresh review to avoid resending a file
            // that the server may already have committed.
            _ if outcome.commit_unconfirmed(plan) => (true, true),
            Outcome::Cancelled { committed } => (committed > 0, true),
            // A lost acknowledgement may hide a committed chunk. Refresh
            // and require a fresh review before the file can be sent again.
            Outcome::Unconfirmed { .. } | Outcome::CommitUnconfirmed(_) => (true, true),
            Outcome::Failed { committed, .. } => {
                dialog.committed = committed;
                (committed > 0, false)
            }
        };
        if closes {
            session.import_rows = None;
        } else {
            dialog.phase = ImportPhase::Editing;
            dialog.error = Some(summary.clone());
        }
        let mut shown = None;
        if changed {
            let active = session.active;
            // Its text could not be saved to the rows read in their place.
            let unsaved_text = session.has_unsaved_text(Some(active), cx);
            for object in &mut session.objects {
                let ObjectBody::Relation { stale, count, .. } = &mut object.body else {
                    continue;
                };
                if object.schema != schema || object.name != table {
                    continue;
                }
                if in_front && active == Tab::Object(object.id) && !unsaved_text {
                    shown = Some(object.id);
                } else {
                    // Read again when it is next looked at, as after a
                    // reconnect, and counted again as `refresh_relation`
                    // would.
                    *stale = true;
                    if let RowCount::Counted(..) = count {
                        *count = RowCount::Unasked;
                    }
                }
            }
        }
        if let Some(tab) = shown {
            // Before the notice, which a refresh takes down.
            self.refresh_relation(tab, cx);
        }
        if closes {
            if let Some(found) = self.profiles.iter_mut().find(|found| found.id == profile) {
                found.session.notice = Some(summary);
            }
            if in_front {
                self.refocus_front();
            }
        }
        cx.notify();
    }
}

/// The typed options' fields, each writing its option back as it is typed.
fn import_inputs(
    profile: &str,
    options: &Options,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> ImportInputs {
    let inputs = ImportInputs {
        delimiter: cx
            .new(|cx| InputState::new(window, cx).validate(|text, _| text.chars().count() <= 1)),
        skip_lines: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("0")
                .validate(|text, _| text.chars().all(|c| c.is_ascii_digit()))
        }),
        null_word: cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("exports.csv_options.e_g_null_or_n"))
        }),
        booleans: cx.new(|cx| InputState::new(window, cx).default_value(options.booleans.text())),
    };
    // `false` where the text is not an option yet: an emptied delimiter,
    // spellings that do not parse. The last good one stays.
    writes_option(profile, &inputs.delimiter, cx, |options, text| {
        let Some(c) = text.chars().next() else {
            return false;
        };
        options.delimiter = Delimiter::Custom(c);
        true
    });
    writes_option(profile, &inputs.skip_lines, cx, |options, text| {
        let Ok(lines) = (if text.is_empty() { Ok(0) } else { text.parse() }) else {
            return false;
        };
        options.skip_lines = lines;
        true
    });
    writes_option(profile, &inputs.null_word, cx, |options, text| {
        options.null_word = text.to_string();
        true
    });
    writes_option(profile, &inputs.booleans, cx, |options, text| {
        let Ok(spellings) = Spellings::parse(text) else {
            return false;
        };
        options.booleans = spellings;
        true
    });
    inputs
}

fn writes_option(
    profile: &str,
    input: &Entity<InputState>,
    cx: &mut Context<Workspace>,
    write: fn(&mut Options, &str) -> bool,
) {
    let profile = profile.to_string();
    cx.subscribe(input, move |workspace, input, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            let text = input.read(cx).value();
            workspace.edit_import(&profile, |dialog| write(&mut dialog.options, &text), cx);
        }
    })
    .detach();
}

/// What an import stopped from outside its dialog left in `target`, after
/// `landed` of its `rows` were sent. A transaction rolls back with its
/// session, unless its `COMMIT` is already out, which a stop does not reach;
/// commit as it goes keeps the chunks that landed, and the one out when it
/// stopped may land too.
fn stopped_note(target: &str, atomic: bool, landed: usize, rows: usize) -> String {
    let committed = match (atomic, landed) {
        (true, _) if landed == rows => {
            return crate::i18n::tf(
                "import_rows.the_import_into_was_stopped_as_it",
                &[("target", &target)],
            );
        }
        (true, _) => {
            return crate::i18n::tf(
                "import_rows.the_import_into_was_stopped_and_nothing",
                &[("target", &target)],
            );
        }
        (false, 0) => crate::i18n::t("import_rows.no_rows").to_string(),
        (false, 1) => crate::i18n::t("palette.1_row").to_string(),
        (false, n) => crate::i18n::tf(
            "import_rows.rows",
            &[("group_thousands_n_as_u64", &(group_thousands(n as u64)))],
        ),
    };
    crate::i18n::tf(
        "import_rows.the_import_into_was_stopped_with_committed",
        &[("target", &target), ("committed", &committed)],
    )
}

/// Stop asking for more of the run, and stop the statement it has out on the
/// server. A failed stop leaves that statement to finish, after which the run
/// sends nothing more but its `ROLLBACK`.
fn stop_import(dialog: &mut ImportDialog, cx: &mut Context<Workspace>) {
    let ImportPhase::Running {
        run,
        connection,
        cancel,
        cancelling,
        ..
    } = &mut dialog.phase
    else {
        return;
    };
    // What is out on the server is the step the run last asked for. Not a
    // `COMMIT`, which a cancel would leave unknown, nor a `ROLLBACK`.
    let out = run.next();
    run.cancel();
    *cancelling = true;
    cx.notify();
    if let Some(connection) = connection.clone()
        && matches!(out, Some(Step::Begin | Step::Chunk(_)))
    {
        let cancel = cancel.clone();
        spawn_cancel(cx.background_executor(), move || connection.cancel(&cancel)).detach();
    }
}

#[cfg(test)]
mod tests {
    use super::stopped_note;

    #[test]
    fn a_stopped_import_says_what_it_left_committed() {
        assert_eq!(
            stopped_note("`public.users`", true, 4, 10),
            "The import into `public.users` was stopped, and nothing was imported."
        );
        assert_eq!(
            stopped_note("`public.users`", true, 10, 10),
            "The import into `public.users` was stopped as it committed, so its rows may have \
             been imported."
        );
        assert_eq!(
            stopped_note("`public.users`", false, 1, 10),
            "The import into `public.users` was stopped with 1 row committed, and perhaps the \
             chunk it was sending."
        );
        assert_eq!(
            stopped_note("`public.users`", false, 12_000, 20_000),
            "The import into `public.users` was stopped with 12,000 rows committed, and perhaps \
             the chunk it was sending."
        );
    }
}
