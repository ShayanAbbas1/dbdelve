//! Opening a data file: a CSV, a Parquet or JSON file, or a spreadsheet,
//! picked from the palette, dropped on the window or opened by the desktop.
//!
//! There is no connection to think about. The files open in a DuckDB profile
//! held in memory -- one that is found if it exists and made if it does not --
//! each in a query tab of its own whose statement is the one DBDelve wrote to
//! read it, on screen and the user's to change: `SELECT * FROM read_csv(…)`.
//! The file itself is only ever read.
//!
//! A SQL file is the other kind: it opens in a query tab bound to it on the
//! connection in front, as the user's buffer, runs only when they run it, and
//! is written only when they save it.
//!
//! A database file dropped on the window is neither: it connects, as one the
//! desktop hands over does (`launch.rs`).

use std::path::{Path, PathBuf};

use gpui::{ExternalPaths, PathPromptOptions, PromptButton, PromptLevel};

use super::*;

use super::launch;
use crate::actions::{OpenSqlFiles, SaveQueryAs};
use crate::connection_form::starting_mode;
use crate::db::{
    DUCKDB_IN_MEMORY,
    data_file::{PickedFile, reader},
};
use crate::session::DataSource;
use crate::session::{Conflict, FileBinding, PendingOverwrite, Settle};
use crate::sql_file::{self, SqlText, file_name};

