//! What the mode prompt does when it is answered, and the one place a
//! connection's mode changes.

use super::{
    profiles::{script_refused, startup_refused},
    *,
};
use crate::session::{Bound, BoundSession, PendingRun, Resume};
use crate::sql::Stop;
use std::sync::Arc;

impl Workspace {
    /// The only place a connection's mode changes. Single, because a later
    /// caller (the grid's own cache, the titlebar picker) is one more thing
    /// that would have to be told separately if this were not the one door.
    pub(crate) fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let Some(profile) = self.profile_mut() else {
            return;
        };
        if mode != profile.mode
            && profile
                .session
                .native_job
                .as_ref()
                .is_some_and(|job| job.tool == db::NativeTool::Restore)
        {
            self.note(
                crate::i18n::t("modes.wait_for_the_restore_to_finish_before").into(),
                cx,
            );
            return;
        }
        // The drivers replay the connect-time startup statements on every
        // later session, so a script the lowered mode refuses must not stay on
        // the live connection: the profile reconnects, and that connect fails
        // saying so. A connect under way has no connection to re-gate; its
        // landing checks the script again (`begin_connect`).
        // The live connection replays what it ran at its connect, which a
        // script saved since (`set_behaviour`) has not replaced, so that is
        // gated too.
        let regate = mode < profile.mode
            && profile.connection().is_some()
            && (script_refused(profile, mode)
                || startup_refused(profile, &profile.connected_script, mode));
        // A failed transaction rejects SET. Even a healthy one's ROLLBACK
        // would undo it, leaving the titlebar and the session at odds. A
        // bound tab can still be waiting to mark its BEGIN on the worker.
        let needs_idle = profile.config.engine().read_only_needs_idle_session();
        let busy = needs_idle
            && (profile.any_transaction_open()
                || profile
                    .session
                    .queries
                    .iter()
                    .any(|tab| matches!(tab.query, QueryState::Running { .. }))
                || profile.session.objects.iter().any(|tab| match &tab.body {
                    ObjectBody::Relation { query, count, .. } => {
                        matches!(query, QueryState::Running { .. })
                            || matches!(count, RowCount::Counting { .. })
                    }
                    ObjectBody::Users { query, .. } => matches!(query, QueryState::Running { .. }),
                    ObjectBody::Routine(_)
                    | ObjectBody::Structure { .. }
                    | ObjectBody::Board(_)
                    | ObjectBody::Diagram { .. } => false,
                }));
        if busy && (regate || (mode == Mode::ReadOnly) != (profile.mode == Mode::ReadOnly)) {
            if !profile.in_transaction
                && let Some(database) = profile.bound_transaction()
            {
                let message = crate::i18n::tf(
                    "modes.the_mode_was_not_changed_a_transaction",
                    &[("database", &database)],
                );
                self.note(message, cx);
                return;
            }
            let next = if !profile.in_transaction {
                crate::i18n::t("modes.wait_for_the_running_query_to_finish")
            } else if !profile.auto_commit {
                crate::i18n::t("modes.choose_auto_to_finish_the_transaction_then")
            } else if profile.transaction_failed() {
                crate::i18n::t("modes.roll_back_the_failed_transaction_first")
            } else {
                crate::i18n::t("modes.commit_or_roll_back_the_open_transaction")
            };
            self.note(
                crate::i18n::tf("modes.the_mode_was_not_changed", &[("next", &next)]),
                cx,
            );
            return;
        }
        let id = profile.id.clone();
        if regate && profile.any_transaction_open() {
            // The reconnect would drop the sessions, and the server would
            // roll back work the user chose neither to commit nor to discard.
            self.note(
                crate::i18n::t("modes.the_mode_was_not_changed_a_transaction_2").into(),
                cx,
            );
            return;
        }
        if regate && profile.config.lives_with_its_connection() {
            // The reconnect would open a new, empty database in its place.
            self.note(
                crate::i18n::t("modes.the_mode_was_not_changed_the_startup").into(),
                cx,
            );
            return;
        }
        if regate && let Some(running) = self.running_import_into(&id) {
            // `reconnect` declines to interrupt an import, and a mode lowered
            // without it would show less than the open sessions ran under.
            self.note(
                crate::i18n::tf(
                    "modes.the_mode_was_not_changed_an_import",
                    &[("running", &running)],
                ),
                cx,
            );
            return;
        }
        let Some(profile) = self.profile_mut() else {
            return;
        };
        profile.mode = mode;
        if !busy {
            profile.awaiting_write =
                needs_idle && mode != Mode::ReadOnly && profile.connection().is_some();
            profile.held = false;
        }
        // Every open grid caches the mode `editable` reads (`result_grid.rs`),
        // because that predicate is asked from the mouse and the palette with
        // no route back to the profile. Without this push a grid opened before
        // the change keeps answering from the mode it was built under until
        // its tab happens to re-run.
        let grids = profile.session.grids().cloned().collect::<Vec<_>>();
        for grid in grids {
            grid.update(cx, |table, _| table.delegate_mut().set_mode(mode));
        }
        self.agent.mode_choices.insert(id);
        self.remember_profiles(cx);
        cx.notify();

