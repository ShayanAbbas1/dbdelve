//! Close decisions apply to one revision, never to work arriving while the
//! user is reviewing another tab. Discard takes effect only on departure.
use super::*;
use std::sync::Weak;

pub(super) struct Checkpoint {
    name: String,
    source: String,
    row_limit: Option<usize>,
    datasets: Vec<Weak<db::QueryResult>>,
}

impl Studio {
    pub(super) fn checkpoint(&mut self) {
        self.saved = self.canvas.as_ref().map(|c| Checkpoint {
            name: c.board.name.clone(),
            source: c.board.source.clone(),
            row_limit: c.board.row_limit,
            datasets: c.board.datasets().map(Arc::downgrade).collect(),
        });
    }

    /// The name this dashboard was saved under, which a restart reopens it
    /// by. Not the title, which an unsaved edit or a filter can change.
    pub(crate) fn saved_name(&self) -> Option<&str> {
        self.saved
            .as_ref()
            .map(|saved| saved.name.as_str())
            .or(self.reopen.as_ref().map(|reopen| reopen.name.as_str()))
    }

    pub(super) fn draft(&self, cx: &App) -> bool {
        self.editor
            .as_ref()
            .zip(self.canvas.as_ref())
            .is_some_and(|(editor, c)| editor.read(cx).value().as_ref() != c.board.source.as_str())
    }

    pub(crate) fn unsaved(&self, cx: &App) -> bool {
        let Some(canvas) = &self.canvas else {
            return false;
        };
        let Some(saved) = &self.saved else {
            return true;
        };
        // Filters are view state. Undo back to the same source and same
        // snapshots is clean. A refresh changes the rows even with no edit.
        saved.source != canvas.board.source
            || saved.row_limit != canvas.board.row_limit
            || self.draft(cx)
            || !saved
                .datasets
                .iter()
                .map(Weak::as_ptr)
                .eq(canvas.board.datasets().map(Arc::as_ptr))
    }

    fn save_copy(
        &self,
        mut library: Library,
        cx: &Context<Workspace>,
    ) -> Result<gpui::Task<Result<Board, String>>, String> {
        if self.pending.is_some() || self.edits.pending() || self.storage.is_some() {
            return Err("Wait for the update to finish.".into());
        }
        let mut board = self.board_to_save(false)?;
        let original = board.name.clone();
        let mut n = 2;
        while library.entries().any(|b| b.name == board.name) {
            let suffix = format!(" ({n})");
            let base = original
                .chars()
                .take(100 - suffix.len())
                .collect::<String>();
            board.name = format!("{}{suffix}", base.trim_end());
            n += 1;
        }
        Ok(spawn_blocking(cx.background_executor(), move || {
            library.save(board.clone())?;
            Ok(board)
        }))
    }
}

#[derive(Clone, PartialEq)]
pub(in crate::workspace) enum Exit {
    Tabs(String, Vec<Tab>),
    Editor,
    Disconnect(String),
    Retarget(String),
    Remove(String),
    Quit,
}

pub(in crate::workspace) struct Leave {
    exit: Exit,
    approved: HashSet<u64>,
    pub(in crate::workspace) revision: u64,
    pub(in crate::workspace) message: String,
    pub(in crate::workspace) save: bool,
    resuming: bool,
    pub(in crate::workspace) saving: bool,
}

impl Workspace {
    pub(in crate::workspace) fn hold_tab_boards(
        &mut self,
        tabs: &[Tab],
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        self.hold_boards(Exit::Tabs(profile.id.clone(), tabs.to_vec()), cx)
    }

    fn next_board(&self, leave: &Leave, cx: &App) -> Option<(usize, usize)> {
        for (p, profile) in self.profiles.iter().enumerate() {
            for (i, tab) in profile.session.objects.iter().enumerate() {
                let ObjectBody::Board(s) = &tab.body else {
                    continue;
                };
                let Some(c) = &s.canvas else {
                    continue;
                };
                let included = match &leave.exit {
                    Exit::Quit => true,
                    Exit::Disconnect(id) | Exit::Retarget(id) | Exit::Remove(id) => {
                        *id == profile.id
                    }
                    Exit::Tabs(id, tabs) => {
                        *id == profile.id && tabs.contains(&Tab::Object(tab.id))
                    }
                    Exit::Editor => {
                        self.active == Some(p)
                            && profile.session.active == Tab::Object(tab.id)
                            && s.draft(cx)
                    }
                };
                if included
                    && ((s.page == Page::Save && s.storage.is_some())
                        || (!leave.approved.contains(&c.revision) && s.unsaved(cx)))
                {
                    return Some((p, i));
                }
            }
        }
        None
    }

    pub(in crate::workspace) fn hold_boards(&mut self, exit: Exit, cx: &mut Context<Self>) -> bool {
        if let Some(leave) = &self.board_leave {
            return !leave.resuming || leave.exit != exit;
        }
        self.review_next(
            Leave {
                exit,
                approved: HashSet::new(),
                revision: 0,
                message: String::new(),
                save: false,
                resuming: false,
                saving: false,
            },
            cx,
        )
    }

