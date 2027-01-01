//! Writing a result to a file: the rows a grid holds, or, when that is not
//! the whole result and the user asks for it, every row of it fetched again.

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, BufWriter},
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use gpui::WeakEntity;
use gpui_component::{
    ActiveTheme,
    menu::{PopupMenu, PopupMenuItem},
};

use super::editing::Short;
use super::*;
use crate::db::{Column, Feed, Fetch, QueryResult, Row, Syntax};
use crate::export::{Delimited, ExportFormat, InsertTarget, Writer};
use crate::session::{
    AfterPath, BoundSession, ExportProgress, ExportTo, Exporting, ExtensionWarning, PendingExport,
    Refetch, Routed,
};
use crate::sql::Destructive;
use crate::ui::code_lines;

/// The rows a feed holds for the writer before the statement waits for it: a
/// few passes' worth, so a fast server is slowed to the disk's pace rather than
/// held in memory, without the statement stalling on every pass.
const HELD_ROWS: usize = 4_096;

/// How many of the rows a statement hands back whole are written between
/// two looks at Cancel.
const FINISH_CHUNK: usize = 1_000;

/// How an export that wrote nothing ended.
#[derive(Debug, PartialEq)]
pub(super) enum Ended {
    Cancelled,
    Failed(String),
}

impl Workspace {
    /// Write the result set in front of the user to a file they pick.
    ///
    /// The rows on screen, when they are the whole result. When they are not
    /// -- the row limit stopped the statement, a snapshot kept part of it, or
    /// a relation tab shows one page -- a dialog asks first, and fetching the
    /// rest happens only on that explicit ask, in a dialog that says it runs
    /// the statement again: an export that quietly re-fetched would make the
    /// number on the row-limit chip a lie, and run SQL nobody asked for.
    /// Pending edits are not written either way: this is the result set the
    /// server returned, and applying them is a separate, visible act.
    pub(crate) fn export_results(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        if !self.has_results(cx) {
            return;
        }
        let Some(short) = self.short(cx).or_else(|| self.relation_page(cx)) else {
            self.export_shown(format, cx);
            return;
        };
        let Some(showing) = short.showing() else {
            self.note(short.refusal(crate::i18n::t("exports.exporting")), cx);
            return;
        };
        let every_row = self.refetch();
        let Some(rows_id) = self.shown_grid(cx).map(ResultGrid::rows_id) else {
            return;
        };
        let Some(profile) = self.profile_mut() else {
            return;
        };
        profile.session.pending_export = Some(PendingExport {
            format,
            tab: profile.session.active,
            showing,
            rows_id,
            situation: short.situation(),
            to: ExportTo::File { every_row },
        });
        cx.notify();
    }

    /// Every row of a relation the sidebar names, whether or not it is open.
    /// There is no page to ask about, so no dialog: the menu item
    /// said what it would do, and the save panel can still back out of it.
    ///
    /// `database` is the one the row was listed under. The export names no
    /// database and reads the connection's own, so it is refused when that is
    /// no longer the row's: a switch that landed while the menu was open would
    /// otherwise write another database's table of the same name.
    pub(crate) fn export_relation(
        &mut self,
        format: ExportFormat,
        database: Option<String>,
        schema: String,
        relation: String,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        if let Some(refusal) = export_moved_refusal(database.as_deref(), profile.active_database())
        {
            self.note(refusal, cx);
            return;
        }
        let engine = profile.config.engine();
        let refetch = relation_refetch(engine, &schema, &relation, "", &[], &[])
            .and_then(|refetch| self.cleared(refetch));
        let refetch = match refetch {
            Ok(refetch) => refetch,
            Err(reason) => {
                self.note(
                    crate::i18n::tf("exports.all_rows_were_not_exported", &[("reason", &reason)]),
                    cx,
                );
                return;
            }
        };
        let target = InsertTarget {
            relation: Some((schema, relation.clone())),
            ..InsertTarget::default()
        };
        self.export_every_row(format, refetch, relation, target, cx);
    }

    /// What the rows in front of the user write back to: on a relation tab its
    /// table, even where it could not be edited, a view or a keyless table,
    /// since its `SELECT *` names real columns regardless, and a column read
    /// as text for the driver has no source to go by.
    pub(crate) fn insert_target(&self, cx: &App) -> InsertTarget {
        let Some(profile) = self.profile() else {
            return InsertTarget::default();
        };
        if let Some(tab) = profile.session.active_object()
            && matches!(tab.body, ObjectBody::Relation { .. })
        {
            return InsertTarget {
                relation: Some((tab.schema.clone(), tab.name.clone())),
                ..InsertTarget::default()
            };
        }
        profile
            .session
            .active_results()
            .and_then(|results| {
                let result = results.read(cx).delegate().result();
                let edit = result.edit.as_ref()?;
                Some(InsertTarget::read_from(edit, &result.columns))
            })
            .unwrap_or_default()
    }

    /// What the tab in front has selected to write its result in, before the
    /// result is asked whether it can be written so.
    pub(crate) fn export_format(&self) -> ExportFormat {
        self.profile()
            .map(|profile| profile.session.export_format())
            .unwrap_or_default()
    }

    /// [`Self::export_format`] for the result in front: INSERTs falls back to
    /// TSV where there is nothing to insert into.
    pub(crate) fn effective_export_format(&self, cx: &App) -> ExportFormat {
        self.export_format()
            .effective(self.engine(), &self.insert_target(cx))
    }