        // Read-write and Full share a hold. Send no redundant SET
        // inside the transaction, even if the picker is reselected.
        if busy {
            return;
        }
        // The server-side backstop behind the gate this door already guards --
        // see `Connection::set_read_only`. `query` blocks on the connection
        // mutex, so it goes to the background executor rather than running
        // here, same as `cancel_query` (queries.rs). It reaches every session
        // the profile holds, not only its own connection: one opened for
        // another database is as able to run a statement, and takes the hold
        // from its first moment (`open_database`). Where
        // `Engine::holds_read_only`, a statement the gate cannot read may run
        // in Read-only on the strength of this hold, unasked once the user has
        // opted in, so `held` stays false until the latest one lands
        // (`HoldLine`). A connect under way has no connection here at all; its
        // landing checks the mode again (`begin_connect`).
        let entering_read_only = mode == Mode::ReadOnly;
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(connection) = profile.connection() else {
            return;
        };
        let (id, generation, holds) = (
            profile.id.clone(),
            profile.generation,
            profile.holds.clone(),
        );
        // The sessions opened for other databases, each on a hold line of its
        // own (`Bound::holds`).
        let others = profile.sessions_to_hold();
        #[cfg(test)]
        self.held.push(others.len() + 1);
        let own_id = id.clone();
        let stamp = holds.stamp();
        let read_only_task = spawn_blocking(cx.background_executor(), move || {
            holds.send(stamp, || connection.set_read_only(entering_read_only))
        });
        cx.spawn(async move |workspace, cx| {
            let result = read_only_task.await;
            _ = workspace.update(cx, |workspace, cx| {
                workspace.finish_mode_hold(&own_id, generation, None, stamp, result, cx);
            });
        })
        .detach();