    fn review_next(&mut self, mut leave: Leave, cx: &mut Context<Self>) -> bool {
        let Some((p, i)) = self.next_board(&leave, cx) else {
            return false;
        };
        let profile = &self.profiles[p];
        let ObjectBody::Board(studio) = &profile.session.objects[i].body else {
            unreachable!()
        };
        if studio.page == Page::Save && studio.storage.is_some() {
            self.note(
                "A dashboard is still saving. Wait for it to finish before closing.".into(),
                cx,
            );
            return true;
        }
        let canvas = studio.canvas.as_ref().unwrap();
        leave.revision = canvas.revision;
        leave.save = !studio.draft(cx) && !matches!(leave.exit, Exit::Remove(_));
        let action = if matches!(leave.exit, Exit::Remove(_)) {
            "Removing this connection deletes its saved dashboards too. Cancel to keep your work."
                .to_string()
        } else if !leave.save {
            if leave.exit == Exit::Editor {
                "Discard the edits in the source editor?".to_string()
            } else {
                "Closing discards this dashboard’s unsaved changes, including edits in the source editor. Cancel and apply your edits to save them.".to_string()
            }
        } else {
            format!(
                "Save the layout and {} locally, including filtered-out rows. The refresh query isn’t saved. Existing saves are kept.",
                dataset_summary(&canvas.board)
            )
        };
        leave.message = format!("“{}” on {}\n\n{action}", studio.title(), profile.name);
        self.dialog_choice.set(if leave.save { 2 } else { 1 });
        self.board_leave = Some(leave);
        cx.notify();
        true
    }

    pub(in crate::workspace) fn cancel_board_leave(&mut self, cx: &mut Context<Self>) {
        if self.board_leave.as_ref().is_some_and(|l| l.saving) {
            return;
        }
        if self
            .board_leave
            .take()
            .is_some_and(|l| l.exit == Exit::Quit)
        {
            self.cancel_quit(cx);
        }
        cx.notify();
    }

    pub(in crate::workspace) fn answer_board_leave(
        &mut self,
        choice: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.board_leave.as_ref().is_some_and(|leave| leave.saving) {
            return;
        }
        if choice >= 2 {
            self.cancel_board_leave(cx);
            return;
        }
        let Some(mut leave) = self.board_leave.take() else {
            return;
        };
        cx.notify();
        if let Some((p, i)) = self.next_board(&leave, cx) {
            let profile = &mut self.profiles[p];
            let ObjectBody::Board(s) = &profile.session.objects[i].body else {
                return;
            };
            if s.canvas.as_ref().unwrap().revision != leave.revision
                || (choice == 0 && (!leave.save || s.draft(cx)))
            {
                self.review_next(leave, cx);
                return;
            }
            if choice == 0 {
                let work = Library::load(profile).and_then(|library| s.save_copy(library, cx));
                let task = match work {
                    Err(e) => {
                        leave.message = format!("Couldn’t save this dashboard. {e}");
                        self.board_leave = Some(leave);
                        self.dialog_choice.set(2);
                        return;
                    }
                    Ok(task) => task,
                };
                let revision = leave.revision;
                leave.saving = true;
                leave.message = "Saving dashboard…".into();
                self.board_leave = Some(leave);
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = task.await;
                    _ = workspace.update_in(cx, |w, window, cx| {
                        cx.notify();
                        let Some(mut leave) = w
                            .board_leave
                            .take_if(|l| l.saving && l.revision == revision)
                        else {
                            return;
                        };
                        leave.saving = false;
                        match result {
                            Ok(board) => {
                                if let Some((p, i)) = w.next_board(&leave, cx)
                                    && let ObjectBody::Board(s) =
                                        &mut w.profiles[p].session.objects[i].body
                                    && s.canvas.as_ref().is_some_and(|c| c.revision == revision)
                                {
                                    s.finish_save(board);
                                    let id = w.profiles[p].id.clone();
                                    w.remember_boards(&id, cx);
                                }
                                w.resume_board_leave(leave, window, cx);
                            }
                            Err(e) => {
                                leave.message = format!("Couldn’t save this dashboard. {e}");
                                w.board_leave = Some(leave);
                                w.dialog_choice.set(2);
                            }
                        }
                    });
                })
                .detach();
                return;
            } else {
                leave.approved.insert(leave.revision);
            }
        }
        self.resume_board_leave(leave, window, cx);
    }

    fn resume_board_leave(
        &mut self,
        mut leave: Leave,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let exit = leave.exit.clone();
        if self.next_board(&leave, cx).is_some() {
            self.review_next(leave, cx);
            return;
        }
        // Re-enter the normal close path synchronously. Every non-dashboard
        // guard (including unsaved query files and transactions) still runs.
        leave.resuming = true;
        self.board_leave = Some(leave);
        match exit {
            Exit::Tabs(id, tabs) if self.profile().is_some_and(|p| p.id == id) => {
                self.close_tabs(tabs, window, cx)
            }
            Exit::Disconnect(id) if self.profile().is_some_and(|p| p.id == id) => {
                self.disconnect(&Disconnect, window, cx)
            }
            Exit::Retarget(id)
                if self
                    .form
                    .as_ref()
                    .is_some_and(|f| f.editing.as_ref() == Some(&id)) =>
            {
                self.save_form(true, window, cx)
            }
            Exit::Remove(id) => {
                if let Some(index) = self.profiles.iter().position(|p| p.id == id) {
                    self.remove_profile(index, window, cx);
                }
            }
            Exit::Quit => {
                let leaving = std::mem::take(&mut self.leaving);
                self.leave(leaving, cx);
            }
            Exit::Editor => self.close_board(window, cx),
            _ => {}
        }
        self.board_leave = None;
    }
}
