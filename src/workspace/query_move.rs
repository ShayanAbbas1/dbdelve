//! Moving the saved queries out of the support directory into a folder the
//! user picks, and the notice that offers it.
//!
//! The picker is the only way in, so macOS asks for access to the one folder
//! picked and never to Documents at launch.

use std::path::{Path, PathBuf};

use gpui::PathPromptOptions;

use super::*;

use crate::sql_file::{self, Move};

/// The line under the titlebar about the saved queries' move.
pub(crate) enum QueriesNotice {
    /// The offer, drawn while any connection has a saved query left.
    Offer,
    Report {
        moved: usize,
        skipped: usize,
        failed: usize,
        folder: PathBuf,
    },
}

impl Workspace {
    fn saved_query_count(&self) -> usize {
        self.profiles
            .iter()
            .map(|profile| profile.session.saved_queries.len())
            .sum()
    }

    /// Whether any connection still has saved queries in the support
    /// directory, which is all the palette's command waits on.
    pub(crate) fn has_saved_queries(&self) -> bool {
        self.saved_query_count() > 0
    }

    /// The offer, on a launch with saved queries left, until it is turned
    /// down or taken.
    pub(crate) fn offer_to_move_queries(&mut self) {
        if !self.settings.queries_move_dismissed && self.has_saved_queries() {
            self.queries_notice = Some(QueriesNotice::Offer);
        }
    }