        for session in others {
            let id = id.clone();
            let stamp = session.holds.stamp();
            let read_only_task = spawn_blocking(cx.background_executor(), {
                let session = session.clone();
                move || {
                    session.holds.send(stamp, || {
                        session.connection.set_read_only(entering_read_only)
                    })
                }
            });
            cx.spawn(async move |workspace, cx| {
                // A successful retry can clear the titlebar warning too.
                let result = read_only_task.await;
                _ = workspace.update(cx, |workspace, cx| {
                    workspace.finish_mode_hold(&id, generation, Some(&session), stamp, result, cx);
                });
            })
            .detach();
        }
        if regate && let Some(index) = self.active {
            self.reconnect(index, cx);
        }
    }

    /// Only the latest hold on a still-registered session can speak for it.
    /// Its notice belongs to that profile even when another is now in front.
    pub(super) fn finish_mode_hold(
        &mut self,
        id: &str,
        generation: u64,
        bound: Option<&Arc<Bound>>,
        stamp: u64,
        result: Result<bool, DbError>,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        if let Some(session) = bound {
            if !session.holds.is_latest(stamp)
                || !profile.bound.values().any(
                    |slot| matches!(slot, BoundSession::Open(open) if Arc::ptr_eq(open, session)),
                )
            {
                return;
            }
        } else {
            if !profile.holds.is_latest(stamp) {
                return;
            }
            profile.held = matches!(result, Ok(true));
        }
        if let Err(error) = result
            && (profile.mode == Mode::ReadOnly
                || profile.config.engine().read_only_needs_idle_session())
        {
            profile.session.notice = Some(error.message);
        }
        self.publish_confirmed_mode(id, generation, cx);
        cx.notify();
    }

    /// A reconnect or loss of a bound session can also leave every live
    /// session confirmed. Publish the choice just once, on that transition.
    pub(super) fn publish_confirmed_mode(
        &mut self,
        id: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self
            .issued_to(id, generation)
            .is_some_and(Profile::confirm_write_mode)
        {
            self.agent.mode_choices.insert(id.to_owned());
            self.remember_profiles(cx);
        }
    }

    /// Whether this connection may do `mode`-level work, raising the prompt
    /// when it may not. The prompt has nothing to resume: it offers the mode
    /// change alone, and the user repeats the keystroke.
    ///
    /// ponytail: threading a resumable gpui action through the prompt to save
    /// one keystroke is more machinery than the keystroke is worth. Store the
    /// action and re-dispatch it if the retry ever becomes annoying.
    pub(crate) fn require(&mut self, mode: Mode, cx: &mut Context<Self>) -> bool {
        let Some(profile) = self.profile_mut() else {
            return false;
        };
        if profile.effective_mode() >= mode {
            return true;
        }
        if profile.awaiting_write {
            self.note(
                crate::i18n::t("modes.the_connection_mode_is_unconfirmed_wait_for").into(),
                cx,
            );
            return false;
        }
        profile.session.pending_run = Some(PendingRun {
            resume: None,
            verdict: sql::Verdict {
                mode,
                destructive: Vec::new(),
            },
            dont_ask: false,
            commit_cell: false,
            save_text: false,
            own_run: false,
        });
        cx.notify();
        false
    }

    /// The titlebar menu's own entries route here rather than setting the
    /// field themselves, so raising or lowering the mode from the picker gets
    /// the same grid push and save as every other path into `set_mode`.
    pub(crate) fn choose_mode(&mut self, action: &SetMode, _: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(action.mode, cx);
    }

    /// Steps through the same door as the titlebar menu, so it inherits
    /// whatever that does and nothing more.
    pub(crate) fn cycle_mode(
        &mut self,
        _: &CycleMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mode) = self.profile().map(|profile| profile.mode) else {
            return;
        };
        self.choose_mode(&SetMode { mode: mode.next() }, window, cx);
    }

    /// The picker's way back out of a silenced confirmation -- see `set_mode`'s
    /// caller in the titlebar menu. Without it, ticking "don't ask again" is a
    /// one-way door.
    pub(crate) fn reset_confirmations(
        &mut self,
        _: &ResetConfirmations,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(profile) = self.profile_mut() {
            profile.confirmed.clear();
            profile.confirmed_stale = false;
        }
        self.remember_profiles(cx);
        cx.notify();
    }

    pub(crate) fn cancel_pending_run(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile_mut() else {
            cx.notify();
            return;
        };
        let stopped = profile.session.pending_run.take();
        // Declining a statement ends the queue it was part of: nothing after
        // a statement the user refused was asked for either. The refused
        // statement never reaches a result, so the queue has to be let go of
        // here or its switcher stays frozen on a statement that never ran.
        let refused = stopped
            .and_then(|pending| pending.resume)
            .map(|run| run.tab);
        if let Some(tab) = refused {
            self.stop_queue_on(tab, cx);
        }
        // Unconditional: stopping the queue redraws only when one was
        // waiting, and without a redraw a prompt dismissed from the keyboard
        // stays up holding the keyboard.
        cx.notify();
    }

    pub(crate) fn toggle_dont_ask(&mut self, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut()
            && let Some(pending) = &mut profile.session.pending_run
        {
            pending.dont_ask = !pending.dont_ask;
        }
        cx.notify();
    }

    /// `sql::gate` for a run of `tab` on `profile`, with
    /// `Settings::run_unreadable` applied where `session::skips_run_once`
    /// allows it: whether a prompt goes up at all. A prompt already up
    /// re-derives with the plain gate.
    pub(crate) fn gate_run(
        &self,
        profile: &Profile,
        tab: Tab,
        verdict: &sql::Verdict,
        own_run: bool,
    ) -> Option<Stop> {
        // `held` is the profile's own connection's hold. A bound tab runs on
        // the session of its database, whose hold lands on its own and is not
        // tracked, so it is never counted as held there.
        let held = profile.held && profile.binding_of(tab).is_none();
        sql::gate_own_run(
            verdict,
            profile.mode,
            &profile.confirmed,
            crate::session::skips_run_once(
                self.settings.run_unreadable,
                own_run,
                profile.mode,
                held,
            ),
        )
    }

    pub(crate) fn approve_pending_run(&mut self, cx: &mut Context<Self>) {
        let Some(PendingRun {
            resume,
            verdict,
            dont_ask,
            commit_cell,
            save_text,
            own_run,
        }) = self
            .profile_mut()
            .and_then(|profile| profile.session.pending_run.take())
        else {
            return;
        };
        // The plain gate, as the prompt is drawn with (`render_pending_run`).
        let Some(stop) = self
            .profile()
            .and_then(|profile| sql::gate(&verdict, profile.mode, &profile.confirmed))
        else {
            return;
        };

        match stop {
            Stop::Upgrade(mode) => {
                self.set_mode(mode, cx);
                // A refused upgrade must neither commit the pending cell nor
                // re-enter the same upgrade prompt with a frozen queue.
                if self.profile().is_none_or(|profile| profile.mode != mode) {
                    if let Some(run) = resume {
                        self.stop_queue_on(run.tab, cx);
                    }
                    return;
                }
                if commit_cell
                    && let Some(results) = self
                        .profile()
                        .and_then(|profile| profile.session.active_results())
                        .cloned()
                {
                    let grid = results.update(cx, |table, cx| {
                        table.delegate_mut().commit_edit(cx);
                        cx.notify();
                        table.focus_handle(cx)
                    });
                    // The input the prompt went up over closes with the
                    // commit, so the dialog hands the keyboard to the grid.
                    self.focus_before_dialog.replace(Some(grid));
                    // Its way out was Esc in that input.
                    if let Some(profile) = self.profile_mut()
                        && profile.session.notice.as_deref()
                            == Some(crate::i18n::t("filters.press_esc_in_the_cell"))
                    {
                        profile.session.notice = None;
                    }
                }
                if save_text {
                    self.save_cell_text(cx);
                }
                // Re-checked rather than run outright: raising Read-only to
                // Full for a DROP answers "may this connection do this at
                // all" and leaves "did you mean this table", which is a
                // second dialog on purpose. `execute_and_then` is the only
                // arm here allowed to re-enter the gate -- it is the one
                // that just changed the mode the gate reads.
                let Some(resume) = resume else {
                    return;
                };
                self.execute_gated(
                    resume.sql,
                    resume.tab,
                    resume.refresh,
                    resume.keep_rows,
                    resume.explain,
                    own_run,
                    cx,
                );
            }
            // Confirm and RunOnce run *unchecked*. Sending either back
            // through `execute_and_then` would re-raise the prompt just
            // answered, forever.
            Stop::Confirm(kind) => {
                if dont_ask
                    && kind.suppressible()
                    && let Some(profile) = self.profile_mut()
                    && !profile.confirmed.contains(&kind)
                {
                    profile.confirmed.push(kind);
                    self.remember_profiles(cx);
                }
                self.run_resume(resume, cx);
            }
            Stop::RunOnce => {
                if dont_ask {
                    self.set_run_unreadable(true, cx);
                }
                self.run_resume(resume, cx);
            }
        }
    }

    fn run_resume(&mut self, resume: Option<Resume>, cx: &mut Context<Self>) {
        let Some(resume) = resume else {
            return;
        };
        self.execute_unchecked(
            resume.sql,
            resume.tab,
            resume.refresh,
            resume.keep_rows,
            resume.explain,
            None,
            cx,
        );
    }
}