impl Workspace {
    /// The native file picker, then [`Workspace::open_data_files`].
    pub(crate) fn pick_data_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_files(Self::open_data_files, window, cx);
    }

    /// The native file picker, then [`Workspace::open_sorted`]. The picker
    /// cannot filter by extension, so anything but a `.sql` file is refused
    /// after it is picked.
    pub(crate) fn pick_sql_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.import_covers() {
            return;
        }
        self.pick_files(
            |workspace, paths, window, cx| {
                workspace.open_sorted(Vec::new(), paths, Vec::new(), window, cx)
            },
            window,
            cx,
        );
    }

    fn pick_files(
        &mut self,
        open: fn(&mut Self, Vec<PathBuf>, &mut Window, &mut Context<Self>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(crate::i18n::t("palette.verb.open").into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let picked = picked.await;
            _ = workspace.update_in(cx, |workspace, window, cx| match picked {
                Ok(Ok(Some(paths))) => open(workspace, paths, window, cx),
                Ok(Err(error)) => workspace.note(error.to_string(), cx),
                Ok(Ok(None)) | Err(_) => {}
            });
        })
        .detach();
    }

    pub(crate) fn drop_files(
        &mut self,
        dropped: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_files(dropped.paths().to_vec(), window, cx);
    }

    pub(crate) fn open_sql_files_action(
        &mut self,
        _: &OpenSqlFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pick_sql_files(window, cx);
    }

    pub(super) fn open_files(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (databases, files): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .partition(|path| launch::named_as_database(path));
        let (sql, data) = files.into_iter().partition(|path| is_sql_file(path));
        self.open_sorted(databases, sql, data, window, cx);
    }

    /// `handed` (desktop paths or dropped databases) and `sql` are read
    /// on the background executor, since a file on a stalled mount or a
    /// link to a pipe would hold the window for as
    /// long as it waits, and apart, so a SQL file that stalls holds no
    /// database back. Each database connects, the last in front, so each SQL
    /// file opens in a file tab on it rather than behind it, and only after
    /// them `data`, since opening a data file brings the DuckDB profile to
    /// the front. What was refused is said once all have opened.
    pub(super) fn open_sorted(
        &mut self,
        handed: Vec<PathBuf>,
        sql: Vec<PathBuf>,
        mut data: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let front = self.profile().map(|profile| profile.id.clone());
        let saved = self.saved_files();
        let resolved = spawn_blocking(cx.background_executor(), move || {
            launch::resolve(handed, saved)
        });
        let read = spawn_blocking(cx.background_executor(), move || {
            sql.iter()
                .map(|path| (sql_file::canonical(path), read_sql_file(path)))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let resolved = resolved.await;
            let Ok(target) = workspace.update_in(cx, |workspace, window, cx| {
                // Check after resolution, before registering even the first
                // database. Its scripts belong to this same open request.
                if workspace.split.is_some()
                    && workspace.would_switch_database_file(&resolved)
                    && workspace.pane_switch_blocked(cx)
                {
                    return Err(workspace.blocked_file_refusals(&resolved));
                }
                let (database, files, refused) = workspace.take_files(resolved, window, cx);
                data.extend(files);
                let front = match database {
                    Some(index) => {
                        if workspace.active == Some(index) && workspace.form.is_none() {
                            // Retry a disconnected file without clearing prompts or
                            // resuming a parked batch on the current connection.
                            workspace.connect_active(cx);
                        } else {
                            workspace.activate(index, cx);
                        }
                        workspace
                            .profiles
                            .get(index)
                            .map(|profile| profile.id.clone())
                    }
                    None => front,
                };
                Ok((front, refused))
            }) else {
                return;
            };
            let (scripts, mut refused) = match target {
                Ok((front, refused)) => (Some((front, read.await)), refused),
                Err(refused) => (None, refused),
            };
            _ = workspace.update_in(cx, |workspace, window, cx| {
                if let Some((front, read)) = scripts {
                    refused.extend(workspace.open_sql_tabs(front, read, window, cx));
                }
                if !data.is_empty() {
                    refused.extend(workspace.open_data_tabs(data, window, cx));
                }
                workspace.note_refused(refused, cx);
            });
        })
        .detach();
    }

    /// Each file in a tab bound to it on `front`, the connection in front
    /// when they were picked, and what was refused, for the caller to say
    /// once everything has opened: every new tab clears the notice, and a
    /// data file moves the front. A file already open anywhere brings its own
    /// tab up instead, after the rest have opened, since that can move the
    /// front.
    fn open_sql_tabs(
        &mut self,
        front: Option<String>,
        read: Vec<(PathBuf, Result<SqlText, String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        if read.is_empty() {
            return Vec::new();
        }
        // A link and its file, picked together, are one file.
        let mut seen = std::collections::HashSet::new();
        let (open, read): (Vec<_>, Vec<_>) = read
            .into_iter()
            .filter(|(path, _)| seen.insert(path.clone()))
            .partition(|(path, _)| self.tab_on_file(path).is_some());
        let mut refused = Vec::new();
        if !read.is_empty() {
            refused = self.open_new_sql_tabs(front, read, window, cx);
        }
        for (path, _) in open {
            self.bring_up_file(&path, window, cx);
            self.remember_held_file(&path, cx);
        }
        refused
    }

    fn open_new_sql_tabs(
        &mut self,
        front: Option<String>,
        read: Vec<(PathBuf, Result<SqlText, String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let Some(front) = front else {
            return vec![crate::i18n::t("files.open_a_connection_to_open_a_sql").to_string()];
        };
        // Only while the user was waiting on a stalled read could another
        // connection have come to the front, and the files are not theirs.
        if self.profile().map(|profile| &profile.id) != Some(&front) {
            return vec![crate::i18n::t("files.the_sql_files_were_not_opened_another").to_string()];
        }
        if self.engine().syntax() != db::Syntax::Sql {
            return vec![crate::i18n::t("files.a_sql_file_opens_only_on_a").to_string()];
        }
        let mut refused = Vec::new();
        for (path, read) in read {
            match read {
                Ok(read) => {
                    // `open_file_tab` has said why, which is the notice to keep.
                    if self.open_file_tab(path, read, window, cx).is_none() {
                        return Vec::new();
                    }
                }
                Err(message) => refused.push(message),
            }
        }
        refused
    }

    /// The connection and tab bound to `path`, wherever it is open: one tab
    /// per file across the whole app, so no two buffers save over each other.
    pub(super) fn tab_on_file(&self, path: &Path) -> Option<(usize, u64)> {
        self.profiles
            .iter()
            .enumerate()
            .find_map(|(index, profile)| Some((index, profile.session.tab_on(path)?)))
    }

    /// Bring the tab bound to `path` to the front, with its connection, as a
    /// click on its chip would. Whether there was one.
    pub(crate) fn bring_up_file(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.tab_on_file(path) {
            Some((index, id)) => {
                self.activate_chip(index, Tab::Query(id), window, cx);
                true
            }
            None => false,
        }
    }

    /// A new tab in front on the connection in front, bound to `path` and
    /// holding `read`, by its id, or `None` when none could be made. A file
    /// open anywhere already brings its own tab up instead.
    pub(crate) fn open_file_tab(
        &mut self,
        path: PathBuf,
        read: SqlText,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let path = sql_file::canonical(&path);
        if let Some((_, id)) = self.tab_on_file(&path) {
            self.bring_up_file(&path, window, cx);
            self.remember_held_file(&path, cx);
            return Some(id);
        }
        if let Err(message) = self.persist_buffer(cx) {
            self.note(message, cx);
            return None;
        }
        let (engine, row_limit) = (self.engine(), self.settings.row_limit);
        let sorting = Sorting::new(self.settings.client_sort);
        self.sql_directory = path.parent().map(Path::to_path_buf);
        let profile = self.profile_mut()?;
        let id = profile.session.next_query_id;
        profile.session.next_query_id += 1;
        profile.session.notice = None;
        let profile_id = profile.id.clone();
        let file = FileBinding {
            path: path.clone(),
            saved: Some(read.text.clone()),
            bom: read.bom,
            stamp: Some(read.stamp),
            conflict: None,
        };
        let tab = QueryTab::new(
            &profile_id,
            id,
            read.text,
            Some(file),
            engine,
            sorting,
            row_limit,
            window,
            cx,
        );
        let profile = self.profile_mut()?;
        profile.session.queries.push(tab);
        profile.session.place_last(TabKey::File(path.clone()));
        self.register_pane_tab(Tab::Query(id));
        self.install_completions(&profile_id, cx);
        self.activate_tab(Tab::Query(id), window, cx);
        self.remember_file(&profile_id, &path, cx);
        self.remember_profiles(cx);
        Some(id)
    }

    /// `path`, resolved through its links, first among `profile_id`'s recent
    /// files. A saved query's file is not one: the Files group lists it as
    /// the query until it is moved.
    pub(crate) fn remember_file(&mut self, profile_id: &str, path: &Path, cx: &mut Context<Self>) {
        let Some(profile) = self
            .profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
        else {
            return;
        };
        if path.parent() == Some(profile.session.query_directory.as_path()) {
            return;
        }
        profile.recent_files_changed();
        let found = profile.missing_files.remove(path);
        if profile.recent_files.first().map(PathBuf::as_path) == Some(path) {
            if found {
                cx.notify();
            }
            return;
        }
        crate::session::remember_recent(
            &mut profile.recent_files,
            &mut profile.recent_added,
            path.to_path_buf(),
        );
        self.profiles_unsaved = true;
        // Rebuilt only once the event in hand is done: a click on the file's
        // row brings it up, and the tree then selects the row it drew under
        // the pointer by its index. A file rejoining the list, and one the cap
        // pushes out, can give that index to another file in either order.
        let workspace = cx.entity().downgrade();
        let profile_id = profile_id.to_string();
        cx.defer(move |cx| {
            _ = workspace.update(cx, |workspace, cx| {
                workspace.refresh_query_library(&profile_id, cx)
            });
        });
    }

    /// [`Self::remember_file`] on the connection whose tab holds `path`.
    fn remember_held_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some((index, _)) = self.tab_on_file(path) {
            let profile_id = self.profiles[index].id.clone();
            self.remember_file(&profile_id, path, cx);
        }
    }

    /// A row of the Files group: its tab brought up when one is open, else
    /// the file read on the blocking pool, as any SQL file is, into a file
    /// tab whatever its extension, since Save As binds whatever name was
    /// typed. One gone since asks to leave the list.
    pub(crate) fn open_listed_file(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.import_covers() {
            return;
        }
        if self.bring_up_file(&path, window, cx) {
            self.remember_held_file(&path, cx);
            return;
        }
        let front = self.profile().map(|profile| profile.id.clone());
        let read = spawn_blocking(cx.background_executor(), {
            let path = path.clone();
            move || sql_file::read(&path)
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let read = read.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                let read = match read {
                    Ok(Some(read)) => Ok(read),
                    Err(message) => Err(message),
                    Ok(None) => {
                        if let Some(profile) = workspace
                            .profile_mut()
                            .filter(|profile| Some(&profile.id) == front.as_ref())
                        {
                            profile.missing_files.insert(path.clone());
                            profile.recent_files_changed();
                            profile.session.pending_forget = Some(path);
                            cx.notify();
                        }
                        return;
                    }
                };
                let refused = workspace.open_sql_tabs(front, vec![(path, read)], window, cx);
                workspace.note_refused(refused, cx);
            });
        })
        .detach();
    }

    /// How every connection's Files group orders its rows.
    pub(crate) fn set_files_order(
        &mut self,
        order: crate::explorer::FilesOrder,
        cx: &mut Context<Self>,
    ) {
        if self.settings.files_order == order {
            return;
        }
        self.settings.files_order = order;
        let ids: Vec<String> = self
            .profiles
            .iter()
            .map(|profile| profile.id.clone())
            .collect();
        for id in ids {
            self.refresh_query_library(&id, cx);
        }
        self.remember_profiles(cx);
        cx.notify();
    }

    /// Remove from List: `path` leaves the front connection's recent files.
    /// The file itself is never touched.
    pub(crate) fn forget_recent_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(profile) = self.profile_mut() else {
            return;
        };
        profile.recent_files.retain(|held| held != path);
        profile.recent_added.retain(|held| held != path);
        profile.missing_files.remove(path);
        profile.recent_files_changed();
        let profile_id = profile.id.clone();
        self.refresh_query_library(&profile_id, cx);
        self.remember_profiles(cx);
    }

    /// Remove, from the question a gone file's row raised.
    pub(crate) fn confirm_forget_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_forget.take())
        else {
            return;
        };
        self.forget_recent_file(&path, cx);
        self.refocus_front();
    }

    pub(crate) fn cancel_forget_file(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_forget.take())
            .is_some();
        if cancelled {
            self.refocus_front();
            cx.notify();
        }
        cancelled
    }

    /// Which of every connection's recent files are gone, for the Files
    /// group to grey: at launch and whenever the window comes forward. On
    /// the blocking pool, since one on a stalled mount waits as long as it
    /// does.
    pub(crate) fn look_at_recent_files(&mut self, cx: &mut Context<Self>) {
        let recent: Vec<(String, u64, Vec<PathBuf>)> = self
            .profiles
            .iter()
            .filter(|profile| !profile.recent_files.is_empty())
            .map(|profile| {
                let generation = profile.recent_generation;
                (profile.id.clone(), generation, profile.recent_files.clone())
            })
            .collect();
        if recent.is_empty() {
            return;
        }
        let looked = spawn_blocking(cx.background_executor(), move || {
            recent
                .into_iter()
                .map(|(id, generation, paths)| {
                    let gone = paths
                        .into_iter()
                        .filter(|path| matches!(path.try_exists(), Ok(false)))
                        .collect::<HashSet<_>>();
                    (id, generation, gone)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |workspace, cx| {
            let looked = looked.await;
            _ = workspace.update(cx, |workspace, cx| {
                for (id, generation, gone) in looked {
                    if let Some(profile) = workspace.profiles.iter_mut().find(|p| p.id == id) {
                        profile.take_missing(generation, gone);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Save the buffer in front to its file, or ask where for an untitled
    /// one.
    pub(crate) fn save_query(
        &mut self,
        _: &SaveQuery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.import_covers() {
            return;
        }
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(tab) = profile.session.active_query_tab() else {
            return;
        };
        match &tab.file {
            Some(_) => {
                let id = tab.id;
                self.save_in_place(vec![id], false, window, cx);
            }
            None => self.save_query_as(&SaveQueryAs, window, cx),
        }
    }

    /// Save each of the file tabs `ids` on the connection in front to its
    /// own file, closing it once written when `close`. One whose file
    /// someone else wrote since is left for the Overwrite question.
    pub(crate) fn save_in_place(
        &mut self,
        ids: Vec<u64>,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile() else {
            return;
        };
        let profile_id = profile.id.clone();
        let mut asking = Vec::new();
        let mut writing = Vec::new();
        for id in ids {
            let Some(file) = profile
                .session
                .query_tab(id)
                .and_then(|tab| tab.file.as_ref())
            else {
                continue;
            };
            // ponytail: stat on the window's thread, as the write after it
            // is; one call, but a stalled mount holds the window for it.
            let now = sql_file::stamp(&file.path);
            let on_disk = || {
                let read = sql_file::read(&file.path).ok()??;
                Some((read.text, read.bom))
            };
            match file.overwrites(&now, on_disk) {
                true => asking.push(id),
                false => writing.push((id, file.path.clone())),
            }
        }
        self.save_each(&profile_id, writing, close, window, cx);
        if asking.is_empty() {
            return;
        }
        if let Some(profile) = self.profile_mut() {
            profile.session.pending_overwrite = Some(PendingOverwrite {
                tabs: asking,
                close,
            });
        }
        self.ask_to_overwrite(window, cx);
        cx.notify();
    }

    /// Overwrite / Cancel, over the files `pending_overwrite` holds.
    fn ask_to_overwrite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self
            .profile()
            .and_then(|profile| profile.session.pending_overwrite.as_ref())
        else {
            return;
        };
        let message = match pending.tabs.as_slice() {
            [id] => match self.file_name_of(*id) {
                Some(name) => {
                    crate::i18n::tf("files.changed_on_disk_overwrite_it", &[("name", &name)])
                }
                None => return,
            },
            tabs => crate::i18n::tf(
                "files.files_changed_on_disk_overwrite_them",
                &[("tabs_len", &(tabs.len()))],
            ),
        };
        let answers = [
            PromptButton::ok(crate::i18n::t("files.overwrite")),
            PromptButton::cancel(crate::i18n::t("menu.cancel")),
        ];
        self.ask(
            &message,
            &answers,
            window,
            cx,
            |workspace, answer, window, cx| match answer {
                0 => workspace.confirm_overwrite(window, cx),
                _ => _ = workspace.cancel_overwrite(cx),
            },
        );
    }

    /// Save / Don't Save / Cancel, over closing the file tabs a
    /// `pending_discard` holds for their unsaved changes.
    pub(crate) fn ask_to_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(discard) = self
            .profile()
            .and_then(|profile| profile.session.pending_discard.as_ref())
        else {
            return;
        };
        let message = match discard.tabs().collect::<Vec<_>>().as_slice() {
            [Tab::Query(id)] => match self.file_name_of(*id) {
                Some(name) => crate::i18n::tf("files.save_changes_to", &[("name", &name)]),
                None => return,
            },
            tabs => crate::i18n::tf(
                "files.save_changes_to_files",
                &[("tabs_len", &(tabs.len()))],
            ),
        };
        let answers = [
            PromptButton::ok(crate::i18n::t("toolbar.save")),
            PromptButton::new(crate::i18n::t("files.don_t_save")),
            PromptButton::cancel(crate::i18n::t("menu.cancel")),
        ];
        self.ask(
            &message,
            &answers,
            window,
            cx,
            |workspace, answer, window, cx| match answer {
                0 => workspace.save_and_close(window, cx),
                1 => workspace.confirm_discard_close(window, cx),
                _ => _ = workspace.cancel_discard_close(cx),
            },
        );
    }

    /// The platform's own dialog where it has one (macOS, Windows), and
    /// `crate::prompt`'s where it does not; in either, the `PromptButton::Ok`
    /// takes Return and the `PromptButton::Cancel` Escape.
    pub(super) fn ask(
        &mut self,
        message: &str,
        answers: &[PromptButton],
        window: &mut Window,
        cx: &mut Context<Self>,
        answered: impl FnOnce(&mut Self, usize, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let answer = window.prompt(PromptLevel::Warning, message, None, answers, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            // Dropped unanswered, the dialog went with its window.
            let Ok(answer) = answer.await else {
                return;
            };
            _ = workspace.update_in(cx, |workspace, window, cx| {
                answered(workspace, answer, window, cx)
            });
        })
        .detach();
    }

    fn file_name_of(&self, id: u64) -> Option<String> {
        let tab = self.profile()?.session.query_tab(id)?;
        Some(file_name(&tab.file.as_ref()?.path))
    }

    /// Overwrite: write each tab the question was asked about over whatever
    /// its file holds now.
    pub(crate) fn confirm_overwrite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((profile_id, pending)) = self.profile_mut().and_then(|profile| {
            let pending = profile.session.pending_overwrite.take()?;
            Some((profile.id.clone(), pending))
        }) else {
            return;
        };
        let tabs = pending
            .tabs
            .into_iter()
            .filter_map(|id| {
                let tab = self.profile()?.session.query_tab(id)?;
                Some((id, tab.file.as_ref()?.path.clone()))
            })
            .collect();
        self.save_each(&profile_id, tabs, pending.close, window, cx);
        self.refocus_front();
        cx.notify();
    }

    pub(crate) fn cancel_overwrite(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_overwrite.take())
            .is_some();
        if cancelled {
            self.refocus_front();
            cx.notify();
        }
        cancelled
    }

    /// Look at the front tab's file and settle what changed on disk since
    /// the tab last read or wrote it: on the window coming forward and on
    /// the tab coming to the front.
    ///
    /// ponytail: a look on focus misses an edit made in another editor
    /// while DBDelve keeps focus, so a buffer can be stale until the next
    /// switch; a file watcher (`notify`) is the upgrade if anyone reports
    /// it. The stat, and a reload's read, run on the window's thread. It
    /// trusts the stamp alone, so a same-length edit inside one tick of a
    /// coarse clock, or by a tool that keeps timestamps, is not seen here;
    /// Save compares the text before writing, so nothing is overwritten
    /// unasked, and comparing on every look is the upgrade.
    pub(crate) fn check_front_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, settle)) = self.profile().and_then(|profile| {
            let tab = profile.session.active_query_tab()?;
            let file = tab.file.as_ref()?;
            let now = sql_file::stamp(&file.path).ok()?;
            Some((tab.id, file.settle(now, tab.dirty)))
        }) else {
            return;
        };
        match settle {
            Settle::Keep => {}
            Settle::Reload => self.take_disk(id, true, window, cx),
            Settle::Ask => {
                if let Some(file) = self.front_file_mut(id) {
                    file.conflict = Some(Conflict::Asking);
                }
                cx.notify();
            }
            Settle::Gone => self.mark_gone(id, cx),
        }
    }

    /// Tab `id` on the connection in front takes its file as it is on disk
    /// now: into the buffer as well when `reload`, or, for Keep Mine, as
    /// only the text the buffer is compared with, the next Save asking.
    pub(crate) fn take_disk(
        &mut self,
        id: u64,
        reload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.front_file_mut(id).map(|file| file.path.clone()) else {
            return;
        };
        let read = match sql_file::read(&path) {
            Ok(Some(read)) => read,
            Ok(None) => return self.mark_gone(id, cx),
            Err(message) => return self.note(message, cx),
        };
        let Some(tab) = self
            .profile_mut()
            .and_then(|profile| profile.session.query_tab_mut(id))
        else {
            return;
        };
        if reload {
            tab.editor.update(cx, |editor, cx| {
                let at = editor.cursor().min(read.text.len());
                editor.set_value(read.text.clone(), window, cx);
                editor.set_selected_range(at..at, cx);
            });
        }
        if let Some(file) = &mut tab.file {
            file.saved = Some(read.text);
            file.bom = read.bom;
            file.stamp = Some(read.stamp);
            file.conflict = (!reload).then_some(Conflict::KeptMine);
        }
        // `set_value` emits no change, so nothing else marks the tab.
        tab.refresh_dirty(cx);
        self.profiles_unsaved = true;
        cx.notify();
    }

    /// Reload or Keep Mine, from the tab's bar. The bar goes with the
    /// answer, and a button pressed from the keyboard goes with it, so the
    /// keyboard goes back to the buffer rather than to nothing.
    pub(crate) fn answer_file_bar(
        &mut self,
        id: u64,
        reload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.take_disk(id, reload, window, cx);
        self.refocus_front();
        cx.notify();
    }

    /// Tab `id`'s file is gone: the tab keeps its text, stays bound and is
    /// dirty, and Save writes the file again.
    pub(super) fn mark_gone(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self
            .profile_mut()
            .and_then(|profile| profile.session.query_tab_mut(id))
        else {
            return;
        };
        if let Some(file) = &mut tab.file {
            file.saved = None;
            file.stamp = None;
            file.conflict = None;
        }
        tab.refresh_dirty(cx);
        self.profiles_unsaved = true;
        cx.notify();
    }

    fn front_file_mut(&mut self, id: u64) -> Option<&mut FileBinding> {
        self.profile_mut()?.session.query_tab_mut(id)?.file.as_mut()
    }

    /// Ask where to save the buffer in front, then save it there and bind
    /// its tab to that file. A file tab's old file is left as it was.
    pub(crate) fn save_query_as(
        &mut self,
        _: &SaveQueryAs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.import_covers() {
            return;
        }
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(tab) = profile.session.active_query_tab() else {
            return;
        };
        let (profile_id, id) = (profile.id.clone(), tab.id);
        let path = tab.file.as_ref().map(|file| file.path.clone());
        let directory = path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.sql_directory.clone())
            .or_else(|| crate::store::home().ok())
            .unwrap_or_else(|| PathBuf::from("/"));
        let suggested = path
            .as_deref()
            .map_or_else(|| "query.sql".to_string(), file_name);
        let chosen = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn_in(window, async move |workspace, cx| {
            let chosen = chosen.await;
            _ = workspace.update(cx, |workspace, cx| match chosen {
                Ok(Ok(Some(path))) => {
                    let typed_extension = path.extension().is_some();
                    let path = sql_file::canonical(&sql_file::with_sql_extension(path));
                    // The panel asked about replacing the name typed, not this one.
                    if !typed_extension && path.exists() {
                        workspace.note(
                            crate::i18n::tf(
                                "files.already_exists",
                                &[("file_name_path", &(file_name(&path)))],
                            ),
                            cx,
                        );
                        return;
                    }
                    if let Err(message) = workspace.save_tab(&profile_id, id, path, cx) {
                        workspace.note(message, cx);
                    }
                }
                Ok(Err(error)) => workspace.note(error.to_string(), cx),
                Ok(Ok(None)) | Err(_) => {}
            });
        })
        .detach();
    }

    /// Save each of `tabs`, by id and path, closing each one written when
    /// `close`. The first failure is said last, or the notices of the saves
    /// after it would hide why its tab is still open.
    fn save_each(
        &mut self,
        profile_id: &str,
        tabs: Vec<(u64, PathBuf)>,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut failed = None;
        for (id, path) in tabs {
            match self.save_tab(profile_id, id, path, cx) {
                Ok(()) if close => self.close_now(Tab::Query(id), window, cx),
                Ok(()) => {}
                Err(message) => _ = failed.get_or_insert(message),
            }
        }
        if let Some(message) = failed {
            self.note(message, cx);
        }
    }

    /// Write tab `id` of `profile_id` to `path` exactly as it holds it, and
    /// bind the tab there, or why it was not written. Its scratch file goes
    /// once the file is written: nothing is unsaved any more.
    ///
    /// ponytail: written on the window's thread, so a file on a stalled mount
    /// holds the window until the write gives up; the blocking pool is the
    /// upgrade, with the text written kept as the saved text.
    fn save_tab(
        &mut self,
        profile_id: &str,
        id: u64,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self
            .tab_on_file(&path)
            .is_some_and(|(index, other)| other != id || self.profiles[index].id != profile_id)
        {
            return Err(crate::i18n::tf(
                "files.is_open_in_another_tab",
                &[("file_name_path", &(file_name(&path)))],
            ));
        }
        let gone = || {
            crate::i18n::tf(
                "files.is_not_open_any_more",
                &[("file_name_path", &(file_name(&path)))],
            )
        };
        let Some(profile) = self
            .profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
        else {
            return Err(gone());
        };
        let Some(tab) = profile.session.query_tab(id) else {
            return Err(gone());
        };
        let text = tab.editor.read(cx).text().to_string();
        let bom = tab.file.as_ref().is_some_and(|file| file.bom);
        let scratch_unread = tab.scratch_unread;
        let from = match &tab.file {
            Some(file) => TabKey::File(file.path.clone()),
            None => TabKey::Unsaved(id),
        };
        let stamp = sql_file::write(&path, &text, bom)?;
        // Save As into the saved queries' folder adds one the sidebar lists.
        let new_saved_query = from != TabKey::File(path.clone())
            && path.parent() == Some(profile.session.query_directory.as_path());
        profile.session.rekey(&from, TabKey::File(path.clone()));
        if let Some(tab) = profile.session.query_tab_mut(id) {
            tab.file = Some(FileBinding {
                path: path.clone(),
                saved: Some(text),
                bom,
                stamp: Some(stamp),
                conflict: None,
            });
            tab.refresh_dirty(cx);
        }
        self.sql_directory = path.parent().map(Path::to_path_buf);
        let deleted = match scratch_unread {
            true => Ok(()),
            false => crate::store::delete_scratch(profile_id, id),
        };
        let note = match deleted {
            Ok(()) => crate::i18n::tf("files.saved", &[("file_name_path", &(file_name(&path)))]),
            Err(message) => message,
        };
        if new_saved_query {
            self.reload_queries_of(profile_id, cx);
        }
        self.remember_file(profile_id, &path, cx);
        self.note(note, cx);
        self.remember_profiles(cx);
        Ok(())
    }

    /// Mark tab `id` of `profile_id` dirty or clean as its editor now reads.
    pub(crate) fn buffer_changed(&mut self, profile_id: &str, id: u64, cx: &mut Context<Self>) {
        let changed = self
            .profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
            .and_then(|profile| profile.session.query_tab_mut(id))
            .is_some_and(|tab| tab.refresh_dirty(cx));
        if changed {
            // What a quit writes for the tab (`StoredQueryTab::saved_hash`).
            self.profiles_unsaved = true;
            cx.notify();
        }
    }

    pub(super) fn note_refused(&mut self, refused: Vec<String>, cx: &mut Context<Self>) {
        if !refused.is_empty() {
            self.note(refused.join(" "), cx);
        }
    }

    pub(super) fn open_data_files(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refused = self.open_data_tabs(paths, window, cx);
        self.note_refused(refused, cx);
    }

    /// Each file in a query tab on the DuckDB profile, and what was refused,
    /// as [`Workspace::open_sql_tabs`] hands it back.
    pub(super) fn open_data_tabs(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let mut statements = Vec::new();
        let mut refused = Vec::new();
        for path in &paths {
            match reading(path) {
                Some(sql) => statements.push((path, sql)),
                None => refused.push(crate::i18n::tf(
                    "files.is_not_a_csv_tsv_parquet_json",
                    &[("file_name_path", &(file_name(path)))],
                )),
            }
        }
        if statements.is_empty() {
            return refused;
        }
        // A picker or a data-only drop reaches this point without opening
        // a database. Keep the outgoing board until its owner is verified.
        if let Err(message) = self.check_file_board_owner() {
            refused.push(message);
            return refused;
        }

        let blocked = || {
            let files = statements
                .iter()
                .map(|(path, _)| file_name(path))
                .collect::<Vec<_>>()
                .join(", ");
            crate::i18n::tf("files.reopen_after_edit", &[("files", &files)])
        };
        let index = match self.profiles.iter().position(|profile| {
            matches!(&profile.config, ConnectionConfig::DuckDb { path, .. } if path == DUCKDB_IN_MEMORY)
        }) {
            Some(index) => index,
            None if self.split.is_some() && self.pane_switch_blocked(cx) => {
                refused.push(blocked());
                return refused;
            }
            // Activation saves under the dashboard ownership check.
            None => self.append_profile(
                crate::i18n::t("sidebar.files").to_string(),
                ConnectionConfig::duckdb(DUCKDB_IN_MEMORY.to_string(), 0),
                None,
                starting_mode(None),
                Origin::Form,
                window,
                cx,
            ),
        };
        // Show the tabs even behind a connection form, but never resume an
        // unrelated batch parked on this profile just to read a file.
        let saved = self.activate_connection(index, false, cx);
        if self.active != Some(index) {
            refused.push(blocked());
            return refused;
        }
        if !saved {
            // The caller replaces the switch notice with the batch's
            // refusals. Keep the save error alongside any rejected paths.
            if let Some(error) = self.profile().and_then(|p| p.session.notice.clone()) {
                refused.push(error);
            }
            return refused;
        }
        let Some(profile_id) = self.profile().map(|profile| profile.id.clone()) else {
            return refused;
        };

        for (path, sql) in statements {
            let Some(id) = self.new_query_holding(sql.clone(), window, cx) else {
                return refused;
            };
            if let Some(tab) = self.profile_mut().and_then(|p| p.session.query_tab_mut(id)) {
                let editor = tab.editor.entity_id();
                if let Some(picked) = PickedFile::resolve(path) {
                    self.record_data_file(editor, picked, cx);
                } else {
                    tab.source = DataSource::Unavailable(path.clone(), None);
                }
            }
            self.runs_on_connect.push((profile_id.clone(), id, sql));
        }
        // Otherwise its connect is on its way, and lands in `run_waiting_files`.
        if self
            .profile()
            .is_some_and(|profile| profile.connection().is_some())
        {
            self.run_waiting_files(&profile_id, cx);
        }
        refused
    }

    // Query IDs can repeat across profiles and a prompt can outlive a tab.
    // The editor entity belongs to just this opening of the tab.
    fn data_tab(&mut self, editor: gpui::EntityId) -> Option<&mut QueryTab> {
        self.profiles
            .iter_mut()
            .filter(|p| p.config.lives_with_its_connection())
            .flat_map(|p| &mut p.session.queries)
            .find(|tab| tab.editor.entity_id() == editor)
    }

    /// The picker, a drop and a confirmed reconnect all enter here. The
    /// editor and any restored results are independent of this association.
    fn record_data_file(
        &mut self,
        editor: gpui::EntityId,
        picked: PickedFile,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.data_tab(editor) else {
            return;
        };
        if !matches!(tab.source, DataSource::None) && !tab.can_reconnect() {
            return;
        }
        let path = picked.path().to_owned();
        tab.source = DataSource::Checking(path.clone(), None);
        tab.file_shared = false;
        let checked = spawn_blocking(cx.background_executor(), move || picked.prepare());
        cx.spawn(async move |workspace, cx| {
            let file = checked.await;
            _ = workspace.update(cx, |w, cx| {
                let Some(tab) = w.data_tab(editor) else {
                    return;
                };
                if !matches!(&tab.source, DataSource::Checking(p, None) if *p == path) {
                    return;
                }
                match file {
                    Some(file) => tab.source = DataSource::Ready(file),
                    None => {
                        tab.source = DataSource::Unavailable(path, None);
                        w.note(
                            crate::i18n::t("files.could_not_verify_the_data_file_reconnect").into(),
                            cx,
                        );
                    }
                }
                w.remember_profiles_soon(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Verify saved identities on a worker, without replaying editor SQL.
    /// An editor is an opening of a tab. Its numeric id can be reused.
    /// Look again for shared files that were missing: a drive plugged in while
    /// the user was away needs no restart. Says nothing if they still are.
    pub(super) fn look_for_missing_shared_files(&mut self, cx: &mut Context<Self>) {
        for index in 0..self.profiles.len() {
            if self.profiles[index].absent_files().next().is_some() {
                self.find_data_files(index, true, cx);
            }
        }
    }

    pub(super) fn restore_data_files(&mut self, index: usize, cx: &mut Context<Self>) {
        self.find_data_files(index, false, cx);
    }

    fn find_data_files(&mut self, index: usize, again: bool, cx: &mut Context<Self>) {
        let profile = &self.profiles[index];
        if !profile.config.lives_with_its_connection() {
            return;
        }
        let id = profile.id.clone();
        let mut candidates = Vec::new();
        for tab in &profile.session.queries {
            if let DataSource::Checking(path, Some(stamp)) = &tab.source {
                candidates.push((
                    Some(tab.editor.entity_id()),
                    store::FileGrant {
                        path: path.clone(),
                        stamp: stamp.clone(),
                        tab: Some(tab.id),
                    },
                ));
            }
        }
        candidates.extend(
            profile
                .file_grants
                .iter()
                .filter(|grant| grant.tab.is_none())
                .filter(|grant| !profile.agent_files().any(|file| file.path() == grant.path))
                .cloned()
                .map(|g| (None, g)),
        );
        if candidates.is_empty() || self.sole_profile(&id).is_none() {
            return;
        }
        let owner = profile.session.explorer_filter.clone();
        let restore = spawn_blocking(cx.background_executor(), move || {
            candidates
                .into_iter()
                .map(|(editor, grant)| {
                    let file = crate::db::data_file::DataFile::restore(&grant.path, &grant.stamp);
                    (editor, grant, file)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |workspace, cx| {
            let results = restore.await;
            _ = workspace.update(cx, |w, cx| {
                let verified=if let Ok(choices)=w.read_saved_choices(){
                    w.apply_visibility_changes(choices.hidden,cx);
                    true
                } else {false};
                let Some(profile) = w.profiles.iter_mut().find(|p| p.id == id &&
                    p.session.explorer_filter == owner && p.config.lives_with_its_connection()) else { return };
                let mut failed = false;
                let mut changed = false;
                for (editor, grant, file) in results {
                    let shared = verified && profile.agent_visible && profile.file_grants.contains(&grant);
                    if let Some(editor) = editor {
                        let Some(tab) = profile.session.queries.iter_mut().find(|t| t.editor.entity_id() == editor) else { continue };
                        if !matches!(&tab.source, DataSource::Checking(path, Some(stamp)) if *path == grant.path && *stamp == grant.stamp) {
                            continue;
                        }
                        tab.file_shared = shared && file.is_some();
                        changed |= tab.file_shared;
                        tab.source = match file {
                            Some(file) => DataSource::Ready(file),
                            None => {
                                failed = true;
                                DataSource::Unavailable(grant.path.clone(), Some(grant.stamp.clone()))
                            }
                        };
                    } else if shared && !profile.attached_files.iter().any(|f| f.path() == grant.path) {
                        if let Some(file) = file {
                            profile.attached_files.push(file);
                            changed = true;
                        } else {
                            failed = true;
                        }
                    }
                }
                if changed {
                    w.reject_calls_for(&id, cx);
                }
                if failed && !again {
                    w.note(crate::i18n::t("files.some_shared_files_are_missing_they_come").into(), cx);
                }
                cx.notify();
            });
        }).detach();
    }

    /// Review only paths saved on this opening of the Files connection.
    /// Capture the file metadata before asking, just like a single reconnect.
    pub(crate) fn reconnect_data_files(
        &mut self,
        owner: gpui::EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.iter().find(|p| {
            p.session.explorer_filter.entity_id() == owner && p.config.lives_with_its_connection()
        }) else {
            return;
        };
        let candidates = profile
            .reconnectable_files()
            .map(|(tab, path)| (tab.editor.entity_id(), tab.id + 1, path.to_owned()))
            .collect::<Vec<_>>();
        let resolved = spawn_blocking(cx.background_executor(), move || {
            candidates
                .into_iter()
                .map(|(editor, number, path)| {
                    // Leave redirected paths for an explicit individual selection.
                    let file = PickedFile::resolve(&path).filter(|f| f.path() == path);
                    (editor, number, path, file)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let files = resolved.await;
            _ = workspace.update_in(cx, |w, window, cx| {
                let mut ready = Vec::new();
                let mut paths = Vec::new();
                let mut skipped = 0;
                for (editor, number, path, file) in files {
                    if !w.data_tab(editor).is_some_and(|tab| {
                        tab.can_reconnect() && tab.data_file_hint() == Some(path.as_path())
                    }) {
                        continue;
                    }
                    if let Some(file) = file {
                        paths.push(crate::i18n::tf(
                            "files.query",
                            &[
                                ("number", &number),
                                (
                                    "crate_ui_display_path_path",
                                    &(crate::ui::display_path(&path)),
                                ),
                            ],
                        ));
                        ready.push((editor, file));
                    } else {
                        skipped += 1;
                    }
                }
                if ready.is_empty() {
                    if skipped > 0 {
                        w.ask(
                            crate::i18n::t("files.no_saved_files_are_available_use_reconnect"),
                            &[PromptButton::new("OK")],
                            window,
                            cx,
                            |_, _, _, _| {},
                        );
                    }
                    return;
                }
                let mut message = crate::i18n::tf(
                    "files.reconnect_dbdelve_will_reconnect_them_on_future",
                    &[
                        (
                            "value1",
                            &(if ready.len() == 1 {
                                crate::i18n::t("files.this_file").to_string()
                            } else {
                                crate::i18n::tf("files.files", &[("ready_len", &(ready.len()))])
                            }),
                        ),
                        ("paths_join_n", &(paths.join("\n"))),
                    ],
                );
                if skipped > 0 {
                    message.push_str(&crate::i18n::tf(
                        "files.skipped_unavailable_use_reconnect_file_to_choose",
                        &[("skipped", &skipped)],
                    ));
                }
                w.ask(
                    &message,
                    &[
                        PromptButton::new(crate::i18n::t("palette.reconnect")),
                        PromptButton::cancel(crate::i18n::t("menu.cancel")),
                    ],
                    window,
                    cx,
                    move |w, answer, _, cx| {
                        if answer != 0 {
                            return;
                        }
                        for (editor, file) in ready {
                            if w.data_tab(editor).is_some_and(|tab| {
                                tab.can_reconnect() && tab.data_file_hint() == Some(file.path())
                            }) {
                                w.record_data_file(editor, file, cx);
                            }
                        }
                    },
                );
            });
        })
        .detach();
    }

    pub(crate) fn reconnect_data_file(
        &mut self,
        editor: gpui::EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.data_tab(editor).filter(|tab| tab.can_reconnect()) else {
            return;
        };
        if let Some(path) = tab.data_file_hint().map(Path::to_owned) {
            self.review_data_file(editor, path, window, cx);
        } else {
            self.pick_replacement(editor, window, cx);
        }
    }

    fn pick_replacement(
        &mut self,
        editor: gpui::EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::i18n::t("files.choose_file").into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = picked.await;
            _ = workspace.update_in(cx, |w, window, cx| match result {
                Ok(Ok(Some(paths))) => {
                    if let [path] = paths.as_slice() {
                        w.review_data_file(editor, path.clone(), window, cx);
                    }
                }
                Ok(Err(error)) => w.note(error.to_string(), cx),
                _ => {}
            });
        })
        .detach();
    }

    fn review_data_file(
        &mut self,
        editor: gpui::EntityId,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let resolved = spawn_blocking(cx.background_executor(), move || {
            let picked = PickedFile::resolve(&path);
            (path, picked)
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let (path, picked) = resolved.await;
            _ = workspace.update_in(cx, |w, window, cx| {
                let Some(tab) = w.data_tab(editor).filter(|tab| tab.can_reconnect()) else {
                    return;
                };
                let target = picked.as_ref().map_or(path.as_path(), PickedFile::path);
                let display = crate::ui::visible(&target.display().to_string()).display;
                let message = if picked.is_some() {
                    crate::i18n::tf(
                        "files.reconnect_this_file_to_query_sql_and",
                        &[("tab_id_1", &(tab.id + 1)), ("display", &display)],
                    )
                } else {
                    crate::i18n::tf(
                        "files.this_file_is_missing_unreadable_or_unsupported",
                        &[("display", &display), ("tab_id_1", &(tab.id + 1))],
                    )
                };
                let mut buttons = Vec::new();
                if picked.is_some() {
                    buttons.push(PromptButton::new(crate::i18n::t("palette.reconnect")));
                }
                buttons.push(PromptButton::new(crate::i18n::t("files.choose_file_2")));
                buttons.push(PromptButton::cancel(crate::i18n::t("menu.cancel")));
                w.ask(
                    &message,
                    &buttons,
                    window,
                    cx,
                    move |w, answer, window, cx| {
                        if !w.data_tab(editor).is_some_and(|tab| tab.can_reconnect()) {
                            return;
                        }
                        match (answer, picked) {
                            (0, Some(file)) => w.record_data_file(editor, file, cx),
                            (0, None) | (1, Some(_)) => w.pick_replacement(editor, window, cx),
                            _ => {}
                        }
                    },
                );
            });
        })
        .detach();
    }

    /// A new query tab in front holding `text`, by its id, or `None` when none
    /// could be made. Checked by id because a `new_query` that refuses leaves
    /// the user's own tab in front, and `text` would land over their buffer.
    fn new_query_holding(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let id = self.profile()?.session.next_query_id;
        self.new_query(&NewQuery, window, cx);
        let editor = self
            .profile()?
            .session
            .active_query_tab()
            .filter(|tab| tab.id == id)?
            .editor
            .clone();
        editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        Some(id)
    }

    /// Run what [`Workspace::open_data_files`] left waiting for `profile`,
    /// once its connect has landed: if it connected and is still in front.
    /// Otherwise it is dropped, its statement still in its tab, a Run away --
    /// a later connect must not run it over whatever the tab holds by then.
    pub(crate) fn run_waiting_files(&mut self, profile: &str, cx: &mut Context<Self>) {
        let waiting = waiting_for(&mut self.runs_on_connect, profile);
        if !self
            .profile()
            .is_some_and(|front| front.id == profile && front.connection().is_some())
        {
            return;
        }
        for (tab, sql) in waiting {
            self.execute_sql(sql, Tab::Query(tab), cx);
        }
    }
}

/// `profile`'s waiting runs, taken out of `waiting`: tab and statement.
fn waiting_for(waiting: &mut Vec<(String, u64, String)>, profile: &str) -> Vec<(u64, String)> {
    let (taken, kept) = std::mem::take(waiting)
        .into_iter()
        .partition::<Vec<_>, _>(|(id, ..)| id == profile);
    *waiting = kept;
    taken.into_iter().map(|(_, tab, sql)| (tab, sql)).collect()
}

fn is_sql_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("sql"))
}

/// A SQL file's text, refused when it is not a `.sql` file or is not there.
fn read_sql_file(path: &Path) -> Result<SqlText, String> {
    let name = file_name(path);
    if !is_sql_file(path) {
        return Err(crate::i18n::tf(
            "files.is_not_a_sql_file",
            &[("name", &name)],
        ));
    }
    sql_file::read(path)?
        .ok_or_else(|| crate::i18n::tf("files.is_not_there_any_more", &[("name", &name)]))
}

/// The statement that reads a file, by its extension, or `None` for a file
/// this does not know how to read.
fn reading(path: &Path) -> Option<String> {
    let function = reader(path)?;
    let path = path.to_str()?;
    let path = match function {
        "read_xlsx" => path.to_owned(),
        _ => unglobbed(path),
    };
    let path = Engine::DuckDb.quote_literal(&path);
    Some(format!("SELECT * FROM {function}({path});"))
}

/// `path` as a pattern DuckDB's file readers match to itself alone. They read
/// every path as a glob, so `br[a].csv` would read `bra.csv` and `what?.csv`
/// every file it could stand for; a character class holding one character
/// matches only that character, and is the only escape the glob has.
fn unglobbed(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        match character {
            '*' | '?' | '[' => {
                escaped.push('[');
                escaped.push(character);
                escaped.push(']');
            }
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_read_by_the_function_its_extension_names() {
        assert_eq!(
            reading(Path::new("/data/o'hara.CSV")).as_deref(),
            Some("SELECT * FROM read_csv('/data/o''hara.CSV');")
        );
        assert_eq!(
            reading(Path::new("/data/facturas.xlsx")).as_deref(),
            Some("SELECT * FROM read_xlsx('/data/facturas.xlsx');")
        );
        assert_eq!(reading(Path::new("/data/notes.md")), None);
        assert_eq!(reader(Path::new("data.csv.gz")), Some("read_csv"));
        assert_eq!(reader(Path::new("events.JSONL.zst")), Some("read_json"));
        assert_eq!(reader(Path::new("backup.gz")), None);
        assert_eq!(reader(Path::new("sheet.xlsx.gz")), None);
        assert_eq!(reading(Path::new("/data/no-extension")), None);
    }

    #[test]
    fn desktop_associations_have_a_reader_on_every_platform() {
        let mac = include_str!("../../assets/macos/document-types.plist");
        let windows = include_str!("../../assets/windows/dbdelve.iss");
        let linux = include_str!("../../assets/linux/dbdelve.desktop");
        let mime_types = include_str!("../../assets/linux/dbdelve.xml");
        assert!(mime_types.contains(r#"<glob pattern="*.tab"/>"#));
        assert!(mac.contains("<string>tab</string>"));
        let advertised = mac.split_once("UTImportedTypeDeclarations").unwrap().0;
        // The generic text types also match source code and SQL scripts.
        assert!(!advertised.contains("public.plain-text"));
        assert!(!linux.contains("text/plain;"));
        assert!(windows.contains(r"\.txt\OpenWithProgids"));
        assert_eq!(reader(Path::new("file.txt")), Some("read_csv"));
        for (extensions, uti, mime) in [
            ("csv", "public.comma-separated-values-text", "text/csv"),
            (
                "tsv",
                "public.tab-separated-values-text",
                "text/tab-separated-values",
            ),
            (
                "tab",
                "com.shayanabbas.dbdelve.tab-separated-values",
                "text/tab-separated-values",
            ),
            (
                "parquet parq pq",
                "org.apache.parquet",
                "application/vnd.apache.parquet",
            ),
            ("json", "public.json", "application/json"),
            (
                "jsonl ndjson geojsonl",
                "org.ndjson.ndjson",
                "application/x-ndjson",
            ),
            ("geojson", "org.geojson.geojson", "application/geo+json"),
            ("xls", "com.microsoft.excel.xls", "application/vnd.ms-excel"),
            (
                "xlsx",
                "org.openxmlformats.spreadsheetml.sheet",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            (
                "xlsm",
                "com.microsoft.excel.xlsm",
                "application/vnd.ms-excel.sheet.macroEnabled.12",
            ),
            (
                "xlsb",
                "com.microsoft.excel.xlsb",
                "application/vnd.ms-excel.sheet.binary.macroEnabled.12",
            ),
            (
                "ods",
                "org.oasis-open.opendocument.spreadsheet",
                "application/vnd.oasis.opendocument.spreadsheet",
            ),
        ] {
            assert!(
                advertised.contains(&format!("<string>{uti}</string>")),
                "{uti}"
            );
            assert!(linux.contains(&format!("{mime};")), "{mime}");
            for ext in extensions.split_whitespace() {
                assert!(reader(Path::new(&format!("file.{ext}"))).is_some(), "{ext}");
                assert!(
                    windows.contains(&format!(r"\.{ext}\OpenWithProgids")),
                    "{ext}"
                );
            }
        }
    }

    #[test]
    fn only_a_sql_file_opens_and_it_opens_as_written_without_its_byte_order_mark() {
        assert!(is_sql_file(Path::new("/dumps/schema.SQL")));
        assert!(!is_sql_file(Path::new("/dumps/rows.csv")));
        assert_eq!(
            read_sql_file(Path::new("/data/people.csv")),
            Err("people.csv is not a .sql file.".to_string())
        );
        assert_eq!(
            sql_file::decoded(b"\xef\xbb\xbfSELECT 1; -- \xc3\xa9t\xc3\xa9\r\n".to_vec()),
            Some(("SELECT 1; -- \u{e9}t\u{e9}\r\n".to_string(), true))
        );
    }

    #[test]
    fn a_connect_landing_settles_its_own_profiles_waiting_runs_and_no_others() {
        let mut waiting = vec![
            ("files".to_string(), 1, "a".to_string()),
            ("other".to_string(), 2, "b".to_string()),
            ("files".to_string(), 3, "c".to_string()),
        ];
        assert_eq!(
            waiting_for(&mut waiting, "files"),
            [(1, "a".to_string()), (3, "c".to_string())]
        );
        assert_eq!(waiting, [("other".to_string(), 2, "b".to_string())]);
        assert_eq!(waiting_for(&mut waiting, "files"), []);
    }

    #[test]
    fn a_file_whose_name_reads_as_a_pattern_is_read_alone() {
        use crate::db::{CancelToken, Connection, Fetch};
        let dir = std::env::temp_dir().join(format!("dbdelve-files-glob-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = vec![
            ("br[a].csv", "bra.csv"),
            ("report [2024].csv", "report 2.csv"),
        ];
        // Windows refuses `?` and `*` in a file's name.
        if cfg!(unix) {
            files.extend([("what?.csv", "what!.csv"), ("star*.csv", "star2.csv")]);
        }
        for (n, (named, near)) in files.iter().enumerate() {
            std::fs::write(dir.join(named), format!("n\n{n}\n")).unwrap();
            std::fs::write(dir.join(near), "n\n-1\n").unwrap();
        }
        let connection =
            Connection::open(ConnectionConfig::duckdb(DUCKDB_IN_MEMORY.to_string(), 0)).unwrap();
        for (n, (named, _)) in files.iter().enumerate() {
            let sql = reading(&dir.join(named)).unwrap();
            let result = connection
                .query(&sql, &CancelToken::default(), Fetch::default())
                .unwrap();
            let read: Vec<Option<&str>> = result.rows.iter().map(|row| row.get(0)).collect();
            assert_eq!(read, [Some(n.to_string().as_str())], "{sql}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