    /// Move to Folder…: the folder picker, then the move.
    pub(crate) fn pick_queries_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(crate::i18n::t("query_move.move_here").into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let picked = picked.await;
            _ = workspace.update_in(cx, |workspace, window, cx| match picked {
                Ok(Ok(Some(paths))) => {
                    if let Some(folder) = paths.first() {
                        workspace.move_saved_queries(folder, cx);
                        // The report has no Move button, which may hold focus.
                        workspace.focus.focus(window, cx);
                        workspace.refocus_front();
                    }
                }
                Ok(Err(error)) => workspace.note(error.to_string(), cx),
                Ok(Ok(None)) | Err(_) => {}
            });
        })
        .detach();
    }

    /// Every connection's saved queries to `<folder>/<connection>/<name>.sql`,
    /// each connection in a folder of its own even where two names would
    /// meet. A name taken there is skipped and its query left where it was.
    /// A tab on a moved file follows it, on whichever connection holds it,
    /// with any unsaved text still unsaved and its scratch file where it was.
    /// A profile this build cannot read is not a connection here, so its
    /// queries stay.
    ///
    /// ponytail: copied on the window's thread, as Save writes, so a slow
    /// folder holds the window until the copies land; that is also what keeps
    /// a Save to a query's old file from landing between its copy and its
    /// removal. The blocking pool is the upgrade, with Save held off the
    /// files in flight.
    pub(crate) fn move_saved_queries(&mut self, folder: &Path, cx: &mut Context<Self>) {
        let folder = sql_file::canonical(folder);
        let names: Vec<&str> = self
            .profiles
            .iter()
            .map(|profile| profile.name.as_str())
            .collect();
        let subfolders = store::connection_folders(&names);
        let (mut moved, mut skipped, mut failed) = (0, 0, 0);
        let mut copied = Vec::new();
        let mut owners = Vec::new();
        for (index, subfolder) in subfolders.into_iter().enumerate() {
            let queries = self.profiles[index].session.saved_queries.clone();
            if queries.is_empty() {
                continue;
            }
            owners.push(self.profiles[index].id.clone());
            let directory = folder.join(subfolder);
            if let Err(error) = sql_file::create_dirs(&directory) {
                tracing::debug!(%error, "a connection's folder for its queries was not made");
                failed += queries.len();
                continue;
            }
            for name in queries {
                // The entry itself, not where it leads: a query that is a link
                // moves as the text it reads, and the file it pointed at stays.
                let from = self.profiles[index]
                    .session
                    .query_directory
                    .join(format!("{name}.sql"));
                let to = directory.join(format!("{name}.sql"));
                // A tab stays bound to a file deleted on disk, and the copy
                // would give the query's own tab that path too.
                if self.tab_on_file(&sql_file::canonical(&to)).is_some() {
                    skipped += 1;
                    continue;
                }
                let fresh = self.seen_as_it_is(&from);
                match sql_file::copy_new(&from, &to) {
                    Move::Done => copied.push((index, name, from, to, fresh)),
                    Move::Taken => skipped += 1,
                    Move::Failed(error) => {
                        tracing::debug!(%error, "a saved query was not copied");
                        failed += 1;
                    }
                }
            }
        }
        // Only once every copy is on disk does any original go: a query that
        // is a link to another reads nothing once that one has gone.
        let mut holders = Vec::new();
        for (index, name, from, to, fresh) in copied {
            if let Err(error) = sql_file::remove_moved(&from, &to) {
                tracing::debug!(%error, "a saved query was not moved");
                failed += 1;
                continue;
            }
            moved += 1;
            let to = sql_file::canonical(&to);
            holders.extend(self.repoint_file_tab(&from, &to, fresh));
            for profile in &mut self.profiles {
                if let Some(held) = profile.recent_files.iter_mut().find(|held| **held == from) {
                    *held = to.clone();
                    if let Some(added) = profile.recent_added.iter_mut().find(|held| **held == from)
                    {
                        *added = to.clone();
                    }
                    profile.recent_files_changed();
                    holders.push(profile.id.clone());
                }
            }
            let profile = &mut self.profiles[index];
            profile.shortcuts.forget_query(&name);
            crate::session::remember_recent(
                &mut profile.recent_files,
                &mut profile.recent_added,
                to,
            );
            profile.recent_files_changed();
        }
        for id in &owners {
            self.reload_queries_of(id, cx);
        }
        // A connection none of whose queries moved lists a moved file where a
        // tab or its recent files followed one there.
        holders.retain(|holder| !owners.contains(holder));
        holders.sort();
        holders.dedup();
        for id in holders {
            self.refresh_query_library(&id, cx);
        }
        self.settings.queries_move_dismissed = true;
        self.queries_notice = Some(QueriesNotice::Report {
            moved,
            skipped,
            failed,
            folder,
        });
        self.remember_profiles(cx);
        cx.notify();
    }

    /// Whether the tab on `path`, if any, last read or wrote the file as it
    /// is now. Only then does it take the copy's stamp: one that had missed
    /// a change keeps missing it, so the next look still settles it.
    fn seen_as_it_is(&self, path: &Path) -> bool {
        let Some((index, id)) = self.tab_on_file(path) else {
            return false;
        };
        let stamp = self.profiles[index]
            .session
            .query_tab(id)
            .and_then(|tab| tab.file.as_ref()?.stamp);
        stamp.is_some() && stamp == sql_file::stamp(path).ok().flatten()
    }

    /// The tab bound to `from`, on whichever connection, bound to `to`
    /// instead where its chip stands. The connection holding it, if any.
    fn repoint_file_tab(&mut self, from: &Path, to: &Path, fresh: bool) -> Option<String> {
        let (index, id) = self.tab_on_file(from)?;
        let session = &mut self.profiles[index].session;
        session.rekey(
            &TabKey::File(from.to_path_buf()),
            TabKey::File(to.to_path_buf()),
        );
        if let Some(file) = session.query_tab_mut(id).and_then(|tab| tab.file.as_mut()) {
            file.path = to.to_path_buf();
            if fresh {
                file.stamp = sql_file::stamp(to).ok().flatten();
            }
        }
        Some(self.profiles[index].id.clone())
    }

    /// Not Now, or Dismiss on the report. The offer is not made again;
    /// the palette's command stays while there are queries to move.
    fn dismiss_queries_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.queries_notice = None;
        if !self.settings.queries_move_dismissed {
            self.settings.queries_move_dismissed = true;
            self.remember_profiles(cx);
        }
        // A button tabbed to holds focus as the notice unmounts.
        self.focus.focus(window, cx);
        self.refocus_front();
        cx.notify();
    }

    pub(crate) fn render_queries_notice(
        &self,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let (line, reveal) = match self.queries_notice.as_ref()? {
            QueriesNotice::Offer => {
                let line = match self.saved_query_count() {
                    0 => return None,
                    1 => crate::i18n::t("query_move.your_saved_query_is_now_a_file").to_string(),
                    count => crate::i18n::tf(
                        "query_move.your_saved_queries_are_now_files",
                        &[("count", &count)],
                    ),
                };
                let queries = store::dbdelve_directory().ok()?.join("queries");
                (line, queries)
            }
            QueriesNotice::Report {
                moved,
                skipped,
                failed,
                folder,
            } => (
                crate::i18n::tf(
                    "query_move.moved_skipped_failed",
                    &[
                        ("moved", &moved),
                        ("skipped", &skipped),
                        ("failed", &failed),
                    ],
                ),
                folder.clone(),
            ),
        };
        let offer = matches!(self.queries_notice, Some(QueriesNotice::Offer));
        let quiet = |id: &'static str, label: &'static str| {
            ui::button(id, label, Tone::Quiet, Control::Compact, t)
                .debug_selector(move || id.to_string())
        };
        let dismiss = if offer {
            crate::i18n::t("query_move.not_now")
        } else {
            crate::i18n::t("cleanup.dismiss")
        };
        Some(
            div()
                .flex_shrink_0()
                .w_full()
                .px(px(layout::SPACE_MD))
                .py(px(layout::SPACE_SM))
                // The accent, not the chrome the cleanup notice wears: in
                // chrome this line went unseen.
                .bg(t.accent.alpha(layout::ACCENT_WASH))
                .border_b_1()
                .border_color(t.accent.alpha(layout::ACCENT_EDGE))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .child(
                    icon(icon::SAVED_QUERY)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.accent),
                )
                .child(
                    div()
                        .debug_selector(|| "queries-notice".into())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text)
                        .child(line),
                )
                .when(offer, |row| {
                    row.child(
                        ui::accent_button(
                            "queries-notice-move",
                            crate::i18n::t("query_move.move_to_folder"),
                            true,
                            Control::Compact,
                            t,
                            cx,
                        )
                        .debug_selector(|| "queries-notice-move".into())
                        .on_click(cx.listener(
                            |workspace, _, window, cx| workspace.pick_queries_folder(window, cx),
                        )),
                    )
                })
                .child(
                    quiet("queries-notice-reveal", crate::i18n::t("query_move.reveal"))
                        .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                )
                .child(
                    quiet("queries-notice-dismiss", dismiss).on_click(cx.listener(
                        |workspace, _, window, cx| workspace.dismiss_queries_notice(window, cx),
                    )),
                ),
        )
    }
}