    /// Select the format the tab in front writes its result in.
    pub(crate) fn set_export_format(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.set_export_format(format);
            cx.notify();
        }
    }

    /// A relation tab's page, when it may not be the whole relation: a later
    /// page, or a first one its row limit filled.
    pub(super) fn relation_page(&self, cx: &App) -> Option<Short> {
        let tab = self.profile()?.session.active_object()?;
        let ObjectBody::Relation {
            query: QueryState::Complete { rows, .. },
            limit,
            offset,
            results,
            ..
        } = &tab.body
        else {
            return None;
        };
        let whole = *offset == 0 && limit.is_none_or(|limit| *rows < limit);
        (!whole).then(|| Short::Page {
            showing: results.read(cx).delegate().result().rows.len(),
            offset: *offset,
        })
    }

    /// The statement that fetches every row of the grid in front again, or
    /// why there is none to run.
    pub(super) fn refetch(&self) -> Result<Refetch, &'static str> {
        let profile = self
            .profile()
            .ok_or(crate::i18n::t("exports.the_connection_is_gone"))?;
        let engine = profile.config.engine();
        let refetch = match profile.session.active {
            Tab::Query(id) => {
                let tab = profile
                    .session
                    .query_tab(id)
                    .ok_or(crate::i18n::t("exports.the_tab_is_gone"))?;
                // The rows came from the session of the tab's database, and
                // every row is fetched again on the profile's own.
                if tab.binding.is_some() {
                    return Err(crate::i18n::t("exports.this_tab_runs_on_the_session_of"));
                }
                // Which statement Refresh would run: on a queue, the one
                // behind the result the switcher shows.
                let queued = tab.queue.as_ref().and_then(|queue| {
                    let finished = queue.done.get(queue.showing)?;
                    (finished.grid != tab.results).then_some((queue, finished))
                });
                let sql = match queued {
                    Some((queue, finished))
                        if queue.lane(finished.start) != Some(queue.showing) =>
                    {
                        return Err(crate::i18n::t("exports.these_rows_are_one_of_several_sets"));
                    }
                    Some((_, finished)) => finished.sql.clone(),
                    None => tab.last_query.clone().ok_or(crate::i18n::t(
                        "exports.the_statement_behind_these_rows_is_not",
                    ))?,
                };
                Refetch {
                    sql,
                    generated: false,
                    binding: None,
                }
            }
            Tab::Object(_) => {
                let tab = profile
                    .session
                    .active_object()
                    .ok_or(crate::i18n::t("exports.the_tab_is_gone"))?;
                let ObjectBody::Relation {
                    sort,
                    filter,
                    structure,
                    ..
                } = &tab.body
                else {
                    return Err(crate::i18n::t("exports.this_tab_has_no_rows_of_a"));
                };
                let key = match structure {
                    StructureState::Loaded(structure) => structure.row_key(),
                    _ => Vec::new(),
                };
                Refetch {
                    binding: profile.binding_of(profile.session.active),
                    ..relation_refetch(engine, &tab.schema, &tab.name, filter, sort, &key)?
                }
            }
        };
        self.cleared(refetch)
    }

    /// `refetch`, or why this connection may not run it now.
    fn cleared(&self, refetch: Refetch) -> Result<Refetch, &'static str> {
        let profile = self
            .profile()
            .ok_or(crate::i18n::t("exports.the_connection_is_gone"))?;
        if profile.session.exporting.is_some() {
            return Err(crate::i18n::t(
                "exports.schema.an_export_of_every_row_is_already",
            ));
        }
        match refetch_refusal(
            profile.config.engine(),
            &refetch,
            profile.mode,
            &profile.confirmed,
            in_turn(profile, &refetch),
        ) {
            Some(reason) => Err(reason),
            None => Ok(refetch),
        }
    }

    /// The rows the grid in front holds, written to a file the user picks.
    fn export_shown(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        let stem = self.export_stem();
        let target = self.insert_target(cx);
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(results) = profile.session.active_results() else {
            return;
        };
        // ponytail: the whole result set is copied here, on the frame thread,
        // before the panel even opens -- a wasted copy if the user cancels. It
        // is taken now rather than after the await because the panel is
        // modeless: what the user was looking at when they asked is the only
        // unambiguous answer to what they asked to export. `ResultGrid` holding
        // its `QueryResult` behind an `Arc` is the upgrade path if a large
        // export is ever seen to stutter.
        let result = results.read(cx).delegate().result().clone();
        if result.columns.is_empty() {
            return;
        }
        let id = profile.id.clone();
        let generation = profile.generation;
        let engine = profile.config.engine();
        // Of the tab the rows were asked for in, which the save panel, being
        // modeless, may no longer have in front.
        let routed = profile.connection_for(profile.session.active);
        let rows = result.rows.len();
        let format = format.effective(engine, &target);
        let then = move |workspace: &mut Workspace, path: PathBuf, cx: &mut Context<Workspace>| {
            // Taken as the panel answers, when the export starts: options
            // applied while it writes are the next export's.
            workspace.adopt_saved_csv_export();
            let csv = workspace.settings.csv_export.clone();
            cx.spawn(async move |workspace, cx| {
                // The panel is modeless, and a DuckDB connection follows a
                // database switch in place: what it says now of a table of
                // this name could be another's, and these rows are written
                // either way.
                let routed = workspace
                    .update(cx, |workspace, _| {
                        workspace.issued_to(&id, generation).is_some()
                    })
                    .unwrap_or(false)
                    .then_some(routed);
                // Rendering a hundred thousand rows is not work to do on the
                // frame thread, and the write even less so, and a table's
                // columns may have to be asked for over the network first.
                let written = spawn_blocking(cx.background_executor(), move || {
                    // The selector decides the format, not the file name:
                    // someone who typed `.json` over the suggested `.csv`
                    // was warned, and chose to save anyway.
                    tracing::info!(
                        format = format.extension_on(engine),
                        rows,
                        "export of shown rows started"
                    );
                    // The columns are only a nicety: a session that will not
                    // open writes the rows without them.
                    let connection = routed
                        .and_then(|routed| routed.resolve().ok())
                        .map(|(connection, _)| connection);
                    let target = match &connection {
                        Some(connection) => knowing_the_table(connection, &target, format, engine),
                        None => target,
                    };
                    let written = write_shown(&result, format, &target, engine, &path, &csv);
                    log_export(format, written.as_ref().map(|()| rows));
                    (path, format, written)
                })
                .await;
                _ = workspace.update(cx, |workspace, cx| {
                    // The panel is modeless, so the profile can have moved
                    // under this task while it was open. `note` writes to
                    // whichever profile is active now, which would announce an
                    // export in a session that never ran the query behind it.
                    let Some(profile) = workspace.issued_to(&id, generation) else {
                        return;
                    };
                    match written {
                        (path, format, Ok(())) => {
                            let message = exported(Some(rows), format, &path);
                            profile.session.notice = Some(message.clone());
                            workspace.clear_notice_later(id, generation, message, cx);
                        }
                        (path, _, Err(ended)) => profile.session.notice = Some(ended.notice(&path)),
                    }
                    cx.notify();
                });
            })
            .detach();
        };
        let suggested = format!("{stem}.{}", format.extension_on(engine));
        let owner = (profile.id.clone(), generation);
        self.ask_path(owner, suggested, format, engine, Box::new(then), cx);
    }

    /// The save panel, then `then` with the path it chose: after a warning if
    /// the file's extension names another format than the one being written,
    /// which "Go back" answers by asking for a path again, in the folder the
    /// user had picked. The warning goes to `owner`, the profile whose export
    /// it is, by id and generation: the panel is modeless, and another profile
    /// can be in front once it closes. With that profile gone, the export is
    /// dropped unasked.
    pub(super) fn ask_path(
        &mut self,
        owner: (String, u64),
        suggested: String,
        format: ExportFormat,
        engine: Engine,
        then: AfterPath,
        cx: &mut Context<Self>,
    ) {
        let chosen = choose_file(&suggested, cx);
        cx.spawn(async move |workspace, cx| {
            let Some(path) = chosen.await else {
                return;
            };
            _ = workspace.update(cx, |workspace, cx| {
                let Some(named) = format.extension_conflict(engine, &path) else {
                    then(workspace, path, cx);
                    return;
                };
                let (id, generation) = owner;
                if let Some(profile) = workspace.issued_to(&id, generation) {
                    profile.session.pending_extension = Some(ExtensionWarning {
                        format,
                        named,
                        engine,
                        path,
                        then,
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The warning's answer: write the file under the name chosen, or ask for
    /// another.
    pub(crate) fn answer_extension_warning(&mut self, save: bool, cx: &mut Context<Self>) {
        cx.notify();
        let Some(profile) = self.profile_mut() else {
            return;
        };
        // Shown only on the profile it was stored on, so that is its owner.
        let owner = (profile.id.clone(), profile.generation);
        let Some(warning) = profile.session.pending_extension.take() else {
            return;
        };
        let ExtensionWarning {
            format,
            engine,
            path,
            then,
            ..
        } = warning;
        match save {
            true => then(self, path, cx),
            false => {
                // The whole path, so the panel opens in the folder it was
                // closed in, and not the home directory.
                let suggested = path.to_string_lossy().into_owned();
                self.ask_path(owner, suggested, format, engine, then, cx);
            }
        }
    }

    pub(crate) fn cancel_extension_warning(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .is_some_and(|profile| profile.session.pending_extension.take().is_some());
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub(crate) fn render_extension_warning(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let warning = self.profile()?.session.pending_extension.as_ref()?;
        let file = warning
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let message = crate::i18n::tf(
            "exports.ends_like_a_file_but_the_rows",
            &[
                ("file", &file),
                ("warning_named_label", &(warning.named.label())),
                ("warning_format_label", &(warning.format.label())),
            ],
        );
        let workspace = cx.entity().downgrade();
        let (back, save) = (workspace.clone(), workspace);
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
                        .child(section_label(t, crate::i18n::t("exports.file_extension")))
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(message),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "extension-mismatch",
                                        1,
                                        button(
                                            "save-anyway",
                                            crate::i18n::t("exports.save_anyway"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = save.update(cx, |workspace, cx| {
                                                    workspace.answer_extension_warning(true, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "extension-mismatch",
                                        0,
                                        button(
                                            "go-back",
                                            crate::i18n::t("exports.go_back"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = back.update(cx, |workspace, cx| {
                                                    workspace.answer_extension_warning(false, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What the tab calls itself, so the file lands named after the thing the
    /// user was looking at rather than after the statement that built it.
    fn export_stem(&self) -> String {
        let Some(profile) = self.profile() else {
            return "results".to_string();
        };
        match profile.session.active_object() {
            Some(tab) => tab.name.clone(),
            None => profile
                .session
                .active_query_tab()
                .and_then(|tab| tab.file_stem())
                .unwrap_or_else(|| "results".to_string()),
        }
    }

    /// The dialog's answer: every row, or the rows shown. A file's save panel
    /// asks where next. An answer about rows no longer in front does nothing
    /// but say so.
    pub(crate) fn answer_pending_export(&mut self, every_row: bool, cx: &mut Context<Self>) {
        // Unconditional, as `cancel_pending_run`'s is: a dialog answered from
        // the keyboard stays up holding it until something redraws.
        cx.notify();
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let Some(pending) = profile.session.pending_export.take() else {
            return;
        };
        if profile.session.active != pending.tab {
            return;
        }
        if self.shown_grid(cx).map(ResultGrid::rows_id) != Some(pending.rows_id) {
            let done = match pending.to {
                ExportTo::File { .. } => crate::i18n::t("exports.exported"),
                ExportTo::Clipboard { .. } => crate::i18n::t("exports.copied"),
            };
            self.note(
                crate::i18n::tf(
                    "exports.the_result_changed_while_the_dialog_was",
                    &[("done", &done)],
                ),
                cx,
            );
            return;
        }
        match (every_row, pending.to) {
            (_, ExportTo::Clipboard { .. }) => self.copy_shown(pending.format, cx),
            (
                true,
                ExportTo::File {
                    every_row: Ok(refetch),
                },
            ) => {
                let (stem, target) = (self.export_stem(), self.insert_target(cx));
                self.export_every_row(pending.format, refetch, stem, target, cx);
            }
            _ => self.export_shown(pending.format, cx),
        }
    }

    pub(crate) fn cancel_pending_export(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .is_some_and(|profile| profile.session.pending_export.take().is_some());
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    fn export_every_row(
        &mut self,
        format: ExportFormat,
        refetch: Refetch,
        stem: String,
        target: InsertTarget,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let (id, generation) = (profile.id.clone(), profile.generation);
        let owner = (id.clone(), generation);
        let engine = profile.config.engine();
        let format = format.effective(engine, &target);
        let then = move |workspace: &mut Workspace, path: PathBuf, cx: &mut Context<Workspace>| {
            workspace.start_export(&id, generation, format, refetch, target, path, cx);
        };
        let suggested = format!("{stem}.{}", format.extension_on(engine));
        self.ask_path(owner, suggested, format, engine, Box::new(then), cx);
    }

    /// Run `refetch` and stream its rows into `path`, once the save panel has
    /// answered. Asked again here, since the panel is modeless: a `BEGIN` or a
    /// mode change while it was open would change the answer.
    #[allow(
        clippy::too_many_arguments,
        reason = "the panel's answer arrives as the export's id, generation and path"
    )]
    pub(super) fn start_export(
        &mut self,
        id: &str,
        generation: u64,
        format: ExportFormat,
        refetch: Refetch,
        target: InsertTarget,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        let engine = profile.config.engine();
        let refusal = match &profile.session.exporting {
            Some(_) => Some(crate::i18n::t(
                "exports.schema.an_export_of_every_row_is_already",
            )),
            None => refetch_refusal(
                engine,
                &refetch,
                profile.mode,
                &profile.confirmed,
                in_turn(profile, &refetch),
            ),
        };
        let routed = profile.route(refetch.binding.clone());
        let refusal = refusal.or((!routed.is_available())
            .then_some(crate::i18n::t("exports.schema.the_connection_is_not_open")));
        if let Some(reason) = refusal {
            profile.session.notice = Some(crate::i18n::tf(
                "exports.all_rows_were_not_exported",
                &[("reason", &reason)],
            ));
            cx.notify();
            return;
        }
        // Taken now, on this thread: options applied while the rows stream
        // are the next export's.
        self.adopt_saved_csv_export();
        let csv = self.settings.csv_export.clone();
        self.run_export(
            id,
            generation,
            routed,
            path,
            format,
            true,
            move |connection, read_only, path, progress| {
                export_every_row(
                    connection, &refetch, &target, format, read_only, engine, path, progress, &csv,
                )
            },
            cx,
        );
    }

    /// Run `work` on a thread of its own against the connection `routed`
    /// resolves to, counting in the status bar while it writes to `path` and
    /// saying what it ended in, `format` being what the notice names and
    /// `rows` whether it counts the rows it wrote, which an export of the
    /// structure alone has none of. Whatever could refuse it has been asked
    /// already.
    #[allow(clippy::too_many_arguments)]
    fn run_export(
        &mut self,
        id: &str,
        generation: u64,
        routed: Routed,
        path: PathBuf,
        format: ExportFormat,
        rows: bool,
        work: impl FnOnce(&Connection, bool, &Path, &ExportProgress) -> Result<usize, Ended>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        let read_only = profile.mode == Mode::ReadOnly;
        let progress = Arc::new(ExportProgress::default());
        let started = Instant::now();
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        profile.session.exporting = Some(Exporting {
            file,
            format,
            started,
            progress: progress.clone(),
        });
        cx.notify();

        // The count in the status bar moves on this tick alone: the rows go
        // to the file, never through anything that would redraw.
        cx.spawn({
            let id = id.to_string();
            async move |workspace, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    let running = workspace.update(cx, |workspace, cx| {
                        let running = workspace.export_running(&id, started);
                        if running {
                            cx.notify();
                        }
                        running
                    });
                    if !matches!(running, Ok(true)) {
                        break;
                    }
                }
            }
        })
        .detach();

        let task = spawn_blocking(cx.background_executor(), {
            let (path, progress) = (path.clone(), progress.clone());
            move || {
                tracing::info!(format = format.extension(), "export started");
                let ended = match routed.resolve() {
                    Ok((connection, _)) => work(&connection, read_only, &path, &progress),
                    Err(error) => Err(Ended::Failed(error.message)),
                };
                log_export(format, ended.as_ref().copied());
                ended
            }
        });
        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let ended = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                // By the export's own start, not the profile's generation: it
                // runs on a connection of its own, which a reconnect of the
                // profile's does not retire, and its line in the status bar has
                // to come down whenever it ends.
                if !workspace.export_running(&id, started) {
                    return;
                }
                if let Some(profile) = workspace
                    .profiles
                    .iter_mut()
                    .find(|profile| profile.id == id)
                {
                    profile.session.exporting = None;
                }
                cx.notify();
                // What it ended in, though, is news only to the session that
                // asked for it, not to one a reconnect or a database switch
                // has put in its place.
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                match ended {
                    Ok(written) => {
                        let message = exported(rows.then_some(written), format, &path);
                        profile.session.notice = Some(message.clone());
                        workspace.clear_notice_later(id, generation, message, cx);
                    }
                    Err(ended) => profile.session.notice = Some(ended.notice(&path)),
                }
            });
        })
        .detach();
    }

    fn export_running(&self, id: &str, started: Instant) -> bool {
        self.profiles.iter().any(|profile| {
            profile.id == id
                && profile
                    .session
                    .exporting
                    .as_ref()
                    .is_some_and(|exporting| exporting.started == started)
        })
    }

    /// Stop the export of every row. The writer sees the flag on its next
    /// pass, stops writing and stops the statement; what the export ends in is
    /// said when it does.
    pub(crate) fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Some(exporting) = self
            .profile()
            .and_then(|profile| profile.session.exporting.as_ref())
        {
            exporting.progress.cancelled.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    pub(crate) fn render_pending_export(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let profile = self.profile()?;
        let pending = profile.session.pending_export.as_ref()?;
        let syntax = profile.config.engine().syntax();
        let code = fonts(cx).editor.clone();
        let verb = match pending.to {
            ExportTo::File { .. } => crate::i18n::t("diagram_view.export"),
            ExportTo::Clipboard { .. } => crate::i18n::t("result_grid.copy"),
        };
        let shown = crate::i18n::tf(
            "exports.shown",
            &[
                ("verb", &verb),
                ("value1", &(group_thousands(pending.showing as u64))),
                (
                    "value2",
                    &(if pending.showing == 1 {
                        crate::i18n::t("edit_mode.row")
                    } else {
                        crate::i18n::t("palette.group.rows")
                    }),
                ),
            ],
        );
        let (note, sql) = match &pending.to {
            ExportTo::File {
                every_row: Ok(refetch),
            } => (
                crate::i18n::t("exports.export_all_rows_runs_this_statement_again").to_string(),
                Some(code_lines(
                    &refetch.sql,
                    syntax,
                    &cx.theme().highlight_theme,
                )),
            ),
            ExportTo::File {
                every_row: Err(reason),
            } => (
                crate::i18n::tf(
                    "exports.all_rows_cannot_be_exported",
                    &[("reason", &reason)],
                ),
                None,
            ),
            ExportTo::Clipboard { remedy } => (
                crate::i18n::tf("exports.to_copy_every_row", &[("remedy", &remedy)]),
                None,
            ),
        };
        let all = pending.offers_every_row();
        let workspace = cx.entity().downgrade();
        let (cancel, choose_shown, choose_all) = (workspace.clone(), workspace.clone(), workspace);
        let muted = |text: String| {
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(text)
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
                    dialog(t)
                        .debug_selector(|| "pending-export-dialog".into())
                        // Three buttons do not fit the standard card, and one
                        // that does not would hang out of it.
                        .w(px(layout::EXPORT_CHOICE_DIALOG_WIDTH))
                        .child(section_label(t, verb))
                        .child(muted(pending.situation.clone()))
                        .child(muted(note))
                        // The statement itself, as the run prompt shows it:
                        // a dialog offering to run SQL shows the SQL.
                        .children(sql.map(|sql| {
                            div()
                                .id("pending-export-sql")
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .p(px(layout::SPACE_SM))
                                .rounded(px(layout::RADIUS_CONTROL))
                                .bg(t.surface)
                                .font_family(code)
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text)
                                .children(sql.into_iter().map(|line| div().child(line)))
                        }))
                        .child(
                            div()
                                .flex()
                                // A count long enough to push a button off the
                                // card puts it on a row of its own instead.
                                .flex_wrap()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "pending-export",
                                        if all { 2 } else { 1 },
                                        button(
                                            "cancel-pending-export",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel.update(cx, |workspace, cx| {
                                                    workspace.cancel_pending_export(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "pending-export",
                                        if all { 1 } else { 0 },
                                        button(
                                            "export-shown",
                                            shown,
                                            if all { Tone::Quiet } else { Tone::Primary },
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = choose_shown.update(cx, |workspace, cx| {
                                                    workspace.answer_pending_export(false, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .children(all.then(|| {
                                    self.choice(
                                        "pending-export",
                                        0,
                                        button(
                                            "export-all",
                                            crate::i18n::t("exports.export_all_rows"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = choose_all.update(cx, |workspace, cx| {
                                                    workspace.answer_pending_export(true, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    )
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
thread_local! {
    /// The test platform's save panel drops the name it is offered.
    pub(super) static SUGGESTED_NAMES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The save panel, opened on the home directory with `stem` named in it.
pub(super) fn choose_path(
    stem: &str,
    extension: &str,
    cx: &mut Context<Workspace>,
) -> impl Future<Output = Option<PathBuf>> + use<> {
    choose_file(&format!("{stem}.{extension}"), cx)
}

fn choose_file(
    suggested: &str,
    cx: &mut Context<Workspace>,
) -> impl Future<Output = Option<PathBuf>> + use<> {
    let chosen = prompt_for_export(suggested, cx);
    async move { chosen.await.ok().flatten() }
}

/// The save panel, with `suggested` named in it. A bare name opens it on the
/// home directory; a path opens it on that path's folder, which is how "Go
/// back" returns to the folder the user had picked.
/// Keep picker failures distinct from a user cancelling the panel.
pub(super) fn prompt_for_export(
    suggested: &str,
    cx: &mut Context<Workspace>,
) -> impl Future<Output = Result<Option<PathBuf>, String>> + use<> {
    let path = Path::new(suggested);
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let name = path.file_name().map_or_else(
        || suggested.to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let directory = folder
        .or_else(|| crate::store::home().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    #[cfg(test)]
    SUGGESTED_NAMES.with_borrow_mut(|names| names.push(name.clone()));
    let chosen = cx.prompt_for_new_path(&directory, Some(&name));
    async move {
        match chosen.await {
            Ok(Ok(path)) => Ok(path),
            Ok(Err(error)) => Err(save_dialog_error(&error.to_string())),
            Err(_) => Ok(None),
        }
    }
}

fn save_dialog_error(reason: &str) -> String {
    if reason.contains("org.freedesktop.portal.Desktop") {
        return crate::i18n::t("exports.could_not_open_the_save_dialog_check").into();
    }
    crate::i18n::tf(
        "exports.could_not_open_the_save_dialog",
        &[("reason", &reason)],
    )
}

#[test]
fn missing_file_chooser_names_the_desktop_service_to_check() {
    let message = save_dialog_error(
        "The name org.freedesktop.portal.Desktop was not provided by any .service files",
    );
    assert!(message.contains("xdg-desktop-portal"));
    assert!(save_dialog_error("Permission denied").contains("Permission denied"));
}

/// The statement that fetches every row of a relation, through the gates
/// `requery_relation` puts a page through.
pub(super) fn relation_refetch(
    engine: Engine,
    schema: &str,
    relation: &str,
    filter: &str,
    sort: &[SortKey],
    key: &[String],
) -> Result<Refetch, &'static str> {
    let sql = relation_sql(engine, schema, relation, filter, sort, None, 0);
    let sql = sql::is_generated_select(engine, &sql)
        .then(|| sql::paged(engine, &sql, key))
        .flatten()
        .ok_or(crate::i18n::t(
            "exports.dbdelve_cannot_read_this_tab_s_filter",
        ))?;
    Ok(Refetch {
        sql,
        generated: true,
        binding: None,
    })
}

/// Whether a transaction or a session setting is open where `refetch`'s rows
/// came from: the session of the database a bound relation was read over,
/// which every tab bound to it shares, else the profile's own connection. One
/// is never seen from the other.
fn in_turn(profile: &Profile, refetch: &Refetch) -> bool {
    match &refetch.binding {
        Some(binding) => match profile.bound.get(&binding.database) {
            Some(BoundSession::Open(session)) => session.changed(),
            _ => false,
        },
        None => profile.in_turn().is_some(),
    }
}

/// Why fetching every row of `refetch` again for an export is refused, or
/// `None` when it may run: on a connection of its own, unasked by anything but
/// the dialog, so only when it cannot change anything and reads there what it
/// read here. Fails closed: anything unsure is a refusal with its reason.
///
/// A relation tab's statement is dbdelve's own and has passed its gates
/// already; a query tab's is the user's, run verbatim, so it has to be a lone
/// (`sql::stoppable`) plain read (`sql::plain_read`).
pub(crate) fn refetch_refusal(
    engine: Engine,
    refetch: &Refetch,
    mode: Mode,
    confirmed: &[Destructive],
    in_turn: bool,
) -> Option<&'static str> {
    let sql = refetch.sql.as_str();
    let verdict = sql::classify(engine, sql);
    if !refetch.generated {
        if verdict.destructive.contains(&Destructive::Unreadable) {
            return Some(crate::i18n::t(
                "exports.dbdelve_can_t_parse_the_statement_so",
            ));
        }
        if verdict.mode != Mode::ReadOnly
            || !verdict.destructive.is_empty()
            || !sql::rerunnable(engine, sql)
        {
            return Some(crate::i18n::t(
                "exports.the_statement_writes_and_running_it_again",
            ));
        }
        if !sql::plain_read(engine, sql) {
            return Some(crate::i18n::t(
                "exports.the_statement_reads_or_changes_what_only",
            ));
        }
        // One statement, as both parsers count: a file holds one result set.
        if !sql::stoppable(engine, sql) {
            return Some(crate::i18n::t(
                "exports.more_than_one_statement_ran_together_to",
            ));
        }
    }
    if sql::gate(&verdict, mode, confirmed).is_some() {
        return Some(crate::i18n::t(
            "exports.this_connection_s_mode_would_stop_the",
        ));
    }
    if in_turn {
        return Some(crate::i18n::t(
            "exports.this_connection_has_a_transaction_open_or",
        ));
    }
    None
}

/// The file's name and the failure's text stay out of the info line: either
/// can carry a path through the user's home, and a failure quotes the SQL.
fn log_export(format: ExportFormat, ended: Result<usize, &Ended>) {
    let format = format.extension();
    match ended {
        Ok(rows) => tracing::info!(format, rows, "export finished"),
        Err(Ended::Cancelled) => tracing::info!(format, "export cancelled"),
        Err(Ended::Failed(_)) => tracing::warn!(format, "export failed"),
    }
}

/// What a finished export says it wrote: its rows, or, where it wrote none
/// by design (`rows` is `None`), the structure it wrote instead.
fn exported(rows: Option<usize>, format: ExportFormat, path: &Path) -> String {
    // The structure alone is DDL, with no INSERT in it.
    let (what, label) = match rows {
        Some(rows) => (
            format!(
                "{} {}",
                group_thousands(rows as u64),
                if rows == 1 {
                    crate::i18n::t("palette.row")
                } else {
                    crate::i18n::t("palette.rows_2")
                }
            ),
            format.label(),
        ),
        None => (crate::i18n::t("exports.the_structure").to_string(), "SQL"),
    };
    crate::i18n::tf(
        "exports.exported_as_to",
        &[
            ("what", &what),
            ("label", &label),
            ("path", &(path.display())),
        ],
    )
}

impl Ended {
    pub(super) fn notice(&self, path: &Path) -> String {
        match self {
            Ended::Cancelled => crate::i18n::tf(
                "exports.the_export_was_cancelled_nothing_was_written",
                &[("path", &(path.display()))],
            ),
            Ended::Failed(error) => error.clone(),
        }
    }
}

pub(super) fn could_not_write(path: &Path) -> impl Fn(io::Error) -> Ended + '_ {
    move |error| {
        Ended::Failed(crate::i18n::tf(
            "exports.could_not_write",
            &[("path", &(path.display())), ("error", &error)],
        ))
    }
}

/// Write a file through a hidden sibling, renamed onto `path` only once
/// `write` has written it whole. A failed or cancelled export never leaves a
/// truncated file under the name the user chose, nor clobbers a file already
/// there until its replacement is complete.
pub(super) fn write_replacing<T>(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> Result<T, Ended>,
) -> Result<T, Ended> {
    let failed = could_not_write(path);
    let (partial, file) = staging(path).map_err(&failed)?;
    let mut out = BufWriter::new(file);
    let written = write(&mut out).and_then(|value| {
        // Closed before the rename, which Windows refuses over an open file.
        out.into_inner()
            .map_err(|error| failed(error.into_error()))?;
        std::fs::rename(&partial, path).map_err(&failed)?;
        Ok(value)
    });
    if written.is_err() {
        _ = std::fs::remove_file(&partial);
    }
    written
}

/// A new file beside `path` that nothing else writes: named apart per export,
/// and created only if no file has that name, so two exports to one path
/// never share an inode, and a `.partial` of anyone else's is never truncated.
fn staging(path: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    loop {
        let mut name = OsString::from(".");
        name.push(path.file_name().unwrap_or_default());
        name.push(format!(
            ".{}-{}.partial",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let candidate = path.with_file_name(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

fn write_shown(
    result: &QueryResult,
    format: ExportFormat,
    target: &InsertTarget,
    engine: Engine,
    path: &Path,
    csv: &Delimited,
) -> Result<(), Ended> {
    write_replacing(path, |out| {
        let failed = could_not_write(path);
        let mut writer = file_writer(out, format, engine, target, &result.columns, path, csv)
            .map_err(&failed)?;
        writer
            .rows(&result.rows, &result.cell_types)
            .map_err(&failed)?;
        writer.finish().map_err(failed).map(drop)
    })
}

/// The writer of a file at `path`, which spools a padded table beside it and
/// writes a CSV or TSV with the user's options, which no copy takes.
fn file_writer<W: io::Write>(
    out: W,
    format: ExportFormat,
    engine: Engine,
    target: &InsertTarget,
    columns: &[Column],
    path: &Path,
    csv: &Delimited,
) -> io::Result<Writer<W>> {
    let directory = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(format
        .writer(out, engine, target, columns, true)?
        .spooling_in(directory)
        .refusing_nul()
        .delimited(csv.for_format(format)))
}

/// `target`, for a file of `INSERT`s into a real table, told what the server
/// fills of it. On a session of its own, as the user's may be busy. A read that
/// fails leaves the target as it was, whose file names every column: the
/// server says so when it is run, and that is no reason to lose the export.
fn knowing_the_table(
    connection: &Connection,
    target: &InsertTarget,
    format: ExportFormat,
    engine: Engine,
) -> InsertTarget {
    let structure = target
        .relation
        .as_ref()
        .filter(|_| format == ExportFormat::Inserts && engine.syntax() == Syntax::Sql)
        .and_then(|(schema, table)| connection.apart().ok()?.structure(schema, table).ok());
    match structure {
        Some(structure) => target.clone().knowing(engine, &structure.columns),
        None => target.clone(),
    }
}

/// What `work` comes to, on a thread of its own so that a Cancel need not wait
/// for it: a read behind a schema lock waits as long as the lock does. `None`
/// when the thread died. One given up on ends with its connection.
fn unless_cancelled<T: Send + 'static>(
    progress: &ExportProgress,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>, Ended> {
    // Cancelled already: start no read to give up on. A thread left inside
    // DuckDB when the process exits aborts it as its statics are torn down.
    if progress.cancelled.load(Ordering::Relaxed) {
        return Err(Ended::Cancelled);
    }
    let (answered, answer) = mpsc::channel();
    std::thread::spawn(move || _ = answered.send(work()));
    while !progress.cancelled.load(Ordering::Relaxed) {
        match answer.recv_timeout(Duration::from_millis(15)) {
            Ok(value) => return Ok(Some(value)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
    Err(Ended::Cancelled)
}

/// Run `refetch` and write every row it returns to `path`, as they arrive.
#[allow(
    clippy::too_many_arguments,
    reason = "each is a different input of the one pass over the rows, with no struct that holds them yet"
)]
fn export_every_row(
    connection: &Connection,
    refetch: &Refetch,
    target: &InsertTarget,
    format: ExportFormat,
    read_only: bool,
    engine: Engine,
    path: &Path,
    progress: &ExportProgress,
    csv: &Delimited,
) -> Result<usize, Ended> {
    let (asking, asked) = (connection.clone(), target.clone());
    let known = unless_cancelled(progress, move || {
        knowing_the_table(&asking, &asked, format, engine)
    })?;
    let target = known.as_ref().unwrap_or(target);
    write_replacing(path, |out| {
        let sink = Sink {
            format,
            engine,
            target,
            path,
            csv,
            out: Some(out),
            writer: None,
            progress,
        };
        let written = stream(connection, refetch, read_only, sink, progress)?;
        // A Cancel clicked while the last rows were written still means
        // nothing lands under the user's name.
        match progress.cancelled.load(Ordering::Relaxed) {
            true => Err(Ended::Cancelled),
            false => Ok(written),
        }
    })
}

/// One thread runs the statement, and this one takes what it has fed and
/// writes it, so what is held at any moment is what arrived since the last
/// pass rather than the result.
fn stream(
    connection: &Connection,
    refetch: &Refetch,
    read_only: bool,
    mut sink: Sink,
    progress: &ExportProgress,
) -> Result<usize, Ended> {
    let feed = if sink.target.batch {
        Feed::for_table_copy(HELD_ROWS, &sink.target.computed)
    } else {
        Feed::bounded(HELD_ROWS)
    };
    // A user's statement goes out on a connection `query_alongside` opens and
    // stops under the run's token; a generated one on a session of its own,
    // stopped as that session, once it is open.
    let (cancel, stops) = match refetch.generated {
        true => (CancelToken::default(), OnceLock::new()),
        false => (CancelToken::alongside(), OnceLock::from(connection.clone())),
    };
    std::thread::scope(|scope| {
        let query = scope.spawn(|| {
            if !refetch.generated {
                return connection.query_alongside(
                    &refetch.sql,
                    &cancel,
                    Fetch {
                        limit: None,
                        feed: Some(&feed),
                        reads_only: true,
                        ..Fetch::default()
                    },
                    read_only,
                );
            }
            let own = connection.apart()?;
            if read_only {
                own.set_read_only(true)?;
            }
            let own = stops.get_or_init(|| own);
            if progress.cancelled.load(Ordering::Relaxed) {
                return Err(DbError {
                    message: crate::i18n::t("exports.cancelled_before_it_was_sent").into(),
                    position: None,
                });
            }
            own.generated(&refetch.sql, &cancel, Some(&feed), None)
        });

        let mut failure = None;
        let mut stopped_at: Option<Instant> = None;
        let mut stopper: Option<std::thread::ScopedJoinHandle<()>> = None;
        // Taken from until the statement is over, whatever happens, as the
        // bounded feed needs: a push it holds waits for this loop alone.
        while !query.is_finished() {
            let fed = feed.take();
            let arrived = !fed.rows.is_empty();
            let stopping = failure.is_some() || progress.cancelled.load(Ordering::Relaxed);
            // Taken and dropped while stopping, so what arrives before the
            // stop lands is not held either.
            if !stopping && let Err(ended) = sink.fed(fed) {
                failure = Some(ended);
            }
            // Sent again each second it runs on: a cancel can land before
            // the statement has started, and stop nothing. On a thread of its
            // own, since a cancel can wait for the statement to end -- a
            // ClickHouse `KILL … SYNC` does -- and the statement can be
            // waiting on this loop to take.
            if (failure.is_some() || progress.cancelled.load(Ordering::Relaxed))
                && stopped_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
                && stopper.as_ref().is_none_or(|stopper| stopper.is_finished())
            {
                if let Some(target) = stops.get() {
                    let cancel = &cancel;
                    stopper = Some(scope.spawn(move || _ = target.cancel(cancel)));
                }
                stopped_at = Some(Instant::now());
            }
            if !arrived {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let result = query
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        if failure.is_none() && !progress.cancelled.load(Ordering::Relaxed) {
            failure = sink.fed(feed.take()).err();
        }
        if let Some(ended) = failure {
            return Err(ended);
        }
        if progress.cancelled.load(Ordering::Relaxed) {
            return Err(Ended::Cancelled);
        }
        let result = result.map_err(|error| Ended::Failed(error.message))?;
        if !result.rest.is_empty() {
            return Err(several_sets());
        }
        if result.stopped.is_some() {
            return Err(Ended::Failed(
                crate::i18n::t("exports.the_statement_was_stopped_before_it_finished").into(),
            ));
        }
        // ponytail: MongoDB and Redis push nothing to a feed, so their rows
        // come back here, the whole result held in memory before the first is
        // written. Feeding their cursors as the SQL drivers do is the upgrade
        // path.
        sink.finish(result)
    })
}

fn several_sets() -> Ended {
    Ended::Failed(crate::i18n::t("exports.the_statement_returned_more_than_one_result").into())
}

/// Where an export's rows go: the file, behind a writer made once the first
/// rows say what the columns are.
struct Sink<'a> {
    format: ExportFormat,
    engine: Engine,
    target: &'a InsertTarget,
    path: &'a Path,
    csv: &'a Delimited,
    out: Option<&'a mut dyn io::Write>,
    writer: Option<Writer<&'a mut dyn io::Write>>,
    progress: &'a ExportProgress,
}

impl Sink<'_> {
    fn fed(&mut self, fed: db::Fed) -> Result<(), Ended> {
        match fed.set {
            0 => Ok(()),
            1 if fed.rows.is_empty() => Ok(()),
            1 => self.write(&fed.columns, fed.rows, &[]),
            _ => Err(several_sets()),
        }
    }

    fn write(
        &mut self,
        columns: &[Column],
        rows: Vec<Row>,
        cell_types: &[Vec<&str>],
    ) -> Result<(), Ended> {
        let rows = rendered(self.engine, columns, rows);
        let failed = could_not_write(self.path);
        if self.writer.is_none() {
            let out = self
                .out
                .take()
                .expect("a sink without a writer has its file");
            let writer = file_writer(
                out,
                self.format,
                self.engine,
                self.target,
                columns,
                self.path,
                self.csv,
            );
            self.writer = Some(writer.map_err(&failed)?);
        }
        let writer = self.writer.as_mut().expect("made above");
        writer.rows(&rows, cell_types).map_err(failed)?;
        self.progress.rows.fetch_add(rows.len(), Ordering::Relaxed);
        Ok(())
    }

    /// The rows the statement handed back rather than fed, then the end of
    /// the file. The number written, all told.
    ///
    /// Written a chunk at a time, Cancel asked between chunks: these can be
    /// the whole result, and a Cancel that waited for all of it to be written
    /// would come too late to stop anything.
    fn finish(mut self, result: QueryResult) -> Result<usize, Ended> {
        if self.writer.is_none() && result.rows.is_empty() {
            self.write(&result.columns, Vec::new(), &[])?;
        }
        let mut rows = result.rows.into_iter();
        let mut start = 0;
        loop {
            let chunk: Vec<Row> = rows.by_ref().take(FINISH_CHUNK).collect();
            if chunk.is_empty() {
                break;
            }
            if self.progress.cancelled.load(Ordering::Relaxed) {
                return Err(Ended::Cancelled);
            }
            let end = start + chunk.len();
            let cell_types = result.cell_types.get(start..end).unwrap_or(&[]);
            self.write(&result.columns, chunk, cell_types)?;
            start = end;
        }
        let writer = self.writer.take().expect("written above");
        let progress = self.progress;
        let cancelled = || progress.cancelled.load(Ordering::Relaxed);
        writer
            .finish_unless(&cancelled)
            .map_err(|error| match error.kind() {
                io::ErrorKind::Interrupted if cancelled() => Ended::Cancelled,
                _ => could_not_write(self.path)(error),
            })?;
        Ok(progress.rows.load(Ordering::Relaxed))
    }
}

/// `rows` with the cells a fed result handed over before their column's type
/// was known rendered by it, as `render_aside` does for the grid, so the file
/// shows what the grid would. A chunk taken before the types arrived stays as
/// it came: only the Postgres describe can be late, and only past its patience.
///
/// ponytail: the grid restyles such rows once the types come; a file cannot,
/// so a describe that answers past the feed's patience leaves the batches
/// written before it untyped, their geometry as raw EWKB. Holding the first
/// batch on the export's path until the describe answers or the statement
/// ends is the upgrade path, if a late describe is ever seen on an export.
fn rendered(engine: Engine, columns: &[Column], rows: Vec<Row>) -> Vec<Row> {
    let mut chunk = QueryResult {
        columns: columns.to_vec(),
        rows,
        ..QueryResult::default()
    };
    for (row, column, _, value) in db::render(db::unrendered(engine, &chunk)) {
        chunk.rows[row].replace(&[(column, Some(value.as_str()))]);
    }
    chunk.rows
}

mod csv_options;
mod schema;
mod schema_dialog;
mod table_copy;

pub(crate) use csv_options::CsvOptionsDialog;
#[cfg(test)]
pub(crate) use schema_dialog::Loading;
pub(crate) use schema_dialog::SchemaExportDialog;

#[cfg(test)]
mod round_trip;

/// Why a relation listed under `listed` is not exported from a connection now
/// on `active`: the connection moved to another database since the row was
/// drawn. `None` when the row named no database or it is still the one.
fn export_moved_refusal(listed: Option<&str>, active: Option<String>) -> Option<String> {
    let listed = listed?;
    (active.as_deref() != Some(listed)).then(|| {
        crate::i18n::tf(
            "exports.nothing_was_exported_the_row_is_in",
            &[("listed", &listed)],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ConnectionConfig;
    use crate::export::{LineEnd, Quoting};

    #[test]
    fn an_export_of_the_structure_alone_counts_no_rows() {
        let path = Path::new("schema.sql");
        assert_eq!(
            exported(Some(1_234), ExportFormat::Inserts, path),
            "Exported 1,234 rows as INSERTs to schema.sql."
        );
        assert_eq!(
            exported(None, ExportFormat::Inserts, path),
            "Exported the structure as SQL to schema.sql."
        );
    }

    #[test]
    fn a_relation_is_exported_only_while_the_connection_is_on_its_rows_database() {
        assert_eq!(export_moved_refusal(None, Some("db_b".into())), None);
        assert_eq!(
            export_moved_refusal(Some("db_a"), Some("db_a".into())),
            None
        );
        for active in [Some("db_b".to_string()), None] {
            let refusal = export_moved_refusal(Some("db_a"), active).expect("refused");
            assert!(refusal.contains("db_a"), "{refusal}");
        }
    }

    #[test]
    fn the_export_menu_holds_the_two_actions_of_the_selector_and_the_csv_options() {
        assert_eq!(
            [ExportMenu::COPY, ExportMenu::FILE, ExportMenu::CSV_OPTIONS].map(crate::i18n::t),
            [
                "Copy to clipboard",
                "Export to file\u{2026}",
                "CSV Options\u{2026}"
            ]
        );
    }

    #[test]
    fn the_selector_names_the_csv_delimiter_and_marks_any_other_change() {
        let csv = |delimiter, header| Delimited {
            delimiter,
            header,
            ..Delimited::default()
        };
        let crlf = Delimited {
            line_end: LineEnd::CrLf,
            ..Delimited::default()
        };
        let null = Delimited {
            null: "NULL".into(),
            ..Delimited::default()
        };
        let quoted = Delimited {
            quote: Quoting::All,
            ..Delimited::default()
        };
        let cases = [
            (ExportFormat::Csv, csv(',', true), "CSV"),
            (ExportFormat::Csv, csv(';', true), "CSV ;"),
            (ExportFormat::Csv, csv('|', true), "CSV |"),
            (ExportFormat::Csv, csv('\t', true), "CSV Tab"),
            (ExportFormat::Csv, csv(' ', true), "CSV Space"),
            (ExportFormat::Csv, csv('§', true), "CSV §"),
            (ExportFormat::Csv, csv(',', false), "CSV •"),
            (ExportFormat::Csv, crlf.clone(), "CSV •"),
            (ExportFormat::Csv, null.clone(), "CSV •"),
            (ExportFormat::Csv, quoted.clone(), "CSV •"),
            (ExportFormat::Csv, csv(';', false), "CSV ; •"),
            (ExportFormat::Tsv, csv(',', true), "TSV"),
            (ExportFormat::Tsv, csv(';', true), "TSV"),
            (ExportFormat::Tsv, csv(',', false), "TSV •"),
            (ExportFormat::Tsv, crlf, "TSV •"),
            (ExportFormat::Tsv, null, "TSV •"),
            (ExportFormat::Tsv, quoted, "TSV •"),
            (ExportFormat::Json, csv(';', false), "JSON"),
            (ExportFormat::Inserts, csv(';', false), "INSERTs"),
            (ExportFormat::Json, Delimited::default(), "JSON"),
            (ExportFormat::Inserts, Delimited::default(), "INSERTs"),
        ];
        for (format, options, label) in cases {
            assert_eq!(export_label(format, &options), label, "{options:?}");
        }
    }

    #[test]
    fn the_selector_greys_what_the_result_does_not_offer() {
        let target = InsertTarget::default();
        let offered: Vec<_> = ExportFormat::ALL
            .into_iter()
            .filter(|format| !format.offered_on(Engine::Redis, &target))
            .collect();
        assert_eq!(offered, [ExportFormat::Inserts]);
        assert!(
            ExportFormat::ALL
                .into_iter()
                .all(|format| format.offered_on(Engine::Postgres, &target))
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("dbdelve-export-{name}-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// The staging files `write_replacing` left in `directory`.
    fn staged(directory: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with('.') && name.ends_with(".partial")
            })
            .collect()
    }

    fn query(sql: &str) -> Refetch {
        Refetch {
            sql: sql.into(),
            generated: false,
            binding: None,
        }
    }

    #[test]
    fn every_row_is_fetched_again_only_for_a_lone_plain_read_on_a_fresh_session() {
        let refused = |sql: &str, mode: Mode, in_turn: bool| {
            refetch_refusal(Engine::Postgres, &query(sql), mode, &[], in_turn)
        };
        assert_eq!(refused("SELECT * FROM t", Mode::ReadOnly, false), None);
        assert_eq!(refused("SELECT * FROM t", Mode::Full, false), None);
        assert!(
            refused("SELECT * FROM t", Mode::ReadOnly, true)
                .unwrap()
                .contains("transaction")
        );
        assert!(
            refused("INSERT INTO t VALUES (1) RETURNING *", Mode::Full, false)
                .unwrap()
                .contains("writes")
        );
        assert!(refused("SELECT nextval('s')", Mode::Full, false).is_some());
        assert!(
            refused("selec * from t", Mode::Full, false)
                .unwrap()
                .contains("parse")
        );
        assert!(
            refetch_refusal(
                Engine::SqlServer,
                &query("SELECT 1 AS a; SELECT 2 AS b"),
                Mode::Full,
                &[],
                false
            )
            .unwrap()
            .contains("more than one")
        );
        assert!(
            refused("SELECT 1; SELECT 2", Mode::Full, false)
                .unwrap()
                .contains("more than one")
        );
        let relation = Refetch {
            sql: relation_sql(Engine::Postgres, "public", "t", "", &[], None, 0),
            generated: true,
            binding: None,
        };
        assert_eq!(
            refetch_refusal(Engine::Postgres, &relation, Mode::ReadOnly, &[], false),
            None
        );
        assert!(refetch_refusal(Engine::Postgres, &relation, Mode::ReadOnly, &[], true).is_some());
    }

    #[test]
    fn a_nul_is_refused_by_a_delimited_file_and_kept_by_the_clipboard() {
        let directory = scratch("delimited-nul");
        let result = QueryResult {
            columns: vec![Column {
                name: "note".into(),
                data_type: None,
            }],
            rows: crate::db::rows(vec![vec![Some("first".into())], vec![Some("a\0bc".into())]]),
            ..QueryResult::default()
        };
        for format in [ExportFormat::Csv, ExportFormat::Tsv] {
            let path = directory.join(format!("out.{}", format.extension()));
            std::fs::write(&path, "kept").unwrap();

            let error = write_shown(
                &result,
                format,
                &InsertTarget::default(),
                Engine::Sqlite,
                &path,
                &Delimited::default(),
            )
            .unwrap_err();
            assert!(error.notice(&path).contains("Choose JSON or INSERTs"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
            assert!(staged(&directory).is_empty());

            let copied = format
                .render(Engine::Sqlite, &InsertTarget::default(), &result)
                .unwrap();
            assert!(copied.contains("a\0bc"));
        }
        _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_failed_write_leaves_neither_the_file_nor_its_partial() {
        let directory = scratch("replace");
        let path = directory.join("out.csv");
        std::fs::write(&path, "kept").unwrap();
        let theirs = directory.join("out.csv.partial");
        std::fs::write(&theirs, "theirs").unwrap();

        let failed = write_replacing(&path, |out| {
            io::Write::write_all(out, b"half").unwrap();
            Err::<(), _>(Ended::Cancelled)
        });
        assert_eq!(failed, Err(Ended::Cancelled));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        assert_eq!(staged(&directory), Vec::<PathBuf>::new());

        // One export still writing while another to the same path completes.
        write_replacing(&path, |first| {
            io::Write::write_all(first, b"first").unwrap();
            write_replacing(&path, |second| {
                io::Write::write_all(second, b"second").map_err(could_not_write(&path))
            })
            .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "theirs");
        assert_eq!(staged(&directory), Vec::<PathBuf>::new());
        _ = std::fs::remove_dir_all(&directory);
    }

    /// As MongoDB and Redis hand theirs over: all at once, once the statement
    /// is done.
    #[test]
    fn rows_handed_back_whole_are_not_written_past_a_cancel() {
        let directory = scratch("finish");
        let path = directory.join("rows.csv");
        let finish = |progress: &ExportProgress| {
            let result = QueryResult {
                columns: vec![Column {
                    name: "n".into(),
                    data_type: None,
                }],
                rows: (0..2_500)
                    .map(|n| Row::new([Some(n.to_string())]).unwrap())
                    .collect(),
                ..QueryResult::default()
            };
            write_replacing(&path, |out| {
                let sink = Sink {
                    format: ExportFormat::Csv,
                    engine: Engine::MongoDb,
                    target: &InsertTarget::default(),
                    path: &path,
                    csv: &Delimited::default(),
                    out: Some(out),
                    writer: None,
                    progress,
                };
                sink.finish(result)
            })
        };

        assert_eq!(finish(&ExportProgress::default()), Ok(2_500));
        let progress = ExportProgress::default();
        progress.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(finish(&progress), Err(Ended::Cancelled));
        assert_eq!(progress.rows.load(Ordering::Relaxed), 0);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2_501);
        assert_eq!(staged(&directory), Vec::<PathBuf>::new());
        _ = std::fs::remove_dir_all(&directory);
    }

    /// Past every row limit there is, through the feed, and cancelled before
    /// it starts.
    #[test]
    fn every_row_streams_to_the_file_and_a_cancel_writes_nothing() {
        let directory = scratch("stream");
        let database = directory.join("rows.db");
        std::fs::write(&database, b"").unwrap();
        let connection = Connection::open(ConnectionConfig::Sqlite {
            path: database.display().to_string(),
            statement_timeout: 0,
        })
        .unwrap();
        let rows = 150_000;
        let refetch = query(&format!(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < {rows}) \
             SELECT x, 'row ' || x AS label FROM n"
        ));

        let path = directory.join("rows.csv");
        let progress = ExportProgress::default();
        let written = export_every_row(
            &connection,
            &refetch,
            &InsertTarget::default(),
            ExportFormat::Csv,
            true,
            Engine::Sqlite,
            &path,
            &progress,
            &Delimited::default(),
        );
        assert_eq!(written, Ok(rows));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), rows + 1);
        assert!(text.starts_with("x,label\n1,row 1\n"));
        assert!(text.ends_with(&format!("{rows},row {rows}\n")));

        let path = directory.join("cancelled.json");
        let progress = ExportProgress::default();
        progress.cancelled.store(true, Ordering::Relaxed);
        let written = export_every_row(
            &connection,
            &refetch,
            &InsertTarget::default(),
            ExportFormat::Json,
            true,
            Engine::Sqlite,
            &path,
            &progress,
            &Delimited::default(),
        );
        assert_eq!(written, Err(Ended::Cancelled));
        assert!(!path.exists());
        assert_eq!(staged(&directory), Vec::<PathBuf>::new());
        _ = std::fs::remove_dir_all(&directory);
    }

    /// Options set apart from every default the delimited writer has.
    fn semicolon_crlf_null() -> Delimited {
        Delimited {
            delimiter: ';',
            null: "NULL".into(),
            line_end: LineEnd::CrLf,
            ..Delimited::default()
        }
    }

    /// The export holds the options it was handed: one applied after it
    /// started is the next export's.
    #[test]
    fn shown_rows_are_written_with_the_options_taken_when_the_export_started() {
        let directory = scratch("shown-options");
        let result = QueryResult {
            columns: ["id", "note"]
                .map(|name| Column {
                    name: name.into(),
                    data_type: None,
                })
                .to_vec(),
            rows: crate::db::rows(vec![
                vec![Some("1".into()), None],
                vec![Some("2".into()), Some("a;b".into())],
            ]),
            ..QueryResult::default()
        };
        let mut applied = semicolon_crlf_null();
        let started = applied.clone();
        applied.delimiter = '|';
        applied.null.clear();
        applied.line_end = LineEnd::Lf;
        applied.quote = Quoting::All;
        assert_ne!(applied, started);

        let write = |format: ExportFormat| {
            let path = directory.join(format!("out.{}", format.extension()));
            write_shown(
                &result,
                format,
                &InsertTarget::default(),
                Engine::Sqlite,
                &path,
                &started,
            )
            .unwrap();
            String::from_utf8(std::fs::read(&path).unwrap()).unwrap()
        };
        assert_eq!(
            write(ExportFormat::Csv),
            "id;note\r\n1;NULL\r\n2;\"a;b\"\r\n"
        );
        // TSV keeps its tab and takes every other option.
        assert_eq!(
            write(ExportFormat::Tsv),
            "id\tnote\r\n1\tNULL\r\n2\ta;b\r\n"
        );
        assert_eq!(staged(&directory), Vec::<PathBuf>::new());
        _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn every_row_is_written_with_the_options_taken_when_the_export_started() {
        let directory = scratch("every-options");
        let database = directory.join("rows.db");
        std::fs::write(&database, b"").unwrap();
        let connection = Connection::open(ConnectionConfig::Sqlite {
            path: database.display().to_string(),
            statement_timeout: 0,
        })
        .unwrap();
        let refetch = query("SELECT 1 AS id, NULL AS note UNION ALL SELECT 2, 'a;b'");
        let mut applied = semicolon_crlf_null();
        let started = applied.clone();
        applied.delimiter = '|';
        applied.null.clear();
        applied.line_end = LineEnd::Lf;
        assert_ne!(applied, started);

        let path = directory.join("rows.csv");
        let written = export_every_row(
            &connection,
            &refetch,
            &InsertTarget::default(),
            ExportFormat::Csv,
            true,
            Engine::Sqlite,
            &path,
            &ExportProgress::default(),
            &started,
        );
        assert_eq!(written, Ok(2));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"id;note\r\n1;NULL\r\n2;\"a;b\"\r\n"
        );
        assert_eq!(staged(&directory), Vec::<PathBuf>::new());
        _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_cancel_does_not_wait_for_what_is_being_asked() {
        let progress = Arc::new(ExportProgress::default());
        let (release, held) = mpsc::channel::<()>();
        let cancel = progress.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel.cancelled.store(true, Ordering::Relaxed);
        });
        let waited = unless_cancelled(&progress, move || _ = held.recv());
        assert_eq!(waited, Err(Ended::Cancelled));
        drop(release);

        let quiet = ExportProgress::default();
        assert_eq!(unless_cancelled(&quiet, || 7), Ok(Some(7)));
    }

    #[test]
    fn only_a_file_of_inserts_into_a_table_that_can_be_read_is_told_about_it() {
        let directory = scratch("knowing");
        let database = directory.join("rows.db");
        std::fs::write(&database, b"").unwrap();
        let connection = Connection::open(ConnectionConfig::Sqlite {
            path: database.display().to_string(),
            statement_timeout: 0,
        })
        .unwrap();
        let knows_nothing = |target: &InsertTarget, format| {
            let known = knowing_the_table(&connection, target, format, Engine::Sqlite);
            assert_eq!(&known, target);
        };
        let gone = InsertTarget {
            relation: Some(("main".into(), "gone".into())),
            ..InsertTarget::default()
        };
        knows_nothing(&gone, ExportFormat::Inserts);
        knows_nothing(&gone, ExportFormat::Csv);
        knows_nothing(&InsertTarget::default(), ExportFormat::Inserts);

        _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn every_engine_has_a_statement_for_a_relation_with_no_filter_or_sort() {
        for engine in Engine::ALL {
            let refetch = relation_refetch(engine, "main", "notes", "", &[], &[]);
            assert!(refetch.is_ok(), "{engine:?}");
        }
    }

    #[test]
    fn a_nul_in_a_files_text_runs_back_where_sql_is_sqlites() {
        for (engine, name) in [
            (Engine::Sqlite, "sqlite-nul"),
            #[cfg(feature = "native-turso")]
            (Engine::Turso, "turso-nul"),
        ] {
            let directory = scratch(name);
            let path = directory.join("rows.db").display().to_string();
            std::fs::write(&path, b"").unwrap();
            let connection = Connection::open(match engine {
                Engine::Turso => ConnectionConfig::Turso {
                    path,
                    statement_timeout: 0,
                },
                _ => ConnectionConfig::Sqlite {
                    path,
                    statement_timeout: 0,
                },
            })
            .unwrap();
            let cancel = CancelToken::default();
            let run = |sql: &str| connection.query(sql, &cancel, Fetch::default()).unwrap();
            run("CREATE TABLE notes (id INTEGER, note TEXT)");
            run("INSERT INTO notes VALUES (1, 'a' || char(0) || 'b'), (2, char(0))");

            let file = directory.join("notes.sql");
            let refetch = relation_refetch(engine, "main", "notes", "", &[], &[]).unwrap();
            let target = InsertTarget {
                relation: Some(("main".into(), "notes".into())),
                ..InsertTarget::default()
            };
            let written = export_every_row(
                &connection,
                &refetch,
                &target,
                ExportFormat::Inserts,
                true,
                engine,
                &file,
                &ExportProgress::default(),
                &Delimited::default(),
            );
            assert_eq!(written, Ok(2), "{engine:?}");

            let exact = "SELECT id, hex(note) FROM notes ORDER BY id";
            let before = run(exact).rows;
            assert_eq!(before[0].get(1), Some("610062"), "{engine:?}");
            let file = std::fs::read_to_string(&file).unwrap();
            assert!(!file.contains('\0'), "{engine:?}");
            run("DELETE FROM notes");
            for statement in file.lines() {
                run(statement);
            }
            assert_eq!(run(exact).rows, before, "{engine:?}");
            _ = std::fs::remove_dir_all(&directory);
        }
    }

    #[test]
    fn a_relation_exported_as_sql_runs_back_into_a_copy_of_it() {
        let directory = scratch("inserts");
        let database = directory.join("rows.db");
        std::fs::write(&database, b"").unwrap();
        let connection = Connection::open(ConnectionConfig::Sqlite {
            path: database.display().to_string(),
            statement_timeout: 0,
        })
        .unwrap();
        let cancel = CancelToken::default();
        let run = |sql: &str| connection.query(sql, &cancel, Fetch::default()).unwrap();
        run("CREATE TABLE notes (id INTEGER, note TEXT, ratio REAL, data BLOB)");
        run("INSERT INTO notes VALUES (1, 'it''s', 1.5, x'ABCD'), (2, NULL, NULL, NULL)");

        let path = directory.join("notes.sql");
        let refetch = relation_refetch(Engine::Sqlite, "main", "notes", "", &[], &[]).unwrap();
        let target = InsertTarget {
            relation: Some(("main".into(), "notes".into())),
            ..InsertTarget::default()
        };
        let written = export_every_row(
            &connection,
            &refetch,
            &target,
            ExportFormat::Inserts,
            true,
            Engine::Sqlite,
            &path,
            &ExportProgress::default(),
            &Delimited::default(),
        );
        assert_eq!(written, Ok(2));

        let before = run("SELECT * FROM notes ORDER BY id").rows;
        run("DELETE FROM notes");
        for statement in std::fs::read_to_string(&path).unwrap().lines() {
            run(statement);
        }
        assert_eq!(run("SELECT * FROM notes ORDER BY id").rows, before);
        _ = std::fs::remove_dir_all(&directory);
    }
}

/// The status bar's Export menu: the clipboard copy and the file, each in the
/// format the selector beside it shows.
#[derive(Clone)]
pub(super) struct ExportMenu {
    pub(super) workspace: WeakEntity<Workspace>,
}

impl ExportMenu {
    pub(super) const COPY: &'static str = "exports.menu.copy";
    pub(super) const FILE: &'static str = "exports.menu.file";
    pub(super) const CSV_OPTIONS: &'static str = "exports.menu.csv_options";

    pub(super) fn build(
        &self,
        menu: PopupMenu,
        _: &mut Window,
        _: &mut gpui::Context<PopupMenu>,
    ) -> PopupMenu {
        let (copy, file) = (self.workspace.clone(), self.workspace.clone());
        let menu = menu
            .item(
                PopupMenuItem::new(crate::i18n::t(Self::COPY)).on_click(move |_, _, cx| {
                    _ = copy.update(cx, |workspace, cx| {
                        let format = workspace.effective_export_format(cx);
                        workspace.copy_picked_or_results(format, cx);
                    });
                }),
            )
            .item(
                PopupMenuItem::new(crate::i18n::t(Self::FILE)).on_click(move |_, _, cx| {
                    _ = file.update(cx, |workspace, cx| {
                        let format = workspace.effective_export_format(cx);
                        workspace.export_results(format, cx);
                    });
                }),
            );
        csv_options_item(menu, self.workspace.clone())
    }
}

/// The CSV Options entry both export menus end on, below a separator: the
/// options shape the file either menu writes.
fn csv_options_item(menu: PopupMenu, workspace: WeakEntity<Workspace>) -> PopupMenu {
    menu.separator().item(
        PopupMenuItem::new(crate::i18n::t(ExportMenu::CSV_OPTIONS)).on_click(
            move |_, window, cx| {
                _ = workspace.update(cx, |workspace, cx| workspace.open_csv_options(window, cx));
            },
        ),
    )
}

/// The "Export as" selector's name for `format`, marked while the options in
/// force change how it is written, so a remembered change is never invisible:
/// a CSV's delimiter by itself, any other change by ` •`. TSV keeps its tab
/// whatever the CSV delimiter is, so only the other changes mark it.
pub(super) fn export_label(format: ExportFormat, csv: &Delimited) -> String {
    let mut label = format.label().to_string();
    match format {
        ExportFormat::Csv => match csv.delimiter {
            ',' => {}
            '\t' => label.push_str(crate::i18n::t("exports.tab")),
            ' ' => label.push_str(crate::i18n::t("exports.space")),
            delimiter => {
                label.push(' ');
                label.push(delimiter);
            }
        },
        ExportFormat::Tsv => {}
        _ => return label,
    }
    let rest = Delimited {
        delimiter: Delimited::default().delimiter,
        ..csv.clone()
    };
    if !rest.is_default() {
        label.push_str(" •");
    }
    label
}

/// The "Export as" selector: every format, the ones the result does not offer
/// greyed.
#[derive(Clone)]
pub(super) struct ExportFormatMenu {
    pub(super) workspace: WeakEntity<Workspace>,
    pub(super) offered: Vec<(ExportFormat, bool)>,
    pub(super) shown: ExportFormat,
}

impl ExportFormatMenu {
    pub(super) fn build(&self, menu: PopupMenu) -> PopupMenu {
        let menu = self.offered.iter().fold(menu, |menu, &(format, offered)| {
            let workspace = self.workspace.clone();
            let label = match format == self.shown {
                true => format!("{} \u{2713}", format.label()),
                false => format.label().to_string(),
            };
            menu.item(PopupMenuItem::new(label).disabled(!offered).on_click(
                move |_, window, cx| {
                    _ = workspace.update(cx, |workspace, cx| {
                        workspace.set_export_format(format, cx);
                        workspace.focus_picked_rows(window, cx);
                    });
                },
            ))
        });
        csv_options_item(menu, self.workspace.clone())
    }
}
