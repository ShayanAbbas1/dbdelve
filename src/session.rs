//! A connection and everything it owns: the profile, its session, and the tabs
//! and objects open inside it.
//!
//! The editor, results, explorer and query state live here rather than on
//! `Workspace` deliberately (spec §3.1). A profile is replaced wholesale when
//! the connection changes, so a buffer written against one database cannot be
//! retargeted at another -- it does not exist outside its profile.
//!
//! These were plain types at the crate root. They moved out whole; nothing
//! changed but their visibility.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use gpui::{App, AppContext, Context, Entity, SharedString, Window};
use gpui_component::{
    input::{CompletionProvider, EditorState, InputEvent, InputState, TextareaState},
    resizable::ResizableState,
    table::TableState,
    tree::{TreeEvent, TreeState},
};
use ring::rand::{SecureRandom, SystemRandom};

use crate::{
    Workspace, completion,
    db::{
        CancelToken, Catalog, Connection, ConnectionConfig, Databases, DbError, Engine,
        ExplainMode, Include, Levels, Relation, RelationKind, Routine, Row, Shown, Structure,
        Syntax, Target, TextKind,
    },
    explain::{self, Plan, analysis::Analysis},
    explorer::{
        ExplorerLeaf, Folder, Member, ObjectKind, ObjectRef, Pin, Shortcut, ShortcutDatabase,
        Shortcuts, folder_name_key,
    },
    filter::{
        Conjunction, FilterBar, FilterRow, applied_filters, filter_bars, restored_filter,
        stored_filter,
    },
    import_rows, result_grid,
    result_grid::{InsertTarget, NewValue, ResultGrid},
    sidebar::OPEN_ROWS_CAP,
    sql::{self, Destructive, Mode, SortKey, Verdict},
    sql_file, store,
    structure_grid::StructureGrid,
    theme::ConnectionColor,
    ui::row_readout,
    workspace::{DdlText, SchemaExportDialog, TextEditor},
};

/// Asked by a keep-alive ping once it holds its session: whether the session
/// is still free of the user's transaction.
pub(crate) type IdleCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// A connection and everything it owns.
///
/// The editor, results, explorer and query state live here rather than on
/// `Workspace` deliberately (spec §3.1). A profile is replaced wholesale when
/// the connection changes, so a buffer written against one database cannot be
/// retargeted at another — it does not exist outside its profile.
pub(crate) struct Profile {
    pub(crate) id: String,
    /// This window saw the dashboard's connection removed elsewhere.
    /// Closing its last board must not let a deferred save recreate it.
    pub(crate) board_owner_removed: bool,
    pub(crate) name: String,
    pub(crate) config: ConnectionConfig,
    pub(crate) color: Option<ConnectionColor>,
    pub(crate) mode: Mode,
    /// What the connections tree shows of the server. Not
    /// part of `config`: changing it never reconnects.
    pub(crate) include: Include,
    /// What this profile does with its connection rather than what the
    /// connection is. Not part of `config`: changing it never reconnects.
    pub(crate) behaviour: Behaviour,
    /// The pending keep-alive round, one-shot and re-armed after each. Dropping
    /// it cancels the round, which is how a disconnect, a connect and a changed
    /// interval end the old timer.
    pub(crate) keep_alive_task: Option<gpui::Task<()>>,
    /// When the user last used this profile, on the scheduler's clock
    /// (`BackgroundExecutor::now`) so a test's `advance_clock` moves it. Moved
    /// only by the user's own work -- a statement, a catalog read, a connect --
    /// and never by a keep-alive ping, which would hold an unattended
    /// connection open for ever.
    pub(crate) last_activity: std::time::Instant,
    /// The pending idle close, one-shot: it sleeps until `last_activity` plus
    /// the timeout. Dropping it cancels the close, which is how a disconnect, a
    /// connect and a changed timeout end the old one.
    pub(crate) idle_task: Option<gpui::Task<()>>,
    /// Whether an agent may reach this connection. Off for every profile that
    /// exists before its owner says otherwise. Granted through visibility or
    /// file confirmation and refreshed from `profiles.toml`.
    pub(crate) agent_visible: bool,
    pub(crate) chat_files: bool,
    pub(crate) file_grants: Vec<store::FileGrant>,
    /// Direct attachments use the same isolated reader as data tabs, without
    /// creating an editor buffer, running a preview or polluting SQL history.
    pub(crate) attached_files: Vec<crate::db::data_file::DataFile>,
    pub(crate) confirmed: Vec<Destructive>,
    /// Whether this connection has silenced the prompt before editing rows
    /// restored from an earlier session. Stored as [`STALE_ROWS`] among
    /// `confirmed`'s slugs, which a build without it drops as unknown.
    pub(crate) confirmed_stale: bool,
    pub(crate) generation: u64,
    /// Dashboard refresh cannot infer where a read ran while a database
    /// or schema switch was in flight. The revision also catches A → B → A.
    pub(crate) scope_revision: u64,
    pub(crate) unconfirmed_scope: Option<u64>,
    pub(crate) state: ProfileState,
    /// Whether the server is known to hold this connection as `mode` says
    /// (`Connection::set_read_only`): set when a connect lands, which fails
    /// rather than open unheld, and by the latest hold `set_mode` sent, once
    /// it lands. Cleared while one is on its way or after one failed.
    pub(crate) held: bool,
    /// The picker and queued runs carry the requested mode. A writer that
    /// cannot wait on the sessions (including another window reading the
    /// saved profile) must keep Read-only until every release succeeds.
    pub(crate) awaiting_write: bool,
    pub(crate) holds: Arc<HoldLine>,
    /// Whether the user's statements on this connection have left a
    /// transaction open (`sql::Leaves`), which a fresh one opened for a
    /// queue's reads would not see. Read off what was sent, not asked of the
    /// server; cleared by a `COMMIT` or `ROLLBACK`, and on connect.
    pub(crate) in_transaction: bool,
    /// Whether the user's own statements turned MySQL's `autocommit` off on
    /// this session, read off what was sent like `in_transaction`. Turning
    /// it on commits the open transaction only from off: from on it is a
    /// no-op that leaves a `START TRANSACTION`'s writes pending. Cleared on
    /// connect, which opens autocommitting.
    pub(crate) autocommit_off: bool,
    /// Whether a statement failed inside that transaction on an engine that
    /// then refuses everything but its end (Postgres), whose `COMMIT` rolls
    /// it back. Read only through [`Self::transaction_failed`], and cleared
    /// as the next transaction opens.
    pub(crate) transaction_aborted: bool,
    /// Every statement the next `COMMIT` or `ROLLBACK` on the connection's
    /// session ends: the user's statements and dbdelve's edits applied on that
    /// session, but never dbdelve's reads, for the Auto prompt to list. Held in memory only and never written to the
    /// history file, `profiles.toml` or any log, since it is SQL text that
    /// ends with its session. Emptied with [`Profile::in_transaction`].
    pub(crate) transaction_statements: Vec<String>,
    /// How many submissions have set [`Self::in_transaction`] as they were
    /// sent. An end of the transaction is settled only when it lands, so one
    /// sent before this moved was overtaken on the session by the later
    /// submission and must not undo what it said ([`Self::superseded`]).
    /// Shared, so a keep-alive ping can tell under the session's lock that a
    /// `BEGIN` went out after its round was set ([`Self::sessions_to_ping`]).
    pub(crate) transaction_sends: Arc<AtomicU64>,
    /// The tab whose statement opening or ending the transaction on the
    /// profile's own session is running, until it lands: another tab's waits
    /// for it, so the server runs them in the order they were sent.
    pub(crate) transaction_in_flight: Option<Tab>,
    /// The startup script the live connection ran at its connect, whose
    /// statements its driver replays on every later session: a script saved
    /// since applies only from the next connect.
    pub(crate) connected_script: String,
    /// Whether each of the user's statements commits on its own. Off means
    /// dbdelve keeps a transaction open for them, opening it by writing a
    /// `BEGIN` into the buffer where they can read it -- never onto the wire
    /// unseen (`AGENTS.md` hard rule 1). Per connection, and off again on
    /// connect, because the transaction it was holding died with the session.
    pub(crate) auto_commit: bool,
    /// Whether they have changed the session in a way that lasts as long as
    /// it does -- a `SET`, `USE` or temporary table. Cleared on connect.
    pub(crate) session_changed: bool,
    pub(crate) catalog: CatalogState,
    /// The include lists `catalog` was read under. Until a read under the
    /// lists saved now lands, the catalog lacks what a newly shown schema
    /// holds, so it cannot say a routine there is gone.
    pub(crate) catalog_include: Include,
    /// Replaced at each save so a late writer cannot replace a newer list
    /// or recreate the cache after this profile has been removed.
    pub(crate) catalog_write: Arc<()>,
    /// The generation a schema refresh was started on. Compared rather than
    /// cleared, so a reconnect that drops the refresh's answer takes the
    /// refresh with it.
    pub(crate) schema_refresh: Option<u64>,
    /// Whether a filter or depth was saved while a read of the catalog was
    /// under way, which a refresh would have declined to start: the landing of
    /// that read clears this and reads again with what was saved.
    pub(crate) reread_after_load: bool,
    /// What the server listed the last time Select Database asked.
    pub(crate) databases: Databases,
    /// How many listings of [`Self::databases`] have been started. One lands
    /// only if none started after it ([`Self::start_listing`]): a later one
    /// was asked under the filter as it is now, and an earlier one may have
    /// been asked under one since changed. Select Database's lands under an
    /// unchanged filter all the same, and asks again under a changed one, so
    /// its keypress always ends in the palette.
    pub(crate) listings: u64,
    /// The server's logins and roles, read for the connections tree's Users
    /// and roles row and its tab.
    pub(crate) roles: RolesState,
    /// The latest read of `roles` started: an earlier one landing after it
    /// would put back what a role change since has altered.
    pub(crate) roles_request: u64,
    /// The session opened for each other database of the server, by name,
    /// for the connections tree to read its catalog over. Never the profile's
    /// own connection, and dropped with it.
    pub(crate) bound: HashMap<String, BoundSession>,
    /// What each other database's catalog has got to, by name. A database
    /// with no entry has not been asked for.
    pub(crate) database_catalogs: HashMap<String, CatalogState>,
    /// What each other database's catalog was read under, as `catalog_include`
    /// is the own one's: a filter saved since may show a schema it lacks.
    pub(crate) database_catalogs_shown: HashMap<String, Shown>,
    /// The schemas of the profile's own catalog whose relations are being
    /// read now, each one its row asked for ([`crate::db::Catalog::unread`]),
    /// with the generation the read was issued to: one a reconnect left
    /// behind lands nowhere, and must not hold off the next.
    pub(crate) schema_reads: HashMap<String, u64>,
    /// The catalog a database switch kept for the connection it opens to
    /// put back in place of reading it again; see
    /// `workspace::profiles::keeps_catalog_across_switch`.
    pub(crate) kept_catalog: Option<KeptCatalog>,
    /// Whether the connection opened on another database than the one the
    /// tabs were opened on, because the picked one was no longer there. What
    /// is left of that database goes on the next frame, which has the window
    /// a connect does not, as on a switch.
    pub(crate) left_database: bool,
    /// The explorer's folders and pins.
    pub(crate) shortcuts: Shortcuts,
    /// Whether the user left each of the explorer's top-level rows open, by
    /// row id (`store::StoredProfile::folds`).
    pub(crate) folds: BTreeMap<String, bool>,
    /// The rows of the connections tree this profile has open, and the rows
    /// of it that are selected, by row id: what `profiles.toml` holds between
    /// runs. Complex mode only. A row listed here whose subtree has not
    /// loaded waits for it; the tree owns a row once it holds it.
    pub(crate) open_rows: Vec<String>,
    pub(crate) selected_rows: Vec<String>,
    /// The `.sql` files last opened or saved here, most recently used first
    /// ([`remember_recent`]), the same files in the order each entered the
    /// list, and those of them found gone at the last look, which the Files
    /// group greys.
    pub(crate) recent_files: Vec<PathBuf>,
    pub(crate) recent_added: Vec<PathBuf>,
    pub(crate) missing_files: HashSet<PathBuf>,
    /// Bumped whenever the recent files or what is known of one changes, so a
    /// look that set out before lands on nothing ([`Self::take_missing`]).
    pub(crate) recent_generation: u64,
    pub(crate) session: Session,
}

/// Orders `set_mode`'s holds, which go out on tasks nothing else orders and
/// meet on a connection mutex that is not first come, first served: each
/// takes its turn here, and one a newer hold has overtaken is skipped rather
/// than land after it and leave the session held the opposite way.
#[derive(Default)]
pub(crate) struct HoldLine {
    latest: AtomicU64,
    /// The last completed stamp and whether its SET succeeded.
    finished: tokio::sync::watch::Sender<(u64, bool)>,
    turn: Mutex<()>,
}

impl HoldLine {
    /// Stamps a new hold, overtaking every one stamped before it.
    pub(crate) fn stamp(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn is_latest(&self, stamp: u64) -> bool {
        self.latest.load(Ordering::SeqCst) == stamp
    }

    /// Sends the hold stamped `stamp` unless a newer one has been stamped
    /// since; `Ok(false)` when it was skipped.
    pub(crate) fn send(
        &self,
        stamp: u64,
        hold: impl FnOnce() -> Result<(), DbError>,
    ) -> Result<bool, DbError> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.is_latest(stamp) {
            return Ok(false);
        }
        let result = hold();
        self.finished.send_replace((stamp, result.is_ok()));
        result.map(|()| true)
    }

    fn confirmed(&self) -> bool {
        let (stamp, succeeded) = *self.finished.borrow();
        self.is_latest(stamp) && (stamp == 0 || succeeded)
    }

    pub(crate) fn failed(&self) -> bool {
        let (stamp, succeeded) = *self.finished.borrow();
        stamp != 0 && !succeeded
    }

    /// A BEGIN issued immediately after choosing a mode must not overtake
    /// its SET. Wait off the blocking pool that the SET itself needs.
    /// False after a failure until a new hold succeeds. A fresh connection
    /// was already held by the driver when it opened.
    pub(crate) async fn wait_for_hold(&self) -> bool {
        let stamp = self.latest.load(Ordering::SeqCst);
        if stamp == 0 {
            return true;
        }
        let mut finished = self.finished.subscribe();
        finished
            .wait_for(|(done, _)| *done >= stamp)
            .await
            .is_ok_and(|done| done.1)
    }
}

/// Whether `Settings::run_unreadable` lets a statement dbdelve cannot parse
/// skip the run-once prompt: only one the user just asked to run, and in
/// Read-only only once the server's hold is known to be in place. With no
/// prompt left, that hold is all that stands between such a statement and a
/// write.
pub(crate) fn skips_run_once(opted_in: bool, own_run: bool, mode: Mode, held: bool) -> bool {
    opted_in && own_run && (mode != Mode::ReadOnly || held)
}

/// Whether an end of the open transaction in `sql` that failed with `error`
/// left the transaction open; see [`Profile::end_landed`].
fn failed_end_left_open(engine: Engine, sql: &str, lone: bool, error: &DbError) -> bool {
    crate::db::sent_nothing(error)
        || crate::db::transaction_kept_open(error)
        || (lone && engine.failed_end_keeps_transaction(&error.message))
        || failed_before_end(engine, sql)
}

/// Whether a failure of `sql` may have come ahead of its end, which Postgres
/// then skips with the rest of the submission, leaving the transaction open
/// and aborted. Only an end that is not the submission's first statement: the
/// failure may still be the end's own, but read as open the transaction
/// keeps Roll back offered, while read as ended every later statement fails
/// with no way out shown.
fn failed_before_end(engine: Engine, sql: &str) -> bool {
    engine.failure_aborts_transaction()
        && crate::sql::Buffer::for_engine(engine, sql)
            .statements()
            .first()
            .is_some_and(|first| !crate::sql::ends_transaction(engine, &sql[first.clone()]))
}

/// See [`Profile::shortcut_database`]. The shown catalog's own word comes
/// first: a `USE` of the user's can move the session it was read on without
/// the profile hearing of it, and a shortcut names what the sidebar shows.
fn shortcut_database(
    target: Target,
    shown: Option<&Catalog>,
    active: impl FnOnce() -> Option<String>,
) -> ShortcutDatabase {
    if !target.catalog_is_per_database() {
        return ShortcutDatabase::Unnamed;
    }
    shown
        .and_then(|catalog| catalog.database.clone())
        .or_else(active)
        .map_or(ShortcutDatabase::Unknown, ShortcutDatabase::On)
}

/// See [`Profile::explorer_opens_on`].
fn explorer_opens_on(
    target: Target,
    active_schema: Option<&str>,
    database: impl FnOnce() -> Option<String>,
) -> Option<String> {
    match active_schema {
        Some(schema) => Some(schema.to_string()),
        None if target.catalog_lists_databases() => database(),
        None => None,
    }
}

impl Profile {
    pub(crate) fn reconnectable_files(&self) -> impl Iterator<Item = (&QueryTab, &Path)> {
        self.session.queries.iter().filter_map(|tab| {
            let path = tab.data_file_hint()?;
            (tab.can_reconnect() && path.is_absolute()).then_some((tab, path))
        })
    }

    pub(crate) fn agent_files(&self) -> impl Iterator<Item = &crate::db::data_file::DataFile> {
        self.session
            .queries
            .iter()
            .filter(|tab| tab.file_shared)
            .filter_map(QueryTab::data_file)
            .chain(&self.attached_files)
    }

    /// The names of files still shared that were not there when the app
    /// started. They are in no other list, so an agent that is not told takes
    /// the rest for all of them.
    pub(crate) fn absent_files(&self) -> impl Iterator<Item = String> {
        self.file_grants
            .iter()
            .filter(|grant| !self.agent_files().any(|file| file.path() == grant.path))
            .map(|grant| crate::sql_file::file_name(&grant.path))
    }

    /// Whether the user has shared the file at `path`, there now or not.
    pub(crate) fn shares_file(&self, path: &std::path::Path) -> bool {
        self.agent_files().any(|file| file.path() == path)
            || self.file_grants.iter().any(|grant| grant.path == path)
    }

    pub(crate) fn clear_file_grants(&mut self) {
        self.attached_files.clear();
        self.file_grants.clear();
        for tab in &mut self.session.queries {
            tab.file_shared = false;
        }
    }

    pub(crate) fn agent_refusal(&self) -> Option<&'static str> {
        if !self.config.lives_with_its_connection() {
            return None;
        }
        if self.agent_files().next().is_some() {
            return None;
        }
        if self
            .session
            .queries
            .iter()
            .any(|tab| tab.data_file().is_some())
        {
            Some(crate::i18n::t("session.share_open_files_in_ai_features_or"))
        } else if self
            .session
            .queries
            .iter()
            .any(|tab| matches!(tab.source, DataSource::Checking(..)))
        {
            Some(crate::i18n::t("session.checking_a_data_file_share_it_in"))
        } else if self
            .session
            .queries
            .iter()
            .any(|tab| matches!(tab.source, DataSource::Unavailable(..)))
        {
            Some(crate::i18n::t("session.a_data_file_could_not_be_opened"))
        } else if self.session.queries.iter().any(QueryTab::can_reconnect) {
            Some(crate::i18n::t("session.after_a_restart_attach_a_file_in"))
        } else {
            Some(crate::i18n::t("session.attach_a_file_in_chat_or_share"))
        }
    }

    /// Stat only on a request or when opening the picker, never per frame.
    pub(crate) fn checked_agent_refusal(&self) -> Option<&'static str> {
        if !self.config.lives_with_its_connection() {
            return None;
        }
        self.agent_refusal().or_else(|| {
            // One missing file is named in the answers about it. It must not
            // take the others away.
            self.agent_files()
                .all(|file| !file.current())
                .then_some(crate::db::data_file::FILE_CHANGED)
        })
    }

    /// A refresh can forget the request while retaining the previous
    /// structure. Only defer a first read, never a replacement for old keys.
    pub(crate) fn structure_after_preview(&self, id: u64) -> bool {
        self.config.target().previews_before_structure()
            && !self.session.structure_requests.contains_key(&id)
            && self.session.objects.iter().any(|tab| {
                tab.id == id
                    && matches!(
                        tab.body,
                        ObjectBody::Relation {
                            structure: StructureState::Loading,
                            ..
                        }
                    )
            })
    }

    /// Directional navigation must not dismiss an unanswered question
    /// or replace an action waiting for an edit to finish.
    pub(crate) fn has_pending_prompt(&self) -> bool {
        self.session.pending_delete.is_some()
            || self.session.query_rename.is_some()
            || self.session.pending_discard.is_some()
            || self.session.resume_after.is_some()
            || self.session.pending_overwrite.is_some()
            || self.session.pending_forget.is_some()
            || (self.in_transaction
                && !self.auto_commit
                && self.session.auto_commit_prompt.is_some())
            || self.session.pending_run.is_some()
            || self.session.pending_export.is_some()
            || self.session.pending_extension.is_some()
            || self.session.stale_edit.is_some()
    }

    /// The schema the sidebar starts with open (`explorer::root_folds`): the
    /// active one, or where the catalog lists each database as a schema, the
    /// database the connection is on. Gated rather than matched by name
    /// alone, so a schema that happens to share the database's name elsewhere
    /// is not taken for it.
    pub(crate) fn explorer_opens_on(&self) -> Option<String> {
        explorer_opens_on(self.config.target(), self.active_schema(), || {
            self.active_database()
        })
    }

    /// A statement `sql` that ends the open transaction has landed, with
    /// `error` where it failed. Until now the transaction was still read as
    /// open. It ended unless the statement never reached the server
    /// ([`crate::db::sent_nothing`]: a Cancel dropped it unsent), or it is a
    /// `lone` end the engine says leaves the transaction open when it fails;
    /// a guess there would keep a flag no COMMIT could clear, or offer a Roll
    /// Back for work the server had already rolled back. Nor did it on
    /// Postgres when a statement ahead of the end may have failed
    /// ([`failed_before_end`]): the end was skipped, and the transaction is
    /// open and aborted. A `lost` session has no transaction left to keep.
    ///
    /// An end that did end the transaction leaves Manual too, since nothing
    /// is holding one open any more: whether it did, for the caller to say.
    /// The driver's own word that the transaction outlived the failure
    /// ([`crate::db::transaction_kept_open`]: SQL Server's compile error
    /// ahead of the `COMMIT` in its batch) keeps it open whatever else.
    pub(crate) fn end_landed(
        &mut self,
        sql: &str,
        lone: bool,
        lost: bool,
        error: Option<&DbError>,
    ) -> bool {
        let engine = self.config.engine();
        let still_open =
            !lost && error.is_some_and(|error| failed_end_left_open(engine, sql, lone, error));
        if still_open {
            // What failed ahead of the end aborted the transaction, which
            // can only be rolled back now.
            self.transaction_aborted |= error.is_some_and(|error| {
                !crate::db::sent_nothing(error) && failed_before_end(engine, sql)
            });
            return false;
        }
        self.record_sent(sql, Some(false));
        self.in_transaction = false;
        self.leave_manual()
    }

    /// Auto again, the transaction Manual was holding having ended: whether
    /// the switch read Manual until now.
    pub(crate) fn leave_manual(&mut self) -> bool {
        let manual = !self.auto_commit;
        self.auto_commit = true;
        manual
    }

    /// The server ended the open transaction on its own while running a
    /// statement sent at `sent_at` ([`crate::db::transaction_ended`]: SQL
    /// Server's `XACT_ABORT`, or a batch that may have committed first). Nothing is open, and Manual gives way to
    /// Auto: whether it did. A transaction opened since is not the one that
    /// ended.
    pub(crate) fn ended_by_server(&mut self, sent_at: u64) -> bool {
        if !self.in_transaction || self.superseded(sent_at) {
            return false;
        }
        self.transaction_statements.clear();
        self.in_transaction = false;
        self.leave_manual()
    }

    /// Whether the open transaction failed and can only be rolled back
    /// ([`Self::transaction_aborted`]).
    pub(crate) fn transaction_failed(&self) -> bool {
        self.in_transaction && self.transaction_aborted
    }

    /// [`Self::transaction_sends`] as it stands.
    pub(crate) fn transaction_sends(&self) -> u64 {
        self.transaction_sends.load(Ordering::SeqCst)
    }

    /// One more submission set the transaction state as it was sent; what
    /// [`Self::transaction_sends`] now reads.
    pub(crate) fn transaction_sent(&self) -> u64 {
        self.transaction_sends.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Whether a submission sent after `sent_at` set the transaction state,
    /// which an end sent at `sent_at` landing now must leave alone: the
    /// session ran that submission after the end.
    pub(crate) fn superseded(&self, sent_at: u64) -> bool {
        self.transaction_sends() != sent_at
    }

    /// A `COMMIT` or `ROLLBACK` sent with the next transaction's `BEGIN`
    /// behind it, as Manual's Commit and Roll back send them, has landed, with
    /// `error` where it failed. [`Profile::in_transaction`] stayed set across
    /// it, and the record is kept until now: only a pair that ran whole ended
    /// the transaction it lists, and starts the record again with what
    /// follows the end. One whose end failed where the engine keeps the
    /// transaction (SQLite on a deferred constraint), or never ran behind a
    /// Postgres failure ahead of it ([`failed_before_end`]), still holds what
    /// the record lists, so the pair is added to it. Anywhere else the failed end
    /// rolled it back and the `BEGIN` behind it never ran, as Postgres skips
    /// the rest of a submission: nothing is open, and Manual, which promises a
    /// transaction, gives way to Auto. One sent nothing changed nothing, and a
    /// `lost` session has no transaction left. What another tab sent while
    /// the pair was out, recorded from `since` on, may have run after it, in
    /// the transaction it opened, so a pair that ran whole keeps it.
    ///
    /// Whether Manual gave way to Auto, for the caller to say.
    pub(crate) fn reopen_landed(
        &mut self,
        sql: &str,
        since: usize,
        lost: bool,
        error: Option<&DbError>,
    ) -> bool {
        match error {
            None => {
                let later = self
                    .transaction_statements
                    .split_off(since.min(self.transaction_statements.len()));
                self.record_sent(sql, Some(true));
                self.transaction_statements.extend(later);
                self.transaction_aborted = false;
                // An Auto prompt open over the pair was answered for the
                // transaction it ended; the one it opened needs asking anew.
                self.session.auto_commit_prompt = None;
                false
            }
            Some(error) if crate::db::sent_nothing(error) && !lost => false,
            Some(error)
                if !lost
                    && (crate::db::transaction_kept_open(error)
                        || self
                            .config
                            .engine()
                            .failed_end_keeps_transaction(&error.message)
                        || failed_before_end(self.config.engine(), sql)) =>
            {
                self.transaction_aborted |= failed_before_end(self.config.engine(), sql);
                self.transaction_statements.push(sql.to_string());
                false
            }
            Some(_) => {
                self.record_sent(sql, Some(false));
                self.in_transaction = false;
                self.leave_manual()
            }
        }
    }

    /// Keeps `sql`, which was just sent on the connection's own session, in
    /// [`Profile::transaction_statements`] when the next `COMMIT` or
    /// `ROLLBACK` will end it. `transaction` is what `sql::Leaves` says the
    /// submission does to the transaction: `Some(false)` ends one and empties
    /// the record, `Some(true)` leaves one open and starts the record again
    /// with what this submission runs after its last end when the open
    /// transaction really ended, and
    /// `None` appends only while one is open. Called before [`Profile::in_transaction`] is
    /// updated for the same submission, because it reads whether a
    /// transaction was open before it.
    pub(crate) fn record_sent(&mut self, sql: &str, transaction: Option<bool>) {
        match transaction {
            Some(false) => self.transaction_statements.clear(),
            // The record must hold everything the next COMMIT ends, so it
            // restarts only when the open transaction really ended: none was
            // open, this submission ends one before opening the next, or the
            // engine commits at a BEGIN. Where that cannot be told, it
            // appends: a list showing a statement already committed is wrong
            // on the safe side, and one dropping a statement still to be
            // committed is not.
            Some(true) => {
                let engine = self.config.engine();
                if crate::sql::ends_transaction(engine, sql) {
                    // Only what follows the last end belongs to the new
                    // transaction: the `COMMIT;` Manual sends ahead of its
                    // `BEGIN;` closed the one before.
                    let rest = crate::sql::after_last_end(engine, sql);
                    self.transaction_statements = match rest.is_empty() {
                        true => Vec::new(),
                        false => vec![rest.to_string()],
                    };
                } else if !self.in_transaction || engine.begin_ends_open_transaction() {
                    self.transaction_statements = vec![sql.to_string()];
                } else {
                    self.transaction_statements.push(sql.to_string());
                }
            }
            None if self.in_transaction => self.transaction_statements.push(sql.to_string()),
            None => {}
        }
    }

    /// Why a queue of reads on this connection runs in turn rather than at
    /// once, said to the user when one does.
    pub(crate) fn in_turn(&self) -> Option<&'static str> {
        if self.in_transaction {
            Some(crate::i18n::t("session.ran_one_at_a_time_a_transaction"))
        } else if self.session_changed {
            Some(crate::i18n::t("session.ran_one_at_a_time_this_connection"))
        } else {
            None
        }
    }

    /// Invalidate before dispatch and on rollback. Restoring the requested
    /// name after a failure does not prove which switch the driver applied.
    pub(crate) fn invalidate_scope(&mut self) -> u64 {
        self.scope_revision += 1;
        self.unconfirmed_scope = Some(self.generation);
        self.scope_revision
    }

    pub(crate) fn confirm_scope(&mut self, revision: u64) {
        if self.scope_revision == revision {
            self.unconfirmed_scope = None;
        }
    }

    /// A fresh connection is independent of a previous session's switches.
    pub(crate) fn confirmed_scope(&self) -> Option<u64> {
        (self.unconfirmed_scope != Some(self.generation)).then_some(self.scope_revision)
    }

    /// The schema unqualified names resolve in first, where the engine has
    /// one to pick: until one is picked, the one the server put the session
    /// in. None where nothing is picked and the server named none, or wasn't
    /// asked, rather than a guess at its default.
    pub(crate) fn active_schema(&self) -> Option<&str> {
        if !self.config.target().picks_schema() {
            return None;
        }
        let current = match &self.state {
            ProfileState::Connected(connection) => connection.current_schema(),
            _ => None,
        };
        self.config.schema().or(current)
    }

    /// The schema the session is in, for a list of schemas to open on.
    pub(crate) fn schema_in(&self) -> Option<String> {
        let connected = match &self.state {
            ProfileState::Connected(connection) => connection.current_schema(),
            _ => None,
        };
        schema_in(
            self.config.target(),
            self.active_schema(),
            self.active_database(),
            connected,
        )
    }

    /// The database the connection is on: as last listed, else as the
    /// server spelled it on connecting, else as the profile names it, else
    /// the one it opened on. The server's spelling before the profile's, so
    /// a folder names the database as the list will once it comes.
    pub(crate) fn active_database(&self) -> Option<String> {
        let connection = match &self.state {
            ProfileState::Connected(connection) => Some(connection),
            _ => None,
        };
        self.databases
            .current
            .clone()
            .or_else(|| connection?.spelled_database().map(str::to_string))
            .or_else(|| self.config.database_name())
            .or_else(|| connection?.current_database().map(str::to_string))
    }

    /// Starts a listing of the databases, returning what [`Self::latest_listing`]
    /// asks of its answer.
    pub(crate) fn start_listing(&mut self) -> u64 {
        self.listings += 1;
        self.listings
    }

    /// Whether the listing `started` is the latest one started.
    pub(crate) fn latest_listing(&self, started: u64) -> bool {
        self.listings == started
    }

    /// The include lists as they apply to this connection now, owned so a
    /// read on a background thread can narrow its answer with them.
    pub(crate) fn shown(&self) -> Shown {
        self.include.resolve(
            self.config.target().levels(),
            self.active_database().as_deref(),
            self.active_schema(),
        )
    }

    /// The database the rows of the profile's own catalog are listed under,
    /// as the connections tree names it: the session's, wherever the tree
    /// lists the server's other databases beside it, and none where the
    /// catalog spans the databases or there is no other. An action handed it
    /// asks again when it runs, so one a database switch overtook is refused.
    pub(crate) fn listed_database(&self) -> Option<String> {
        self.config
            .target()
            .levels()
            .lists_other_databases()
            .then(|| self.active_database())
            .flatten()
    }

    /// Whether the include lists hide an object in `schema` of `database`
    /// (`None` for the connection's own), or the relation `relation` of it
    /// when one is named, so the narrowed catalog not listing it says nothing
    /// about whether it exists.
    pub(crate) fn filter_hides(
        &self,
        database: Option<&str>,
        schema: &str,
        relation: Option<&str>,
    ) -> bool {
        let own = self.active_database();
        let elsewhere = database.filter(|database| own.as_deref() != Some(*database));
        !self.shown().lists_object(elsewhere, schema, relation)
    }

    /// The database a folder or a pin names its objects by, where the
    /// catalog is one database's. Where it lists every database as a schema,
    /// none: keying on the one the session is on would hide every shortcut
    /// after a switch, though the catalog still lists them all.
    pub(crate) fn shortcut_database(&self) -> ShortcutDatabase {
        let shown = match &self.catalog {
            CatalogState::Loaded(catalog, _) => Some(catalog),
            _ => None,
        };
        shortcut_database(self.config.target(), shown, || self.active_database())
    }

    /// The sidebar row of the tab in front: its object's, its saved query's
    /// or its file's. A scratch query has none, and nor has an object the
    /// catalog does not list.
    pub(crate) fn front_row(&self) -> Option<String> {
        match self.session.active_object() {
            // Listed under its own database, not under the connection's.
            Some(tab) if tab.database.is_some() => None,
            Some(tab) => match &self.catalog {
                CatalogState::Loaded(catalog, _) => {
                    crate::explorer::object_row(catalog, &tab.schema, &tab.name, tab.kind?)
                }
                _ => None,
            },
            None => {
                let tab = self.session.active_query_tab()?;
                match self.session.saved_query_of(tab) {
                    Some(name) => Some(crate::explorer::query_row(name)),
                    None => Some(crate::explorer::file_row(&tab.file.as_ref()?.path)),
                }
            }
        }
    }

    pub(crate) fn recent_files_changed(&mut self) {
        self.recent_generation += 1;
    }

    /// What a look that set out at `generation` found gone, taken only if
    /// nothing has changed since: a stale look would grey a file opened or
    /// saved after it set out.
    pub(crate) fn take_missing(&mut self, generation: u64, gone: HashSet<PathBuf>) {
        if let Some(missing) =
            still_missing(generation, self.recent_generation, gone, &self.recent_files)
        {
            self.missing_files = missing;
        }
    }

    /// What the sidebar's Files group lists besides the saved queries: the
    /// recent files in the order they were added, then any file open in a tab
    /// they no longer hold, by name. A saved query's file is listed as the
    /// query, so not here.
    pub(crate) fn listed_files(&self) -> Vec<PathBuf> {
        let mut open: Vec<&PathBuf> = self
            .session
            .queries
            .iter()
            .filter_map(|tab| Some(&tab.file.as_ref()?.path))
            .collect();
        open.sort_by_cached_key(|path| crate::sql_file::file_name(path).to_lowercase());
        let mut listed: Vec<PathBuf> = Vec::new();
        for path in self.recent_added.iter().chain(open) {
            if !listed.contains(path) && path.parent() != Some(&self.session.query_directory) {
                listed.push(path.clone());
            }
        }
        listed
    }

    /// How far the catalog an object of `database` is looked up in has got:
    /// the one read for that database, or the profile's own when there is
    /// none. A database nothing has asked for is still loading.
    pub(crate) fn catalog_state_of(&self, database: Option<&str>) -> &CatalogState {
        static NOT_READ: CatalogState = CatalogState::Loading;
        match database {
            Some(database) => self.database_catalogs.get(database).unwrap_or(&NOT_READ),
            None => &self.catalog,
        }
    }

    /// The loaded catalog behind [`Profile::catalog_state_of`], if it is.
    pub(crate) fn catalog_of(&self, database: Option<&str>) -> Option<&Catalog> {
        match self.catalog_state_of(database) {
            CatalogState::Loaded(catalog, _) => Some(catalog),
            _ => None,
        }
    }

    /// The row of the object tab in front when it is of another database,
    /// with that database, found in the catalog read for it.
    pub(crate) fn front_row_elsewhere(&self) -> Option<(&str, String)> {
        let tab = self.session.active_object()?;
        let database = tab.database.as_deref()?;
        match self.database_catalogs.get(database)? {
            CatalogState::Loaded(catalog, _) => {
                let row = crate::explorer::object_row(catalog, &tab.schema, &tab.name, tab.kind?)?;
                Some((database, row))
            }
            _ => None,
        }
    }

    /// Whether the catalog read for `database` says what the saved filter
    /// shows: only once a read under the lists saved now has landed
    /// ([`Self::catalog_include`], [`Self::database_catalogs_shown`]). A save
    /// keeps another database's catalog until the read it starts lands.
    pub(crate) fn catalog_under_saved_filter(&self, database: Option<&str>) -> bool {
        match database {
            Some(database) => self
                .database_catalogs_shown
                .get(database)
                .is_some_and(|read| *read == self.shown().in_another_database(database)),
            None => self.catalog_include == self.include,
        }
    }

    pub(crate) fn refreshing_schema(&self) -> bool {
        self.schema_refresh == Some(self.generation)
    }

    /// A manual refresh keeps the last complete catalog. Only a startup
    /// snapshot has a refresh in flight before its routines have arrived.
    pub(crate) fn showing_cached_catalog(&self) -> bool {
        self.refreshing_schema()
            && matches!(self.catalog, CatalogState::Loaded(_, Routines::Loading))
    }

    /// Whether this profile's schemas can be drawn. Asked of the live
    /// connection, because a plugin draws only once it offered `graph`,
    /// which its target cannot know; a built-in answers by its target,
    /// connected or not.
    pub(crate) fn draws_diagrams(&self) -> bool {
        let target = self.config.target();
        match &self.state {
            ProfileState::Connected(connection) => connection.draws_diagrams(target),
            _ => target.draws_diagrams(),
        }
    }

    pub(crate) fn effective_mode(&self) -> Mode {
        if self.awaiting_write {
            Mode::ReadOnly
        } else {
            self.mode
        }
    }

    /// A successful primary SET alone cannot release the profile. A lost
    /// bound session stops counting only once it has been unregistered.
    pub(crate) fn confirm_write_mode(&mut self) -> bool {
        if self.awaiting_write
            && self.connection().is_some()
            && self.holds.confirmed()
            && self.bound.values().all(|slot| match slot {
                BoundSession::Open(session) => session.holds.confirmed(),
                BoundSession::Opening => true,
            })
        {
            self.awaiting_write = false;
            return true;
        }
        false
    }

    /// The titlebar shows one mode for the profile, including every
    /// registered session its tabs can still run on.
    pub(crate) fn mode_hold_failed(&self) -> bool {
        self.config.engine().read_only_needs_idle_session()
            && (self.holds.failed()
                || self.bound.values().any(
                    |slot| matches!(slot, BoundSession::Open(session) if session.holds.failed()),
                ))
    }

    /// Every session open for another database, which a read-only hold has
    /// to reach as well as the profile's own connection. A session still
    /// opening is not here; its landing applies the hold itself.
    pub(crate) fn sessions_to_hold(&self) -> Vec<Arc<Bound>> {
        self.bound
            .values()
            .filter_map(|session| match session {
                BoundSession::Open(bound) => Some(bound.clone()),
                BoundSession::Opening => None,
            })
            .collect()
    }

    /// Every session the keep-alive pings: the profile's own connection and
    /// each one open for another database.
    /// Each session a keep-alive round pings, with what it asks once it holds
    /// that session ([`Connection::ping`]): that no transaction was opened on
    /// it since the round was set, which the round checked only before.
    pub(crate) fn sessions_to_ping(&self) -> Vec<(Connection, IdleCheck)> {
        let sends = self.transaction_sends.clone();
        let set_at = self.transaction_sends();
        let own = self.connection().map(|connection| {
            let idle: IdleCheck = Arc::new(move || sends.load(Ordering::SeqCst) == set_at);
            (connection, idle)
        });
        own.into_iter()
            .chain(self.sessions_to_hold().into_iter().map(|bound| {
                let connection = bound.connection.clone();
                let idle: IdleCheck = Arc::new(move || !bound.in_transaction());
                (connection, idle)
            }))
            .collect()
    }

    /// Whether a statement of the user's has left a transaction open on the
    /// profile's own session or on any session open for another database.
    pub(crate) fn any_transaction_open(&self) -> bool {
        self.in_transaction || self.bound_transaction().is_some()
    }

    /// A transaction belongs to the session even after its last tab closes.
    pub(crate) fn bound_transaction(&self) -> Option<&str> {
        self.bound.iter().find_map(|(database, slot)| match slot {
            BoundSession::Open(session) if session.in_transaction() => Some(database.as_str()),
            _ => None,
        })
    }

    /// Whether `session` is still the one registered for `database`. One
    /// that was lost and replaced since has nothing left to say about it.
    pub(crate) fn is_registered(&self, database: &str, session: &Arc<Bound>) -> bool {
        matches!(
            self.bound.get(database),
            Some(BoundSession::Open(open)) if Arc::ptr_eq(open, session)
        )
    }

    /// Take out `session`, found lost, while it is still the one registered
    /// for `database`, so the next read or run opens another. A replacement
    /// registered since is left alone.
    pub(crate) fn lose_session(&mut self, database: &str, session: &Arc<Bound>) {
        if self.is_registered(database, session) {
            self.bound.remove(database);
        }
    }

    /// Let go of every session opened for another database, and what was read
    /// over them: the connection they were opened from has ended or been
    /// replaced, and a landing issued to it is dropped by its generation.
    ///
    /// The schema export's dialog goes with them: its tick list and the keys
    /// it read are the connection's being dropped, and its reads under the old
    /// generation are dropped when they land, which would leave it reading
    /// forever. A disconnect, a reconnect and a database switch all come here.
    ///
    /// ponytail: a session lives as long as its connection and ends with
    /// nothing else, so a server with many databases expanded holds one
    /// session each until it disconnects. The upgrade is to close one when
    /// the last tab bound to it is gone and its row is folded.
    pub(crate) fn drop_sessions(&mut self) {
        self.bound.clear();
        self.database_catalogs.clear();
        self.database_catalogs_shown.clear();
        self.session.schema_export = None;
        // The Users and roles tab's kept session is one more, and stays open
        // past a disconnect or an idle close unless it is let go of here.
        for tab in &self.session.objects {
            if let ObjectBody::Users { side, .. } = &tab.body {
                side.release();
            }
        }
    }

    /// Let go of each session open for a database `shown` hides that only the
    /// tree's reads were using: no query or object tab is bound to it, no
    /// import is writing into it, and no transaction or session setting is
    /// open on it, which closing would lose. A read still out over one keeps
    /// it alive until it lands, and lands on nothing ([`Self::is_registered`]).
    /// Returns the databases let go of.
    pub(crate) fn release_hidden_sessions(&mut self, shown: &Shown) -> Vec<String> {
        let held: HashSet<&str> = self
            .session
            .queries
            .iter()
            .filter_map(|tab| {
                tab.binding
                    .as_ref()
                    .map(|binding| binding.database.as_str())
            })
            .chain(
                self.session
                    .objects
                    .iter()
                    .filter_map(|tab| tab.database.as_deref()),
            )
            .chain(
                self.session
                    .import_rows
                    .as_ref()
                    .and_then(|import| import.database.as_deref()),
            )
            .collect();
        let released: Vec<String> = self
            .bound
            .iter()
            .filter(|(database, session)| {
                !shown.shows_database(database)
                    && !held.contains(database.as_str())
                    && match session {
                        BoundSession::Open(bound) => !bound.changed(),
                        BoundSession::Opening => true,
                    }
            })
            .map(|(database, _)| database.clone())
            .collect();
        for database in &released {
            self.bound.remove(database);
        }
        released
    }

    /// Why an edit under `binding` is not sent, as far as is known before it
    /// goes ([`Bound::write_refusal`]); [`Bound::edit`] asks again once it is
    /// the edit's turn on the session.
    pub(crate) fn bound_write_refusal(&self, binding: &Binding) -> Option<String> {
        match self.bound.get(&binding.database) {
            Some(BoundSession::Open(bound)) => bound.write_refusal(&binding.database),
            _ => None,
        }
    }

    /// Whether a transaction the user opened is open on the session `tab`'s
    /// statements run on, which a verified apply's own `BEGIN` and `COMMIT`
    /// would end: the profile's own for a tab of its database, the bound
    /// session's for a tab bound to another.
    /// Whether a statement of a tab running on the profile's own session is
    /// still out. One sent before an end that opens the next transaction
    /// behind it may run after that pair, inside the transaction it opens,
    /// where the record, started again from the pair, would not list it.
    pub(crate) fn own_session_running(&self) -> bool {
        let session = &self.session;
        let tabs = (session.queries.iter().map(|tab| Tab::Query(tab.id)))
            .chain(session.objects.iter().map(|tab| Tab::Object(tab.id)));
        tabs.into_iter()
            .any(|tab| session.running(tab) && self.binding_of(tab).is_none())
    }

    pub(crate) fn transaction_open_for(&self, tab: Tab) -> bool {
        match self.binding_of(tab) {
            Some(binding) => self.bound_write_refusal(&binding).is_some(),
            None => self.in_transaction,
        }
    }

    /// The connection a Cancel for `tab` is sent over: the session its
    /// statement runs on, which for a bound tab is not the profile's own. What
    /// MongoDB keeps of a running statement, and ClickHouse's fallback, is on
    /// that session and nowhere else.
    pub(crate) fn connection_to_stop(&self, tab: Tab) -> Option<Connection> {
        self.connection_for(tab).existing().cloned()
    }

    /// Where a run of `tab` goes. See [`Profile::route`].
    pub(crate) fn connection_for(&self, tab: Tab) -> Routed {
        self.route(self.binding_of(tab))
    }

    /// The binding `tab` runs under: a bound query tab's own, or, for an
    /// object tab of another database, that database alone -- its statements
    /// name their schema, so there is none to pick.
    pub(crate) fn binding_of(&self, tab: Tab) -> Option<Binding> {
        match tab {
            Tab::Query(query) => self.session.query_tab(query)?.binding.clone(),
            Tab::Object(object) => self
                .session
                .objects
                .iter()
                .find(|tab| tab.id == object)?
                .database
                .clone()
                .map(|database| Binding {
                    database,
                    schema: None,
                }),
        }
    }

    /// The connection a run under `binding` goes to: the profile's own when
    /// there is none, else the session open for its database, else what is
    /// needed to open one. The one place a tab's database picks a session.
    pub(crate) fn route(&self, binding: Option<Binding>) -> Routed {
        let Some(own) = self.connection() else {
            return Routed::Unavailable;
        };
        let Some(binding) = binding else {
            return Routed::Own(own);
        };
        match self.bound.get(&binding.database) {
            Some(BoundSession::Open(session)) => Routed::Bound {
                session: session.clone(),
                schema: binding.schema,
            },
            _ => Routed::Open {
                from: own,
                database: binding.database,
                schema: binding.schema,
                read_only: self.mode == Mode::ReadOnly,
            },
        }
    }

    /// Whether Filter Databases is offered for this profile, in the node menu
    /// and the palette alike: its target has databases to choose between, and
    /// its connection is open to list them. Omitted otherwise, never drawn
    /// disabled.
    pub(crate) fn offers_filter(&self) -> bool {
        matches!(self.state, ProfileState::Connected(_))
            && self.config.target().levels() != Levels::Flat
    }

    /// Why an edit of dbdelve's is not sent on the connection's own session:
    /// a transaction of the user's is open on it and the batch brackets itself
    /// (`sql::update_batch` on MySQL, MariaDB, SQLite and SQL Server), so its
    /// `COMMIT` would end the user's -- and on MySQL and MariaDB its opening
    /// `START TRANSACTION` would commit it first. A single statement carries
    /// no bracket and joins the transaction, as the user's own would.
    pub(crate) fn own_write_refusal(&self, sql: &str) -> Option<String> {
        (self.in_transaction && crate::sql::ends_transaction(self.config.engine(), sql))
            .then(|| crate::i18n::t("session.not_sent_a_transaction_is_open_on").into())
    }

    pub(crate) fn agent_accessible(&self) -> bool {
        self.agent_visible && self.agent_session_available()
    }

    pub(crate) fn agent_session_available(&self) -> bool {
        !self.config.session_only_visibility()
            || matches!(&self.state, ProfileState::Connected(connection)
                if connection.supports_session_grant())
    }

    pub(crate) fn connection(&self) -> Option<Connection> {
        match &self.state {
            ProfileState::Connected(connection) => Some((**connection).clone()),
            _ => None,
        }
    }

    pub(crate) fn stored(&self, cx: &gpui::App) -> store::StoredProfile {
        let engine = self.config.engine();
        // Tabs read back from disk that the catalog has not named yet are still
        // the truth about this profile: writing the live list instead would
        // drop every restored object the first time anything else is saved.
        let active = self.session.active;
        let mut open_objects = self
            .session
            .objects
            .iter()
            // Boards go in a list of their own, below, and Users and roles is
            // read afresh.
            .filter(|tab| !matches!(tab.body, ObjectBody::Users { .. } | ObjectBody::Board(_)))
            .map(|tab| store::StoredObject {
                active: active == Tab::Object(tab.id),
                ..tab.stored(engine, cx)
            })
            .collect::<Vec<_>>();
        // Both lists, because a restore now opens the relations first and
        // leaves the routines pending: writing either one alone would drop the
        // other half of the session.
        open_objects.extend(self.session.pending_objects.iter().cloned());
        let open_boards = self
            .session
            .objects
            .iter()
            .filter_map(|tab| match &tab.body {
                ObjectBody::Board(board) => Some(store::StoredBoard {
                    name: board.saved_name()?.to_owned(),
                    active: active == Tab::Object(tab.id),
                }),
                _ => None,
            })
            .collect();

        // A local file writes no server fields and a server engine writes no
        // path, rather than either writing a blank the loader would have to
        // decide the meaning of.
        let server = self.config.server();
        let password_command = self.config.password_command();
        let warehouse = match &self.config {
            ConnectionConfig::Databricks(config) => Some(config),
            _ => None,
        };
        let snowflake = match &self.config {
            ConnectionConfig::Snowflake(account) => Some(account),
            _ => None,
        };
        let mongo = match &self.config {
            ConnectionConfig::MongoDb(mongo) => Some(mongo),
            _ => None,
        };
        let external = match &self.config {
            ConnectionConfig::External(external) => Some(external),
            _ => None,
        };
        store::StoredProfile {
            id: self.id.clone(),
            name: self.name.clone(),
            host: server
                .map(|server| server.host.clone())
                .or_else(|| snowflake.and_then(|account| account.host.clone()))
                .or_else(|| warehouse.map(|config| config.host.clone()))
                .or_else(|| match &self.config {
                    ConnectionConfig::SshFile { host, .. } => Some(host.clone()),
                    _ => None,
                })
                .unwrap_or_default(),
            port: server.and_then(|server| server.port),
            database: self.config.database().unwrap_or_default().to_string(),
            user: server
                .map(|server| server.user.clone())
                .or_else(|| snowflake.map(|account| account.user.clone()))
                .or_else(|| external.map(|external| external.user.clone()))
                .unwrap_or_default(),
            sslmode: server.map(|server| server.sslmode.as_str().to_string()),
            root_certificate: server.and_then(|server| server.root_certificate.clone()),
            client_certificate: server.and_then(|server| server.client_certificate.clone()),
            client_key: server.and_then(|server| server.client_key.clone()),
            service: self.config.service().map(str::to_string),
            // A plugin profile's engine is the plugin, and its dialect is
            // `speaks`: `engine()` answers with the dialect.
            engine: Some(match &self.config {
                ConnectionConfig::External(external) => {
                    format!("{}{}", store::PLUGIN_TAG, external.plugin.id).into()
                }
                ConnectionConfig::SshFile { .. } => store::StoredEngine::SshFile {
                    ssh_file: engine.as_str().into(),
                },
                _ => engine.as_str().into(),
            }),
            speaks: external.map(|external| external.speaks.as_str().to_string()),
            connection: external.map(|external| external.connection.clone()),
            path: match &self.config {
                ConnectionConfig::Sqlite { path, .. }
                | ConnectionConfig::Turso { path, .. }
                | ConnectionConfig::SshFile { path, .. }
                | ConnectionConfig::DuckDb { path, .. } => Some(path.clone()),
                _ => None,
            },
            account: snowflake.map(|account| account.account.clone()),
            private_key: snowflake.map(|account| account.private_key.clone()),
            warehouse: snowflake
                .and_then(|account| account.warehouse.clone())
                .or_else(|| warehouse.map(|config| config.warehouse_id.clone())),
            role: snowflake.and_then(|account| account.role.clone()),
            srv: mongo.map(|mongo| mongo.srv),
            options: mongo.map(|mongo| mongo.options.clone()),
            login_database: mongo.and_then(|mongo| mongo.login_database.clone()),
            aws_profile: mongo
                .map(|mongo| mongo.aws_profile.clone())
                .filter(|profile| !profile.is_empty()),
            aws_region: mongo
                .map(|mongo| mongo.aws_region.clone())
                .filter(|region| !region.is_empty()),
            schema: self.config.schema().map(str::to_string),
            // App-wide now, in `[settings]`. Kept on the stored shape and left
            // unwritten so the value an older build put here is still there for
            // the migration to read on the next upgrade.
            editor_font_size: None,
            statement_timeout: Some(self.config.statement_timeout()),
            password_command: password_command.map(|command| command.command.clone()),
            password_expires: password_command.map(|command| command.expires),
            next_query_id: Some(self.session.next_query_id),
            color: self.color.map(|color| color.slug().to_string()),
            mode: Some(self.effective_mode().slug().to_string()),
            include_databases: self.include.databases.clone(),
            include_schemas: self.include.schemas.clone(),
            include_tables: self
                .include
                .tables
                .iter()
                .map(|list| store::StoredTableFilter {
                    database: list.database.clone(),
                    schema: list.schema.clone(),
                    tables: list.tables.clone(),
                })
                .collect(),
            introspection_depth: (self.behaviour.depth != Depth::default())
                .then(|| self.behaviour.depth.slug().to_string()),
            startup_script: Some(self.behaviour.startup_script.clone())
                .filter(|script| !script.trim().is_empty()),
            keep_alive_seconds: self.behaviour.keep_alive,
            auto_reconnect: self.behaviour.auto_reconnect,
            idle_timeout_minutes: self.behaviour.idle_timeout,
            time_zone: server
                .and_then(|server| server.time_zone.clone())
                .or_else(|| external.and_then(|c| c.options.time_zone.clone())),
            driver_properties: server
                .map(|server| server.properties.stored())
                .unwrap_or_default(),
            agent_visible: self.agent_visible && !self.config.session_only_visibility(),
            chat_files: self.chat_files && self.config.lives_with_its_connection(),
            file_grants: if self.agent_visible && self.config.lives_with_its_connection() {
                self.file_grants
                    .iter()
                    .filter(|grant| {
                        grant.tab.is_none_or(|id| {
                            self.session.query_tab(id).is_some_and(|tab| {
                                tab.data_file_hint() == Some(grant.path.as_path())
                                    && match &tab.source {
                                        DataSource::Ready(file) => {
                                            tab.file_shared && file.stamp == grant.stamp
                                        }
                                        DataSource::Checking(_, Some(stamp)) => {
                                            *stamp == grant.stamp
                                        }
                                        _ => false,
                                    }
                            })
                        })
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
            confirmed: self
                .confirmed
                .iter()
                .map(|kind| kind.slug())
                .chain(self.confirmed_stale.then_some(STALE_ROWS))
                .map(str::to_string)
                .collect(),
            // Nothing writes the legacy scalar any more; a buffer's name is a
            // property of its tab now. Kept on the stored shape only so a
            // profile written by an older build still loads with its buffer.
            open_query: None,
            ssm: self.config.ssm().cloned(),
            proxy: self.config.proxy().cloned(),
            kubernetes: self.config.kubernetes().cloned(),
            cloud_sql: self.config.cloud_sql().cloned(),
            open_rows: self.open_rows.iter().take(OPEN_ROWS_CAP).cloned().collect(),
            selected_rows: self
                .selected_rows
                .iter()
                .take(OPEN_ROWS_CAP)
                .cloned()
                .collect(),
            recent_files: self.recent_files.clone(),
            recent_added: self.recent_added.clone(),
            ssh: self.config.ssh().cloned(),
            open_queries: self
                .session
                .queries
                .iter()
                .map(|tab| tab.stored(self.session.active == Tab::Query(tab.id)))
                .collect(),
            open_boards,
            open_objects,
            folders: self
                .shortcuts
                .folders
                .iter()
                .map(|folder| store::StoredFolder {
                    name: folder.name.clone(),
                    members: folder.members.iter().map(stored_member).collect(),
                })
                .collect(),
            pins: self
                .shortcuts
                .pins
                .iter()
                .map(|pin| match pin {
                    Pin::Member(member) => stored_member(member),
                    Pin::Folder(name) => store::StoredShortcut {
                        folder: Some(name.clone()),
                        ..Default::default()
                    },
                })
                .collect(),
            folds: self.folds.clone(),
        }
    }
}

fn stored_member(member: &Member) -> store::StoredShortcut {
    match member {
        Member::Query(name) => store::StoredShortcut {
            query: Some(name.clone()),
            ..Default::default()
        },
        Member::Object(object) => store::StoredShortcut {
            database: object.database.clone(),
            schema: Some(object.schema.clone()),
            name: Some(object.name.clone()),
            kind: Some(object.kind.slug().to_string()),
            ..Default::default()
        },
    }
}

fn restored_member(stored: &store::StoredShortcut) -> Option<Member> {
    if let Some(name) = &stored.query {
        return Some(Member::Query(name.clone()));
    }
    Some(Member::Object(ObjectRef {
        database: stored.database.clone(),
        schema: stored.schema.clone()?,
        name: stored.name.clone()?,
        kind: ObjectKind::from_slug(stored.kind.as_deref()?)?,
    }))
}

fn unique_shortcuts<T: Eq + std::hash::Hash>(
    stored: &[store::StoredShortcut],
    restore: impl Fn(&store::StoredShortcut) -> Option<T>,
) -> Vec<T> {
    let mut items = Vec::with_capacity(stored.len());
    // A small folder costs less to scan than to index.
    if stored.len() <= 32 {
        for item in stored.iter().filter_map(restore) {
            if !items.contains(&item) {
                items.push(item);
            }
        }
        return items;
    }

    // Borrow the restored entries instead of cloning every object name
    // into the index. Release the borrows before compacting the vector.
    items.extend(stored.iter().filter_map(restore));
    let mut seen = HashSet::with_capacity(items.len());
    let keep: Vec<_> = items.iter().map(|item| seen.insert(item)).collect();
    let mut keep = keep.into_iter();
    items.retain(|_| keep.next().expect("one decision per shortcut"));
    items
}

/// A profile's folders and pins as read back, less any entry this build
/// cannot read and any that repeats one before it, which a hand-edited file
/// can hold and the tree cannot: an id may be in it once.
pub(crate) fn restored_shortcuts(
    folders: &[store::StoredFolder],
    pins: &[store::StoredShortcut],
) -> Shortcuts {
    let mut shortcuts = Shortcuts::default();
    // Folder names are unique ignoring case, but a pin must name the
    // folder exactly. Keep the first spelling for both checks.
    let mut names = HashSet::new();
    let mut spellings = HashSet::new();
    for folder in folders {
        let name = folder.name.trim();
        let Ok(key) = folder_name_key(name) else {
            continue;
        };
        if !names.insert(key) {
            continue;
        }
        spellings.insert(name);
        shortcuts.folders.push(Folder {
            name: name.to_string(),
            members: unique_shortcuts(&folder.members, restored_member),
        });
    }
    shortcuts.pins = unique_shortcuts(pins, |stored| match &stored.folder {
        Some(name) if spellings.contains(name.trim()) => Some(Pin::Folder(name.trim().to_string())),
        Some(_) => None,
        None => restored_member(stored).map(Pin::Member),
    });
    shortcuts
}

pub(crate) enum ProfileState {
    Idle,
    Connecting { _attempt: crate::db::ConnectGuard },
    // Boxed: a server profile's `ssh` tunnel made `Connection` far larger than
    // `Failed`'s `String`, and this variant is the one every idle profile pays
    // for.
    Connected(Box<Connection>),
    Failed(String),
}

/// The per-profile view state.
///
/// Separate from `Profile` only because GPUI entities need a `&mut Window` to
/// create, and the connection resolves on a task that has none — so this is
/// built before the spawn and moved in once the connection opens.
pub(crate) struct Session {
    /// The open query buffers, in strip order. Empty when the last one has been
    /// closed; `active` may then name a tab that no longer exists, which every
    /// lookup by id already answers with `None`.
    pub(crate) queries: Vec<QueryTab>,
    pub(crate) objects: Vec<ObjectTab>,
    pub(crate) active: Tab,
    /// The order the strip was last left in, by a drag or by a tab opening at
    /// its end. Chips it does not mention -- every tab restored at launch,
    /// until either happens -- follow it, in their default order.
    pub(crate) tab_order: Vec<TabKey>,
    pub(crate) next_query_id: u64,
    pub(crate) next_object_id: u64,
    /// Object tabs read back from disk, held until the catalog can name them.
    pub(crate) pending_objects: Vec<store::StoredObject>,
    /// What completion has learned about this connection's columns.
    ///
    /// Not in the catalog, deliberately: fetching every column of every
    /// relation at connect is unbounded work for a database nobody has asked a
    /// question about yet. A relation lands here the first time a statement
    /// names it, so what is held is bounded by what was written.
    pub(crate) completion_columns: completion::ColumnCaches,
    /// What every editor on this connection completes from, as
    /// `Workspace::install_completions` last built it. Kept for a filter bar
    /// turned raw after that, which completes from the same one, over its own
    /// database's columns.
    pub(crate) completions: Option<Rc<completion::SchemaCompletions>>,
    pub(crate) explorer_filter: Entity<InputState>,
    pub(crate) explorer_tree: Entity<TreeState>,
    pub(crate) explorer_leaves: Arc<HashMap<String, ExplorerLeaf>>,
    /// The matched characters of each row's name, by tree item id, as
    /// [`crate::explorer::ExplorerTree::highlights`] built them.
    pub(crate) explorer_highlights: Arc<HashMap<String, Vec<Range<usize>>>>,
    pub(crate) explorer_shortcuts: Arc<HashMap<String, Shortcut>>,
    /// What each category row's objects add up to on disk, by tree item id,
    /// as [`crate::explorer::ExplorerTree::category_sizes`] built them.
    pub(crate) explorer_category_sizes: Arc<HashMap<String, u64>>,
    /// `cmd+enter` reaches the workspace only through the focused element's
    /// dispatch path, so an unfocused editor makes the primary keystroke dead.
    pub(crate) editor_needs_focus: bool,
    /// The relation tabs whose filter bars [`Self::put_back`] restored, each
    /// with the value boxes no longer drawn, for
    /// [`Workspace::settle_put_back_bars`] to finish.
    pub(crate) bars_put_back: Vec<(u64, Vec<Entity<EditorState>>)>,
    /// The view switch can hold focus before the JSON editor has ever opened,
    /// and the Map view holds it while the map, which takes no keys, is shown.
    pub(crate) view_focus: gpui::FocusHandle,
    /// Includes the key picker and read-only grid even if a rerun replaces
    /// the grid before the next frame can restore the editor's focus.
    pub(crate) comparison_focus: gpui::FocusHandle,
    /// Every query file this profile has, open in a tab or not: what the
    /// sidebar's Files group and the palette list.
    pub(crate) saved_queries: Vec<String>,
    /// Where those files are, resolved as a file tab's path is, so a tab on
    /// one can be told by its path.
    pub(crate) query_directory: PathBuf,
    /// The statements this profile has run, newest first, each with what is
    /// known of its last run. Held rather than read off disk when the palette
    /// opens, for the reason `saved_queries` is: the list is wanted while a
    /// list is being built, which is a frame.
    pub(crate) history: Vec<store::HistoryEntry>,
    /// The page in front, and where to jump to once it is typed over: see
    /// `sync_page_input`. One field for the window, because only the relation
    /// in front can be paged.
    pub(crate) page_input: Entity<InputState>,
    /// The page last written into `page_input`, to tell a page that moved
    /// from one that is being typed over.
    pub(crate) page_shown: usize,
    /// The saved query the delete dialog is asking about.
    pub(crate) pending_delete: Option<PendingDelete>,
    /// The sidebar row a saved query is being renamed in.
    pub(crate) query_rename: Option<QueryRename>,
    /// The same hazard as `editor_needs_focus`, for the row's field.
    pub(crate) query_rename_needs_focus: bool,
    /// The tab a close is asking about, because it holds cell edits nobody
    /// has applied.
    pub(crate) pending_discard: Option<PendingDiscard>,
    pub(crate) pending_overwrite: Option<PendingOverwrite>,
    /// The recent file found gone when its Files row was opened, while the
    /// question whether to leave it off the list is up.
    pub(crate) pending_forget: Option<PathBuf>,
    /// An action a landed row send released, waiting for render, which has the
    /// `Window` its handler needs (`Workspace::resume_released`).
    pub(crate) resume_after: Option<(Tab, AfterEdits)>,
    /// The question turning auto-commit back on asks while a transaction is
    /// open: commit it, roll it back, or leave it.
    pub(crate) auto_commit_prompt: Option<AutoCommitPrompt>,
    /// The tab the Auto dialog's COMMIT or ROLLBACK is running in. Auto is
    /// read only once that statement lands, because the switch is not
    /// allowed to say Auto over a transaction the server still holds.
    pub(crate) auto_after_end: Option<Tab>,
    /// The tab Manual's opening `BEGIN` is running in. The switch reads
    /// Manual from the moment it is sent; should a Cancel drop it unsent, no
    /// transaction opened and the switch goes back to Auto when it lands.
    pub(crate) manual_after_begin: Option<Tab>,
    pub(crate) notice: Option<String>,
    // Remember the exact rendered notice so clearing it does not depend on word order.
    pub(crate) draft_refusal: Option<String>,
    /// What a statement's run cost beyond its result (`QueryResult::notice`),
    /// said only while the tab it ran on is in front, under any `notice`.
    pub(crate) tab_notice: Option<(Tab, String)>,
    /// The generated batch a relation tab is showing before it runs. That tab
    /// has no buffer to put SQL in, so the modal is where the statement is on
    /// screen — and nothing runs until Run.
    pub(crate) apply_review: Option<ApplyReview>,
    /// The tabs whose review was closed while their batch was still out, one
    /// entry each, cleared by that tab's own landing. Such a grid takes no
    /// edit until its run lands: the success that clears the draft would drop
    /// one staged meanwhile unsaid. One per tab, since another tab's review
    /// can be opened, run and closed while the first is still out.
    pub(crate) draft_out: Vec<Tab>,
    /// The "Insert" form a preview tab is filling in. Beside `apply_review`
    /// because the two are halves of one flow: the form collects, the review
    /// shows the statement it generated, and only Run sends it.
    pub(crate) insert_form: Option<InsertForm>,
    /// The larger editors open on text and JSON values, one to a tab.
    pub(crate) text_editors: Vec<TextEditor>,
    /// The Import Rows dialog, over the whole workspace while this profile is
    /// in front. Tied to no tab: the table need not be open.
    pub(crate) import_rows: Option<ImportDialog>,
    /// The statement the mode check stopped, held until the user answers.
    pub(crate) pending_run: Option<PendingRun>,
    /// An export asked for over rows that are not the whole result, held
    /// until the user says which rows it writes.
    pub(crate) pending_export: Option<PendingExport>,
    /// A file name whose extension names another format than the one being
    /// written, held until the user says to save it anyway or to choose again.
    pub(crate) pending_extension: Option<ExtensionWarning>,
    /// The tables, structure and rows a schema export is being chosen over.
    pub(crate) schema_export: Option<SchemaExportDialog>,
    /// Numbered across opens, so a read the dialog it was for has closed
    /// before landing is not taken for the reopened one's.
    pub(crate) last_schema_export: u64,
    /// The export of every row this connection is running, at most one.
    pub(crate) exporting: Option<Exporting>,
    pub(crate) native_job: Option<NativeJob>,
    /// The restore outcome and the exact notice currently showing it.
    /// A later user action can clear or replace the notice at any time.
    restore_notice: Option<(String, String)>,
    /// The query tab whose queue stopped on a failed statement, held until
    /// the user says whether the rest of it still runs. Nothing after the
    /// failure is sent from here without an explicit Continue.
    pub(crate) queue_failure: Option<Tab>,
    /// Query tabs whose queue had more to send when a statement landed with
    /// another connection in front, each with the generation it ran on. The
    /// next is sent once this connection is in front again on that
    /// generation; a connection opened since has none of what the first
    /// statements left on the session, so the rest is not run there.
    pub(crate) parked: Vec<(Tab, u64)>,
    /// The restored read confirmed on an idle profile, held for its reconnect.
    pub(crate) refresh_on_connect: Option<ParkedRefresh>,
    /// The edit held until the user accepts that a restored grid's rows may
    /// be stale.
    pub(crate) stale_edit: Option<StaleEdit>,
    /// The structure request each relation tab is waiting on, by tab id.
    ///
    /// A refresh asks for the definition again, and nothing stops a second
    /// refresh starting while the first is in flight -- the engine reads the
    /// catalog in several queries, so the older request can finish last and
    /// put the older definition back. A completion that is not the newest
    /// issued for its tab is dropped.
    pub(crate) structure_requests: HashMap<u64, u64>,
    pub(crate) last_structure_request: u64,
}

pub(crate) struct ParkedRefresh {
    pub(crate) query: u64,
    pub(crate) index: Option<usize>,
    pub(crate) sql: String,
    pub(crate) binding: Option<Binding>,
    pub(crate) revision: (u64, u64),
}

/// What a verified apply is refused with while a transaction the user opened
/// is open on the connection, at review and at Run alike: the apply opens and
/// ends a transaction of its own, and its `BEGIN` and `COMMIT` would end the
/// user's (MySQL and MariaDB commit it at the `START TRANSACTION`).
pub(crate) fn apply_in_transaction() -> &'static str {
    crate::i18n::t("session.apply_in_transaction")
}

/// Why a review written to join the user's transaction is not run once that
/// transaction has ended ([`ApplyReview::joining`]).
pub(crate) fn joining_ended_refusal() -> &'static str {
    crate::i18n::t("session.joining_ended_refusal")
}

/// A generated statement waiting to be read and run.
pub(crate) struct ApplyReview {
    /// The tab the edits came from, so the modal is shown over that surface
    /// and a run cannot land in another tab's grid.
    pub(crate) tab: Tab,
    /// What this panel is confirming. An `UPDATE` batch and an `INSERT` both
    /// arrive here, and a panel calling either of them "Apply edits" would be
    /// the confirmation lying about what it confirms.
    pub(crate) title: &'static str,
    pub(crate) sql: String,
    /// What the engine adds about running `sql`, one paragraph each.
    pub(crate) notes: Vec<String>,
    /// What the last run of `sql` came to when it failed or was refused,
    /// drawn where the statement is. Cleared when it runs again.
    pub(crate) error: Option<String>,
    /// Whether `sql` is the grid's draft, which a successful run clears. An
    /// `INSERT` or a `DELETE` of the New row form or Delete row sends none of it.
    pub(crate) edits: bool,
    /// What a run of `sql` is verified against, when its target verifies an
    /// apply (`Target::verifies_applies`). Kept for as long as the review is
    /// open, since a refusal leaves it open and the next Run verifies again.
    pub(crate) verify: Option<Verification>,
    /// The profile generation its last Run went out on. A reconnect since
    /// means that run's landing will be dropped, so the review may close.
    pub(crate) ran_on: Option<u64>,
    /// `sql` was written without brackets of its own, to join the user's
    /// transaction open when it was written (`sql::update_batch_joining`).
    /// Run refuses it once that transaction has ended: each statement would
    /// then commit on its own, and a failure part way would leave some of
    /// the edits applied.
    pub(crate) joining: bool,
    /// The Show Grants editor's changes: run batch by batch on sessions of
    /// their own, each database's on that database's, never through the tab
    /// the review is drawn over.
    pub(crate) grants: Option<GrantRun>,
}

/// A grant review's statements and where its run stands.
pub(crate) struct GrantRun {
    /// One per database, in the order they run; each passed
    /// `sql::is_generated_grant_change` as it was written.
    pub(crate) batches: Vec<crate::db::roles::GrantBatch>,
    /// The Show Grants dialog it was written from, read again once it ran.
    pub(crate) request: u64,
    /// The profile generation and own database the batches were written
    /// under: a batch for the own database names none, so after a reconnect
    /// or a switch it would run somewhere the review did not show.
    pub(crate) written_on: (u64, Option<String>),
    /// The run out, by its Cancel, while one is: a second Run waits for it.
    pub(crate) running: Option<crate::db::CancelToken>,
    /// A Cancel was sent to it.
    pub(crate) cancelling: bool,
}

/// The rows a reviewed draft was written from, as they were fetched: one step
/// for each statement of the batch, in the order the batch holds them, built
/// when the review is written and handed to the apply with the run.
#[derive(Clone)]
pub(crate) struct Verification {
    pub(crate) steps: Vec<crate::db::VerifiedStep>,
    /// What each step's row is called in what the apply says of it, `rows[i]`
    /// for step `i`: the key's `name = value` terms, or `added row N`.
    pub(crate) rows: Vec<String>,
    /// The draft row each step was written for, by what names it, `identities[i]`
    /// for step `i` (`ResultGrid::draft_identities`). Empty for the one step of
    /// a Row send or a form, whose failure applies nothing.
    pub(crate) identities: Vec<crate::result_grid::StepRow>,
    /// Whether the steps are the grid's draft, so the ones an ordered apply
    /// wrote before it stopped are said to have left it. Not for a Delete row
    /// over selected rows, whose view holds no draft.
    pub(crate) leaves_draft: bool,
}

impl ApplyReview {
    /// Whether this review was written from `tab`'s rows: the one tab it is
    /// drawn over, and the one grid whose edits it holds up.
    pub(crate) fn covers(&self, tab: Tab) -> bool {
        self.tab == tab
    }
}

/// What a new review from `from` does about the session's one review slot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReviewSlot {
    Free,
    /// `from`'s own review is on screen, and the new one is its newer
    /// statement: what `cmd+s` regenerates from the same pending edits.
    Replace,
    /// `from`'s own review is on screen and stays.
    Refuse,
    /// Another tab's review, out of sight behind `from`, to be brought forward.
    JumpTo(Tab),
    /// Held by a tab no longer open. Nothing can bring it forward, so it is
    /// put away and the slot is free.
    Stale,
}

impl ReviewSlot {
    pub(crate) fn for_review_from(
        held: Option<&ApplyReview>,
        from: Tab,
        replaces_own: bool,
        is_open: impl FnOnce(Tab) -> bool,
    ) -> Self {
        match held {
            None => Self::Free,
            Some(review) if review.covers(from) && replaces_own => Self::Replace,
            Some(review) if review.covers(from) => Self::Refuse,
            Some(review) if is_open(review.tab) => Self::JumpTo(review.tab),
            Some(_) => Self::Stale,
        }
    }
}

/// Whether `slot` holds a review written from `grid`'s rows, which an edit
/// to that grid would leave describing something it no longer holds.
pub(crate) fn review_holds_up(slot: Option<&ApplyReview>, grid: Tab) -> bool {
    slot.is_some_and(|review| review.covers(grid))
}

/// Whether an edit may be staged into `owner`'s grid. Asked of the tab whose
/// grid it is, not the tab in front: a row panel's blur lands on its own
/// grid after another tab has been brought forward.
pub(crate) fn may_stage_into(slot: Option<&ApplyReview>, importing: bool, owner: Tab) -> bool {
    !importing && !review_holds_up(slot, owner)
}

/// Put away the new-row form and the review `tab` had open.
pub(crate) fn forget_tab(
    form: &mut Option<InsertForm>,
    review: &mut Option<ApplyReview>,
    tab: Tab,
) {
    form.take_if(|open| open.tab == tab);
    drop_review_of(review, tab);
}

/// Put away the review written from `tab`'s rows, leaving another tab's be.
pub(crate) fn drop_review_of(slot: &mut Option<ApplyReview>, tab: Tab) {
    slot.take_if(|review| review.covers(tab));
}

/// The row a table has not got yet, one field per column (spec §4).
///
/// Insertion needs a schema and a table and no primary key, so this is offered
/// on relations the grid refuses to edit.
pub(crate) struct InsertForm {
    pub(crate) tab: Tab,
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) fields: Vec<InsertField>,
    /// The field with the keyboard, as the last frame found it.
    pub(crate) typing: Option<usize>,
}

pub(crate) struct InsertField {
    pub(crate) column: String,
    pub(crate) data_type: String,
    /// Of several lines, for the values that have them. Enter breaks none,
    /// Shift-Enter does.
    pub(crate) input: Entity<TextareaState>,
    /// The `NULL` chip is on. Exclusive with `touched`: whichever happened
    /// last wins, and NULL clears the box.
    pub(crate) nulled: bool,
    /// Typed into since the last DEFAULT or NULL, so the text is sent even
    /// when empty. The reason `insert_value` answers three ways rather than
    /// two.
    pub(crate) touched: bool,
    /// `Engine::new_row_sends_empty`: whether an emptied field is `''` or left
    /// out.
    pub(crate) sends_empty: bool,
    /// The values offered under the field, where the column has any.
    pub(crate) choices: Option<crate::choices::Choices>,
    /// The calendar and time field under it, where the column holds dates or
    /// times.
    pub(crate) date_card: Option<Entity<crate::date_card::DateCard>>,
}

impl InsertField {
    /// What the text editor opens the field as. Not where a list is offered:
    /// a value of those has nothing to edit.
    pub(crate) fn text_kind(&self, engine: Engine) -> Option<TextKind> {
        engine
            .text_kind(&self.data_type)
            .filter(|_| self.choices.is_none())
    }
}

/// A catalog a database switch kept, with the configuration the switch
/// reconnects with. Only that connection may put it back: an edit made while
/// it opens can point the profile at another server, whose catalog this is
/// not.
pub(crate) struct KeptCatalog {
    pub(crate) config: ConnectionConfig,
    pub(crate) catalog: Catalog,
    pub(crate) routines: Routines,
}

/// Rows on their way into a table.
pub(crate) struct ImportDialog {
    /// The database the table is in, `None` for the connection's own: the
    /// columns are read, and the rows written, on that database's session.
    pub(crate) database: Option<String>,
    pub(crate) schema: String,
    pub(crate) table: String,
    /// The table's columns, read for the dialog alone.
    pub(crate) structure: StructureState,
    pub(crate) source: ImportSource,
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) options: import_rows::Options,
    pub(crate) mappings: Vec<import_rows::Mapping>,
    pub(crate) prepared: Option<Result<Arc<import_rows::Prepared>, String>>,
    pub(crate) plan: Option<Arc<import_rows::Plan>>,
    /// Bumped by every recheck, so only the newest one's answer lands.
    pub(crate) checks: u64,
    pub(crate) checking: bool,
    pub(crate) phase: ImportPhase,
    pub(crate) error: Option<String>,
    /// Rows a failed run of this file committed before it stopped. Running it
    /// again would send them twice.
    pub(crate) committed: usize,
    pub(crate) inputs: ImportInputs,
    pub(crate) preview: Entity<TableState<crate::workspace::PreviewGrid>>,
    pub(crate) sql: Entity<EditorState>,
    /// Set when a check lands: the SQL view needs a window to take the new
    /// statement, and a landing has none, so the next render writes it.
    pub(crate) sql_stale: bool,
    pub(crate) showing_sql: bool,
    /// The first file row the preview shows.
    pub(crate) preview_start: usize,
    /// The problem the footer's arrows are on.
    pub(crate) problem_at: usize,
    /// The file column a jump or the "Map a column" link pointed at.
    pub(crate) focused_mapping: Option<usize>,
    pub(crate) mapping_scroll: gpui::ScrollHandle,
}

impl ImportDialog {
    /// The table as the dialog names it: with its database when that is not
    /// the connection's own, where `public.t` of two databases would read the
    /// same.
    pub(crate) fn target_name(&self) -> String {
        match &self.database {
            Some(database) => format!("{database}.{}.{}", self.schema, self.table),
            None => format!("{}.{}", self.schema, self.table),
        }
    }

    /// Where the import runs: on the session of its table's database, when
    /// that is not the connection's own.
    pub(crate) fn binding(&self) -> Option<Binding> {
        self.database.clone().map(|database| Binding {
            database,
            schema: None,
        })
    }
}

/// Where an import's rows were read from.
pub(crate) enum ImportSource {
    File(PathBuf),
    /// With the values a paste could not read back as their own types,
    /// which hold the import up while the rows are read as JSON.
    Clipboard(Vec<import_rows::Problem>),
}

impl ImportSource {
    pub(crate) fn name(&self) -> String {
        match self {
            Self::File(path) => path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
            Self::Clipboard(_) => crate::i18n::t("session.clipboard").into(),
        }
    }
}

/// The import options typed rather than picked.
pub(crate) struct ImportInputs {
    pub(crate) delimiter: Entity<InputState>,
    pub(crate) skip_lines: Entity<InputState>,
    pub(crate) null_word: Entity<InputState>,
    pub(crate) booleans: Entity<InputState>,
}

// At most one per session: boxing the run saves nothing worth an indirection.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ImportPhase {
    Editing,
    Running {
        plan: Arc<import_rows::Plan>,
        run: import_rows::Run,
        /// `None` while the import's own session is still opening.
        connection: Option<Connection>,
        cancel: CancelToken,
        started: std::time::Instant,
        cancelling: bool,
    },
}

/// What an empty box says will be sent. An emptied field is an empty string
/// only where the engine writes one; elsewhere it is left out after all.
pub(crate) fn insert_placeholder(nulled: bool, touched: bool, sends_empty: bool) -> &'static str {
    match (nulled, touched && sends_empty) {
        (true, _) => "NULL",
        (false, true) => crate::i18n::t("session.empty_string"),
        (false, false) => "DEFAULT",
    }
}

/// Whether the statement leaves the column out, so it keeps its default:
/// what the DEFAULT chip shows.
pub(crate) fn insert_left_out(nulled: bool, touched: bool, sends_empty: bool, typed: &str) -> bool {
    !nulled && (!touched || (!sends_empty && typed.is_empty()))
}

/// What one field contributes to the `INSERT`. The outer `None` is a column
/// left out of the statement entirely, so the server's default applies; the
/// inner `None` is a `NULL` the user asked for.
///
/// Three answers and not two: a field nobody touched and a field deliberately
/// emptied are different intents, and collapsing them would make `''`
/// unreachable from the form for every text column in the database.
pub(crate) fn insert_value(nulled: bool, touched: bool, typed: &str) -> Option<Option<String>> {
    match (nulled, touched) {
        (true, _) => Some(None),
        (false, true) => Some(Some(typed.to_string())),
        (false, false) => None,
    }
}

/// Everything `execute_and_then` needs to run a statement it was stopped from
/// running.
pub(crate) struct Resume {
    pub(crate) sql: String,
    pub(crate) tab: Tab,
    pub(crate) refresh: Option<Refresh>,
    pub(crate) keep_rows: bool,
    pub(crate) explain: Option<ExplainMode>,
}

/// The statement the mode check stopped, held until the user answers. Nothing
/// runs from here without an explicit Run.
pub(crate) struct PendingRun {
    /// `None` when the mode refused an inline edit rather than a statement --
    /// there is nothing to resume, and the dialog offers only the mode change.
    pub(crate) resume: Option<Resume>,
    pub(crate) verdict: Verdict,
    /// The "don't ask again" tick, shown by the Confirm shape and, as the
    /// app-wide opt-in to run what dbdelve cannot parse, by RunOnce.
    pub(crate) dont_ask: bool,
    /// The mode refused a grid cell's commit, whose input waits open behind
    /// the prompt: raising the mode carries the commit through.
    pub(crate) commit_cell: bool,
    /// The mode refused the text editor's save, whose text waits in it.
    pub(crate) save_text: bool,
    /// Raised by `execute_own`, so `Settings::run_unreadable` applies to it.
    pub(crate) own_run: bool,
}

/// Export over a grid holding less than its result, waiting on the dialog
/// that asks whether to write the rows shown.
pub(crate) struct PendingExport {
    pub(crate) format: crate::export::ExportFormat,
    /// The tab it was asked over.
    pub(crate) tab: Tab,
    pub(crate) showing: usize,
    /// The rows it speaks of (`ResultGrid::rows_id`): a batch can bring
    /// another result to the front before the answer.
    pub(crate) rows_id: u64,
    /// What the tab is showing, in the dialog's words.
    pub(crate) situation: String,
    pub(crate) to: ExportTo,
}

impl PendingExport {
    /// Whether the dialog offers every row beside the rows shown.
    pub(crate) fn offers_every_row(&self) -> bool {
        matches!(self.to, ExportTo::File { every_row: Ok(_) })
    }
}

/// Where a [`PendingExport`] writes.
pub(crate) enum ExportTo {
    File {
        /// What Export All Rows runs, or why it is not offered.
        every_row: Result<Refetch, &'static str>,
    },
    /// Never every row: fetched again they would be held in memory whole,
    /// past the row limit that bounds it.
    Clipboard {
        /// What the user can do to get the rest.
        remedy: &'static str,
    },
}

/// What an export does once it has a path to write to.
pub(crate) type AfterPath = Box<
    dyn FnOnce(
        &mut crate::workspace::Workspace,
        std::path::PathBuf,
        &mut Context<crate::workspace::Workspace>,
    ),
>;

/// A save panel's answer whose extension names `named` while `format` is
/// being written, waiting on the warning that offers "Save anyway" and "Go
/// back".
pub(crate) struct ExtensionWarning {
    pub(crate) format: crate::export::ExportFormat,
    pub(crate) named: crate::export::ExportFormat,
    pub(crate) engine: Engine,
    pub(crate) path: std::path::PathBuf,
    /// What writing the file is, once its name is settled.
    pub(crate) then: AfterPath,
}

/// The statement an export of every row runs: a query tab's as the user
/// typed it, or a relation tab's regenerated without its limit.
#[derive(Clone)]
pub(crate) struct Refetch {
    pub(crate) sql: String,
    pub(crate) generated: bool,
    /// The database a relation tab of another database fetches from, which
    /// the connection of its own is opened on; `None` for the profile's own.
    pub(crate) binding: Option<Binding>,
}

pub(crate) struct NativeJob {
    pub(crate) tool: crate::db::NativeTool,
    pub(crate) cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for NativeJob {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// An export of every row, running on a connection of its own.
pub(crate) struct Exporting {
    /// The file's name, for the notice that refuses to close the connection
    /// while the export runs.
    pub(crate) file: String,
    /// What the status bar says it is written as.
    pub(crate) format: crate::export::ExportFormat,
    pub(crate) started: std::time::Instant,
    pub(crate) progress: Arc<ExportProgress>,
}

/// What the export's writer and the status bar share.
#[derive(Default)]
pub(crate) struct ExportProgress {
    pub(crate) rows: std::sync::atomic::AtomicUsize,
    pub(crate) cancelled: std::sync::atomic::AtomicBool,
}

/// The `confirmed` slug that silences [`StaleEdit`]'s prompt.
pub(crate) const STALE_ROWS: &str = "stale-rows";

/// An edit on a restored grid, stopped until the user answers whether to edit
/// rows fetched in an earlier session.
pub(crate) struct StaleEdit {
    /// The edit to carry on with, or `None` when the prompt was opened from
    /// the status bar only to refresh, with no edit waiting.
    pub(crate) resume: Option<StaleResume>,
    pub(crate) dont_ask: bool,
}

#[derive(Clone)]
pub(crate) enum StaleResume {
    Open,
    /// The cell as well as the value: the row panel stages into cells other
    /// than the active one.
    Stage((usize, usize), NewValue),
    /// The text editor on a cell, from the row panel's field or the grid's.
    Text {
        cell: (usize, usize),
        panel: bool,
    },
    Delete,
    NewRow,
}

impl Session {
    /// What a raw filter bar on `schema`'s `relation` completes from, `database`
    /// being the one its tab is on: nothing until the catalog has loaded, and
    /// nothing on an engine whose raw filter is not one the schema can complete.
    pub(crate) fn filter_completions(
        &self,
        engine: Engine,
        database: Option<&str>,
        schema: &str,
        relation: &str,
    ) -> Option<Rc<dyn CompletionProvider>> {
        let own = self.completions.clone()?;
        let completions = match database {
            Some(name) => Rc::new(own.over(name, self.completion_columns.of(database))),
            None => own,
        };
        let provider = completion::FilterCompletions::new(
            engine.syntax(),
            completions,
            (schema.to_string(), relation.to_string()),
        )?;
        Some(Rc::new(provider))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: String,
        stored_queries: Vec<store::StoredQueryTab>,
        stored_next_query_id: u64,
        pending_objects: Vec<store::StoredObject>,
        engine: Engine,
        sorting: Sorting,
        row_limit: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let explorer_filter =
            cx.new(|cx| InputState::new(window, cx).placeholder(crate::i18n::t("session.filter")));
        cx.subscribe(&explorer_filter, {
            let id = id.clone();
            move |workspace, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    workspace.refresh_explorer(&id, cx);
                }
            }
        })
        .detach();

        let explorer_tree = cx.new(|cx| TreeState::new(cx));
        cx.subscribe(&explorer_tree, {
            let id = id.clone();
            move |workspace, tree, event: &TreeEvent, cx| {
                workspace.remember_fold(&id, &tree, event, cx);
                // A schema listed unread is read when its row opens.
                if let TreeEvent::Expanded(row) = event
                    && let Some(schema) = crate::explorer::schema_row_name(row)
                {
                    workspace.read_schema(&id, schema, cx);
                }
            }
        })
        .detach();

        let page_input = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe(
            &page_input,
            |workspace, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => workspace.go_to_page(cx),
                // A page typed and abandoned goes back to the one in front.
                InputEvent::Blur => cx.notify(),
                _ => {}
            },
        )
        .detach();

        let saved_queries = store::saved_queries(&id);
        let query_directory = sql_file::canonical(&store::query_directory(&id).unwrap_or_default());
        let stored_queries = adopted(stored_queries, &query_directory);
        // No tab is a state a profile can be in: closing the last one leaves
        // the strip empty, and it comes back empty.
        let active = stored_queries
            .iter()
            .find(|stored| stored.active)
            .or(stored_queries.first())
            .map_or(0, |stored| stored.id);
        let next_query_id = next_query_id(stored_next_query_id, &stored_queries);

        let mut notice = None;
        let queries = stored_queries
            .iter()
            .map(|stored| {
                let (tab, failure) =
                    QueryTab::restore(&id, stored, engine, sorting.clone(), row_limit, window, cx);
                notice = notice.take().or(failure);
                tab
            })
            .collect();

        Self {
            queries,
            objects: Vec::new(),
            active: Tab::Query(active),
            tab_order: Vec::new(),
            next_query_id,
            next_object_id: 0,
            pending_objects,
            completion_columns: completion::ColumnCaches::default(),
            completions: None,
            explorer_filter,
            explorer_tree,
            explorer_leaves: Arc::new(HashMap::new()),
            explorer_highlights: Arc::new(HashMap::new()),
            explorer_shortcuts: Arc::new(HashMap::new()),
            explorer_category_sizes: Arc::new(HashMap::new()),
            editor_needs_focus: true,
            bars_put_back: Vec::new(),
            view_focus: cx.focus_handle(),
            comparison_focus: cx.focus_handle(),
            saved_queries,
            query_directory,
            history: store::history(&id),
            page_input,
            page_shown: 0,
            pending_delete: None,
            query_rename: None,
            query_rename_needs_focus: false,
            pending_discard: None,
            pending_overwrite: None,
            pending_forget: None,
            resume_after: None,
            auto_commit_prompt: None,
            auto_after_end: None,
            manual_after_begin: None,
            notice,
            draft_refusal: None,
            tab_notice: None,
            apply_review: None,
            draft_out: Vec::new(),
            insert_form: None,
            text_editors: Vec::new(),
            import_rows: None,
            pending_run: None,
            pending_export: None,
            pending_extension: None,
            schema_export: None,
            last_schema_export: 0,
            exporting: None,
            native_job: None,
            restore_notice: None,
            queue_failure: None,
            parked: Vec::new(),
            refresh_on_connect: None,
            stale_edit: None,
            structure_requests: HashMap::new(),
            last_structure_request: 0,
        }
    }

    pub(crate) fn report_restore(&mut self, outcome: String) {
        self.restore_notice = Some((outcome.clone(), outcome.clone()));
        self.notice = Some(outcome);
    }

    /// Parallel metadata reads can fail independently. Keep the restore
    /// outcome alongside the latest error, without reviving a dismissed notice.
    pub(crate) fn metadata_error(&mut self, error: String) {
        if let Some((outcome, displayed)) = &mut self.restore_notice
            && self.notice.as_ref() == Some(displayed)
        {
            *displayed = crate::i18n::tf(
                "session.metadata_refresh_failed",
                &[("outcome", &outcome), ("error", &error)],
            );
            self.notice = Some(displayed.clone());
        } else {
            self.restore_notice = None;
            self.notice = Some(error);
        }
    }

    /// The status bar's notice: the session's, or else one about the tab in
    /// front.
    pub(crate) fn shown_notice(&self) -> Option<&str> {
        self.notice.as_deref().or_else(|| {
            self.tab_notice
                .as_ref()
                .filter(|(tab, _)| *tab == self.active)
                .map(|(_, notice)| notice.as_str())
        })
    }

    /// Says what became of an edit send that failed or was refused, where the
    /// statement is: in the review when one covers `tab`, otherwise in the
    /// tab's notice, beside the statement appended to its buffer.
    pub(crate) fn edit_failed(&mut self, tab: Tab, message: String) {
        match self
            .apply_review
            .as_mut()
            .filter(|review| review.covers(tab))
        {
            Some(review) => review.error = Some(message),
            None => self.tab_notice = Some((tab, message)),
        }
    }

    pub(crate) fn query_tab(&self, id: u64) -> Option<&QueryTab> {
        self.queries.iter().find(|tab| tab.id == id)
    }

    pub(crate) fn query_tab_mut(&mut self, id: u64) -> Option<&mut QueryTab> {
        self.queries.iter_mut().find(|tab| tab.id == id)
    }

    /// Bring `tab`'s results pane back, for an answer written into it or a
    /// command that acts on what it shows: neither may happen out of sight.
    pub(crate) fn reveal_results(&mut self, tab: Tab) {
        if let Tab::Query(id) = tab
            && let Some(query) = self.query_tab_mut(id)
        {
            query.results_hidden = false;
        }
    }

    /// Whether `tab` is a query tab bound to a database, whose statements run
    /// on that database's session and never beside one another.
    pub(crate) fn is_bound(&self, tab: Tab) -> bool {
        matches!(tab, Tab::Query(id) if self.query_tab(id).is_some_and(|tab| tab.binding.is_some()))
    }

    /// Put away the new-row form and the review a closed tab, query or
    /// object, had open. Left in place, a form holds its inputs alive for
    /// nothing, a query tab's id is handed to the next buffer, which would
    /// find both, and a review holds the session's one slot with no tab left
    /// to bring it forward from.
    pub(crate) fn forget(&mut self, tab: Tab) {
        forget_tab(&mut self.insert_form, &mut self.apply_review, tab);
        self.close_text_editor(tab);
    }

    /// Whether a text editor on `tab`, or on any tab, holds text not saved.
    pub(crate) fn has_unsaved_text(&self, tab: Option<Tab>, cx: &App) -> bool {
        self.text_editors
            .iter()
            .any(|open| tab.is_none_or(|tab| open.tab == tab) && open.is_unsaved(cx))
    }

    pub(crate) fn close_text_editor(&mut self, tab: Tab) {
        self.text_editors.retain(|open| open.tab != tab);
    }

    pub(crate) fn apply_review_covers(&self, tab: Tab) -> bool {
        review_holds_up(self.apply_review.as_ref(), tab)
    }

    /// Asked of the tab whose grid is being edited, which a blur can make a
    /// tab other than the active one.
    pub(crate) fn may_stage_into(&self, owner: Tab) -> bool {
        !self.draft_out.contains(&owner)
            && may_stage_into(
                self.apply_review.as_ref(),
                self.import_rows.is_some(),
                owner,
            )
    }

    /// Tree mode draws the key list in place of the grid, which stays mounted
    /// for its focus: a gesture aimed at the grid would land on a cell nobody
    /// sees. The row panel stays drawn beside the tree, so it still edits.
    pub(crate) fn shows_key_tree(&self, tab: Tab) -> bool {
        let Tab::Object(id) = tab else {
            return false;
        };
        self.objects.iter().any(|object| {
            object.id == id
                && matches!(&object.body, ObjectBody::Relation { key_tree, .. } if key_tree.enabled)
        })
    }

    pub(crate) fn review_slot(&self, from: Tab, replaces_own: bool) -> ReviewSlot {
        ReviewSlot::for_review_from(self.apply_review.as_ref(), from, replaces_own, |tab| {
            self.is_open(tab)
        })
    }

    pub(crate) fn is_open(&self, tab: Tab) -> bool {
        match tab {
            Tab::Query(id) => self.query_tab(id).is_some(),
            Tab::Object(id) => self.objects.iter().any(|object| object.id == id),
        }
    }

    /// Undoes what an action that is not going ahead changed before it asked:
    /// a filter bar the user edited goes back to what it was. Every way a
    /// parked [`AfterEdits`] can be dropped ends here, so the bars never show
    /// a filter that did not run.
    pub(crate) fn put_back(&mut self, tab: Tab, then: AfterEdits) {
        if let (Tab::Object(id), AfterEdits::Filter { before: Some(rows) }) = (tab, then)
            && let Some(ObjectBody::Relation { filters, .. }) = self
                .objects
                .iter_mut()
                .find(|tab| tab.id == id)
                .map(|tab| &mut tab.body)
        {
            let replaced = std::mem::replace(filters, rows);
            let gone = replaced
                .into_iter()
                .map(|bar| bar.value)
                .filter(|value| {
                    !(filters.iter()).any(|bar| bar.value == *value && bar.shows_value())
                })
                .collect();
            self.bars_put_back.push((id, gone));
        }
    }

    /// Holds `then` for render to carry out once a landed send has released
    /// it. One slot: an action already waiting is the user's own, and this
    /// one is put back instead.
    pub(crate) fn park_resume(&mut self, tab: Tab, then: AfterEdits) {
        match self.resume_after {
            Some(_) => self.put_back(tab, then),
            None => self.resume_after = Some((tab, then)),
        }
    }

    /// Owes relation tab `id` a read of its rows on its next visit, for rows
    /// that no longer say what the server holds.
    pub(crate) fn mark_stale(&mut self, id: u64) {
        if let Some(ObjectBody::Relation { stale, .. }) = self
            .objects
            .iter_mut()
            .find(|tab| tab.id == id)
            .map(|tab| &mut tab.body)
        {
            *stale = true;
        }
    }

    pub(crate) fn drop_apply_review_of(&mut self, tab: Tab) {
        drop_review_of(&mut self.apply_review, tab);
    }

    /// The query buffer in front, or `None` when an object tab is.
    pub(crate) fn active_query_tab(&self) -> Option<&QueryTab> {
        match self.active {
            Tab::Query(id) => self.query_tab(id),
            Tab::Object(_) => None,
        }
    }

    /// Every chip the strip draws, left to right: the dragged order first,
    /// then anything newer than it in the default one.
    pub(crate) fn strip_order(&self) -> Vec<TabKey> {
        strip_order(self.default_chips(), &self.tab_order)
    }

    /// One chip per open tab, in the order a strip nobody has dragged shows
    /// them.
    pub(crate) fn default_chips(&self) -> Vec<TabKey> {
        default_chips(
            self.queries
                .iter()
                .map(|tab| (tab.id, tab.file.as_ref().map(|file| file.path.as_path()))),
            self.objects.iter().map(|tab| tab.id),
        )
    }

    /// Put a chip just opened at the right end of the strip as it is drawn.
    ///
    /// The whole order is written down first, not just the new chip: the tabs
    /// restored at launch are in no order but the default one, and pushing
    /// onto that would put the newest chip ahead of all of them.
    pub(crate) fn place_last(&mut self, key: TabKey) {
        self.tab_order = placed_last(self.strip_order(), key);
    }

    /// Swap the chip in front with its neighbour, as dropping it one slot
    /// over would. Whether it moved: the end of the strip is a wall.
    pub(crate) fn move_active_tab(&mut self, step: isize) -> bool {
        let order = self.strip_order();
        let Some(key) = order
            .iter()
            .find(|key| self.tab_of(key) == Some(self.active))
            .cloned()
        else {
            return false;
        };
        match moved(order, &key, step) {
            Some(order) => {
                self.tab_order = order;
                true
            }
            None => false,
        }
    }

    /// Give a chip its new key where it stands, for a buffer whose file is
    /// changing: saving it as another or renaming it is not moving it.
    pub(crate) fn rekey(&mut self, from: &TabKey, to: TabKey) {
        let mut order = self.strip_order();
        if let Some(key) = order.iter_mut().find(|key| *key == from) {
            *key = to;
        }
        self.tab_order = order;
    }

    /// The tabs behind the strip's chips, left to right.
    pub(crate) fn strip_tabs(&self) -> Vec<Tab> {
        self.strip_order()
            .iter()
            .filter_map(|key| self.tab_of(key))
            .collect()
    }

    /// The tab that comes to the front when `closing` goes. Asked before it
    /// goes, while the strip still says where it stood, and brought forward
    /// through `activate_tab` as a click on its chip would be: a tab not
    /// looked at since launch has its snapshot read and its rows refreshed
    /// there and nowhere else.
    pub(crate) fn fallback(&self, closing: Tab) -> Option<Tab> {
        neighbour(&self.strip_tabs(), closing)
    }

    /// The tab a chip opens or shows, where it has one.
    pub(crate) fn tab_of(&self, key: &TabKey) -> Option<Tab> {
        match key {
            TabKey::Unsaved(id) => Some(Tab::Query(*id)),
            TabKey::File(path) => self.tab_on(path).map(Tab::Query),
            TabKey::Object(id) => Some(Tab::Object(*id)),
        }
    }

    /// The tab bound to `path`, if one is open.
    pub(crate) fn tab_on(&self, path: &Path) -> Option<u64> {
        self.queries
            .iter()
            .find(|tab| tab.file.as_ref().is_some_and(|file| file.path == path))
            .map(|tab| tab.id)
    }

    /// Where the saved query `name` is on disk, resolved as every bound path
    /// is, so a query that is a link names the file a tab on it is bound to.
    pub(crate) fn saved_query_path(&self, name: &str) -> PathBuf {
        sql_file::canonical(&self.query_directory.join(format!("{name}.sql")))
    }

    /// Unbind every tab on a file `held` already has open, or an earlier tab
    /// here does, keeping its text as an untitled buffer's: two tabs on one
    /// file would save over each other. Restored paths can meet when a link
    /// they were stored through now leads somewhere else. What to say about
    /// it, when anything was unbound.
    pub(crate) fn unbind_duplicates(
        &mut self,
        held: &mut HashSet<PathBuf>,
        cx: &App,
    ) -> Option<String> {
        let mut unbound = None;
        for tab in &mut self.queries {
            let Some(file) = &tab.file else {
                continue;
            };
            if held.insert(file.path.clone()) {
                continue;
            }
            unbound.get_or_insert_with(|| {
                crate::i18n::tf(
                    "session.was_open_in_two_tabs_so_one",
                    &[("value1", &(sql_file::file_name(&file.path)))],
                )
            });
            tab.file = None;
            tab.refresh_dirty(cx);
        }
        unbound
    }

    /// The file deleting the saved query `name` takes away, as a tab on it is
    /// bound: `None` when the query is a link, which goes alone, leaving the
    /// file it leads to and any tab on that.
    pub(crate) fn deleted_with(&self, name: &str) -> Option<PathBuf> {
        let entry = self.query_directory.join(format!("{name}.sql"));
        let link = std::fs::symlink_metadata(&entry)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        (!link).then(|| sql_file::canonical(&entry))
    }

    /// The tab bound to the saved query `name`, if one is open.
    pub(crate) fn tab_holding(&self, name: &str) -> Option<u64> {
        self.tab_on(&self.saved_query_path(name))
    }

    /// The saved query `tab` is bound to, when its file is one of this
    /// profile's saved queries.
    pub(crate) fn saved_query_of<'a>(&self, tab: &'a QueryTab) -> Option<&'a str> {
        let path = &tab.file.as_ref()?.path;
        if path.parent()? != self.query_directory {
            return None;
        }
        path.file_name()?.to_str()?.strip_suffix(".sql")
    }

    pub(crate) fn active_object(&self) -> Option<&ObjectTab> {
        match self.active {
            Tab::Object(id) => self.objects.iter().find(|tab| tab.id == id),
            Tab::Query(_) => None,
        }
    }

    /// The query state behind the visible surface, or `None` for a surface that
    /// runs nothing — a routine is read, never executed by being opened.
    pub(crate) fn active_query(&self) -> Option<&QueryState> {
        match self.active_object() {
            None => self.active_query_tab().map(|tab| tab.shown().0),
            Some(tab) => match &tab.body {
                ObjectBody::Relation { query, .. } | ObjectBody::Users { query, .. } => Some(query),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. } => None,
            },
        }
    }

    /// The grid the visible surface is showing. A routine's tab has none: it is
    /// read, not run.
    ///
    /// A queue's selected result, not the tab's own slot, because this is what
    /// copying, exporting and editing act on and all three mean the grid in
    /// front of the user. `slot` is the other half of that split: it is where a
    /// run's rows land, which stays the tab's slot whatever is being read.
    pub(crate) fn active_results(&self) -> Option<&Entity<TableState<ResultGrid>>> {
        match self.active_object() {
            None => self.active_query_tab().map(|tab| tab.shown().1),
            Some(tab) => match &tab.body {
                ObjectBody::Relation { results, .. } => Some(results),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            },
        }
    }

    /// The result pane's views of the tab in front.
    pub(crate) fn result_views(&self) -> Option<&ResultViews> {
        match self.active_object() {
            Some(tab) => match &tab.body {
                ObjectBody::Relation { result_views, .. } => Some(result_views),
                _ => None,
            },
            None => Some(&self.active_query_tab()?.result_views),
        }
    }

    pub(crate) fn result_views_mut(&mut self, tab: Tab) -> Option<&mut ResultViews> {
        match tab {
            Tab::Query(id) => Some(&mut self.query_tab_mut(id)?.result_views),
            Tab::Object(id) => match &mut self.objects.iter_mut().find(|tab| tab.id == id)?.body {
                ObjectBody::Relation { result_views, .. } => Some(result_views),
                _ => None,
            },
        }
    }

    pub(crate) fn json_results(&self) -> Option<&crate::views::JsonResults> {
        self.result_views()?.json.as_ref()
    }

    /// Whether the result pane offers its view switch at all.
    pub(crate) fn offers_result_views(&self, cx: &App) -> bool {
        // The tree is its own view of the same keys, drawn with its own
        // Flat/Tree switch; a Table/JSON bar over it would offer to change a
        // grid nobody sees, and a JSON array would stand in for a folder list
        // that has no such rendering.
        if self.shows_key_tree(self.active) {
            return false;
        }
        if self.active_query_tab().is_some_and(|tab| {
            tab.results_hidden || tab.plan_shown().is_some() || tab.messages_shown()
        }) {
            return false;
        }
        // Explain leaves the fetched result in the grid for Data.
        matches!(
            self.active_query(),
            Some(QueryState::Complete { .. } | QueryState::Explained { .. })
        ) && self
            .active_results()
            .is_some_and(|results| results.read(cx).delegate().has_json_rows())
    }

    /// Compare belongs to query tabs. Map needs geometry or geography.
    pub(crate) fn offers(&self, view: ResultView, cx: &App) -> bool {
        self.offers_result_views(cx)
            && (view != ResultView::Compare || self.active_query_tab().is_some())
            && (view != ResultView::Map
                || self.active_results().is_some_and(|results| {
                    results
                        .read(cx)
                        .delegate()
                        .spatial_columns()
                        .next()
                        .is_some()
                }))
    }

    /// Why `view` cannot be opened now, or `None` when it can. Only Table can show edits. The
    /// row panel's Edit alone is no edit: opening another view leaves it
    /// (`Workspace::set_result_view`).
    pub(crate) fn view_blocked(&self, view: ResultView, cx: &App) -> Option<String> {
        let grid = self.active_results()?.read(cx).delegate();
        let editing = self
            .insert_form
            .as_ref()
            .is_some_and(|form| form.tab == self.active)
            || grid.has_pending()
            || grid.input_open()
            || grid.sending_row().is_some();
        (view != ResultView::Table && editing).then(|| view.after_editing())
    }

    /// What the result pane shows: the tab's own choice while that view is
    /// offered and can open, else the table.
    pub(crate) fn shown_view(&self, cx: &App) -> ResultView {
        let Some(chosen) = self.result_views().map(|views| views.shown) else {
            return ResultView::Table;
        };
        match self.offers(chosen, cx) && self.view_blocked(chosen, cx).is_none() {
            true => chosen,
            false => ResultView::Table,
        }
    }

    pub(crate) fn shows_table(&self, cx: &App) -> bool {
        self.shown_view(cx) == ResultView::Table
    }

    /// What holds the keyboard for the result in front while it is shown
    /// other than as a table: the JSON editor or the switch above the pane.
    pub(crate) fn view_focus_target(&self, cx: &App) -> Option<Focus> {
        match self.shown_view(cx) {
            ResultView::Table => None,
            ResultView::Json => Some(Focus::Json(self.json_results()?.editor.clone())),
            ResultView::Chart | ResultView::Compare | ResultView::Map => {
                Some(Focus::ViewSwitch(self.view_focus.clone()))
            }
        }
    }

    /// What a new row of the rows in front of the active query tab is
    /// inserted into, a queue's earlier result included. Nothing while the
    /// tab shows its plan, which stands in for those rows, nor on a `target`
    /// that takes no inserts: the grid's `edit` was set by whichever driver
    /// read its rows, and the profile may have moved to another since.
    pub(crate) fn query_insert_target(&self, target: Target, cx: &App) -> Option<InsertTarget> {
        if !self.shows_table(cx) || !target.takes_inserts(RelationKind::Table) {
            return None;
        }
        self.active_query_tab()
            .filter(|tab| tab.plan_shown().is_none() && !tab.messages_shown())?
            .shown()
            .1
            .read(cx)
            .delegate()
            .insert_target()
    }

    /// Every buffer and structure grid highlighted (and every buffer prompted)
    /// for `syntax`, once an edit has moved the profile to an engine written in
    /// another language.
    pub(crate) fn set_syntax(&self, syntax: Syntax, window: &mut Window, cx: &mut App) {
        for tab in &self.queries {
            tab.editor.update(cx, |editor, cx| {
                editor.set_highlighter(syntax.highlighter(), cx);
                editor.set_placeholder(syntax.placeholder(), window, cx);
            });
        }
        for tab in &self.objects {
            if let ObjectBody::Structure { grid, .. } = &tab.body {
                grid.update(cx, |table, cx| {
                    table.delegate_mut().set_syntax(syntax);
                    cx.notify();
                });
            }
        }
    }

    /// The buffer a run reads from, which only the query tab has. An object tab
    /// shows an object: there is no SQL in front of the user to run.
    pub(crate) fn editor(&self, tab: Tab) -> Option<Entity<EditorState>> {
        match tab {
            Tab::Query(id) => self.query_tab(id).map(|tab| tab.editor.clone()),
            Tab::Object(_) => None,
        }
    }

    /// The grid one named tab is showing. `slot` answers the same question but
    /// needs a `&mut`, and asking what a tab holds changes nothing.
    pub(crate) fn results(&self, tab: Tab) -> Option<&Entity<TableState<ResultGrid>>> {
        match tab {
            Tab::Query(id) => self.query_tab(id).map(|tab| &tab.results),
            Tab::Object(id) => match &self.objects.iter().find(|tab| tab.id == id)?.body {
                ObjectBody::Relation { results, .. } => Some(results),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            },
        }
    }

    /// Every grid one named tab keeps rows in: its slot, the slot's own grid
    /// while a queue's earlier result stands in for it, and each finished
    /// result of a queue. The edits a requery would replace are in any of
    /// them, so the question and the Discard that answers it read the same set.
    pub(crate) fn tab_grids(&self, tab: Tab) -> Vec<Entity<TableState<ResultGrid>>> {
        let mut grids: Vec<_> = self.results(tab).into_iter().cloned().collect();
        if let Tab::Query(id) = tab
            && let Some(query) = self.query_tab(id)
        {
            grids.extend(query.lent.iter().map(|(grid, _)| grid.clone()));
            grids.extend(
                query
                    .queue
                    .iter()
                    .flat_map(|queue| queue.done.iter().map(|finished| finished.grid.clone())),
            );
        }
        grids
    }

    /// Whether one named tab has a statement in flight: its own slot, not
    /// whichever of a queue's results the switcher is showing.
    pub(crate) fn running(&self, tab: Tab) -> bool {
        let state = match tab {
            Tab::Query(id) => self.query_tab(id).map(|tab| &tab.query),
            Tab::Object(id) => self
                .objects
                .iter()
                .find(|tab| tab.id == id)
                .and_then(|tab| match &tab.body {
                    ObjectBody::Relation { query, .. } | ObjectBody::Users { query, .. } => {
                        Some(query)
                    }
                    ObjectBody::Routine(_)
                    | ObjectBody::Structure { .. }
                    | ObjectBody::Board(_)
                    | ObjectBody::Diagram { .. } => None,
                }),
        };
        matches!(state, Some(QueryState::Running { .. }))
    }

    /// Who orders one named tab's rows. `None` for a routine, which has none.
    pub(crate) fn sorting(&self, tab: Tab) -> Option<&Sorting> {
        match tab {
            Tab::Query(id) => self.query_tab(id).map(|tab| &tab.sorting),
            Tab::Object(id) => match &self.objects.iter().find(|tab| tab.id == id)?.body {
                ObjectBody::Relation { sorting, .. } => Some(sorting),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            },
        }
    }

    pub(crate) fn sorting_mut(&mut self, tab: Tab) -> Option<&mut Sorting> {
        match tab {
            Tab::Query(id) => self.query_tab_mut(id).map(|tab| &mut tab.sorting),
            Tab::Object(id) => match &mut self.objects.iter_mut().find(|tab| tab.id == id)?.body {
                ObjectBody::Relation { sorting, .. } => Some(sorting),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            },
        }
    }

    /// The format the tab in front writes its result in: what its selector
    /// says, before [`crate::export::ExportFormat::effective`] has asked
    /// whether the result can be written so.
    pub(crate) fn export_format(&self) -> crate::export::ExportFormat {
        match self.active {
            Tab::Query(id) => self.query_tab(id).map(|tab| tab.export_format),
            Tab::Object(id) => self
                .objects
                .iter()
                .find(|tab| tab.id == id)
                .map(|tab| tab.export_format),
        }
        .unwrap_or_default()
    }

    pub(crate) fn set_export_format(&mut self, format: crate::export::ExportFormat) {
        match self.active {
            Tab::Query(id) => {
                if let Some(tab) = self.query_tab_mut(id) {
                    tab.export_format = format;
                }
            }
            Tab::Object(id) => {
                if let Some(tab) = self.objects.iter_mut().find(|tab| tab.id == id) {
                    tab.export_format = format;
                }
            }
        }
    }

    /// When one named tab's edits are sent: its own for a relation, `Draft` for
    /// every other tab, which has no Row mode to be in.
    pub(crate) fn edit_mode(&self, tab: Tab) -> EditMode {
        match tab {
            Tab::Query(_) => EditMode::Draft,
            Tab::Object(id) => match self.objects.iter().find(|tab| tab.id == id) {
                Some(ObjectTab {
                    body: ObjectBody::Relation { edit_mode, .. },
                    ..
                }) => *edit_mode,
                _ => EditMode::Draft,
            },
        }
    }

    /// `Some` only for a relation tab, the one view with a mode to change.
    pub(crate) fn edit_mode_mut(&mut self, tab: Tab) -> Option<&mut EditMode> {
        match tab {
            Tab::Query(_) => None,
            Tab::Object(id) => match &mut self.objects.iter_mut().find(|tab| tab.id == id)?.body {
                ObjectBody::Relation { edit_mode, .. } => Some(edit_mode),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            },
        }
    }

    /// Every live grid this session holds, across both tab strips. `results`
    /// and `slot` reach one grid by tab; this reaches all of them, for a
    /// setting that belongs to the connection rather than to a run --
    /// `Workspace::set_mode` is the caller.
    /// A queue's finished results are in here too: they stay on screen through
    /// the switcher, so a mode that did not reach them would leave an older
    /// result editable after the connection stopped allowing it.
    pub(crate) fn grids(&self) -> impl Iterator<Item = &Entity<TableState<ResultGrid>>> {
        self.queries
            .iter()
            .flat_map(QueryTab::grids)
            .chain(self.objects.iter().filter_map(|tab| match &tab.body {
                ObjectBody::Relation { results, .. } => Some(results),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            }))
    }

    /// Where a run's state and rows belong. Returning both together is what
    /// keeps a result from landing in one tab's grid with another tab's status.
    pub(crate) fn slot(
        &mut self,
        tab: Tab,
    ) -> Option<(&mut QueryState, Entity<TableState<ResultGrid>>)> {
        match tab {
            Tab::Query(id) => {
                let tab = self.query_tab_mut(id)?;
                let results = tab.results.clone();
                Some((&mut tab.query, results))
            }
            Tab::Object(id) => match &mut self.objects.iter_mut().find(|tab| tab.id == id)?.body {
                ObjectBody::Relation { query, results, .. }
                | ObjectBody::Users { query, results, .. } => Some((query, results.clone())),
                ObjectBody::Routine(_)
                | ObjectBody::Structure { .. }
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. } => None,
            },
        }
    }

    /// `slot`, or for a queue's statement running at once with others, that
    /// statement's own entry in `done`. Keyed by statement rather than
    /// position, because a batch that lands more than one set puts results
    /// ahead of those still running; and only while the tab is still running
    /// the lane's own run, since a later run of the same text has statements
    /// starting at the same places.
    pub(crate) fn slot_at(
        &mut self,
        tab: Tab,
        lane: Option<&Lane>,
    ) -> Option<(&mut QueryState, Entity<TableState<ResultGrid>>)> {
        let Some(lane) = lane else {
            return self.slot(tab);
        };
        let Tab::Query(id) = tab else {
            return None;
        };
        let query = self.query_tab_mut(id)?;
        if !matches!(&query.query, QueryState::Running { cancel, .. } if cancel.is(&lane.run)) {
            return None;
        }
        let queue = query.queue.as_mut()?;
        let at = queue.lane(lane.start)?;
        let finished = &mut queue.done[at];
        Some((&mut finished.state, finished.grid.clone()))
    }

    /// Drop every confirmation and half-finished prompt this session is holding.
    ///
    /// All four name the buffer or tab they were raised over, so leaving one
    /// standing across a context change offers to delete one query while another
    /// is on screen. One method rather than a clear at each site, because the
    /// two callers had drifted apart: a field left up with its focus already
    /// spent hands focus to nothing at all, and a window with nothing focused
    /// has no dispatch path, so the keyboard goes dead until something is
    /// clicked.
    pub(crate) fn clear_prompts(&mut self) {
        self.pending_delete = None;
        self.query_rename = None;
        self.query_rename_needs_focus = false;
        // The bars a dropped filter prompt was holding go back as Cancel puts
        // them: they were changed before anything could ask, and the filter
        // that ran is the one they have to describe.
        if let Some(PendingDiscard { tab, then, .. }) = self.pending_discard.take() {
            self.put_back(tab, then);
        }
        // An action released by a landed send does not follow the user to
        // another tab or connection, and its bars go back like a Cancel's.
        if let Some((tab, then)) = self.resume_after.take() {
            self.put_back(tab, then);
        }
        self.pending_overwrite = None;
        self.pending_forget = None;
        self.auto_commit_prompt = None;
        // A stopped statement must not survive a tab or profile switch and get
        // confirmed against a connection it was never aimed at.
        self.pending_run = None;
        self.pending_export = None;
        self.pending_extension = None;
        self.stale_edit = None;
    }
}

/// A saved query's sidebar row turned into a field holding its name.
pub(crate) struct QueryRename {
    /// The name it has on disk now, or the folder's name.
    pub(crate) name: String,
    /// A folder's name rather than a saved query's.
    pub(crate) folder: bool,
    /// The row the field is drawn over, by id: a saved query can be listed
    /// in several places, and the field belongs in the one it was asked from.
    pub(crate) row: SharedString,
    pub(crate) input: Entity<InputState>,
    /// Why the name typed was refused, until it is typed over.
    pub(crate) error: Option<String>,
}

/// Why `name` cannot be what a saved query is saved or renamed as, if it
/// cannot. `keeping` is the query's own name on a rename, which it may keep.
pub(crate) fn query_name_refusal(
    name: &str,
    keeping: Option<&str>,
    saved_queries: &[String],
) -> Option<String> {
    if let Err(message) = store::validate_query_name(name) {
        return Some(message);
    }
    // Any case: on a filesystem that ignores it, a query that differs only
    // by case is the same file, and saving over it would replace it.
    saved_queries
        .iter()
        .find(|saved| Some(saved.as_str()) != keeping && store::same_query_name(saved, name))
        .map(|saved| crate::i18n::tf("session.a_query_named_already_exists", &[("saved", &saved)]))
}

/// What the Delete dialog asks about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingDelete {
    Query(String),
    /// A folder and how many it holds: one holding nothing goes unasked.
    Folder(String, usize),
}

/// What a tab was asked to do while its grid held edits nobody had applied,
/// kept as data so the prompt, and in Row mode the send, can carry it out once
/// the edits are out of the way. Never a stored closure: every variant is the
/// values the action was raised with, so a Discard runs what the user asked
/// for and not what the tab has become since.
#[derive(Clone)]
pub(crate) enum AfterEdits {
    /// Close the tab, and delete the saved query first when deleting it is
    /// what closes the tab, by its profile's id and its name: the tab can be
    /// on another connection.
    Close { deleting: Option<(String, String)> },
    /// A relation tab's statement again, with the filter, sort, row limit and
    /// page offset the action produced. The tab's own are untouched until it
    /// runs, so a cancelled page turn leaves the page on screen as it was.
    Requery {
        filter: String,
        sort: Vec<SortKey>,
        limit: Option<usize>,
        offset: usize,
    },
    /// A relation tab's rows read again as they stand.
    Refresh,
    /// The filter bars as the user just changed them. `before` is what they
    /// were, put back on Cancel: the bars are the tab's state and were changed
    /// by the caller before anything could ask.
    Filter { before: Option<Vec<FilterRow>> },
    /// The view's sorting switched to the server (`false`) or to memory.
    ViewSorting(bool),
    /// A query tab's Run.
    Run,
    /// A header click on a grid holding edits: a query tab's, on the server, or
    /// a Row view's, in memory.
    Sort(usize),
    /// One of a finished queue's statements run again, as `sql`.
    Rerun { index: usize, sql: String },
    /// Bring this tab forward. Only a Row view's row waits on this, sent first
    /// (or asked about, when the server refused it): a Draft view's draft stays
    /// with its tab, so a tab switch asks nothing.
    Activate(Tab),
    /// Closing a view can leave the document in another group.
    CloseViews {
        focus: gpui::FocusHandle,
        targets: Vec<Tab>,
    },
    /// Only while the requested pane still exists when the save lands.
    FocusPane {
        pane: usize,
        next: PaneTab,
        hide_current: bool,
        handles: (gpui::FocusHandle, gpui::FocusHandle),
    },
    /// Switch the view's edit mode. Only a Row view's row waits on this, being
    /// sent before the view becomes Draft or Classic (or asked about, when the
    /// server refused it).
    EditMode(EditMode),
}

impl AfterEdits {
    /// The prompt's title, and the act that discards the edits as the subject
    /// of its sentence.
    fn leaves(&self) -> (&'static str, &'static str) {
        match self {
            Self::Close { .. } => (
                crate::i18n::t("palette.close_tab"),
                crate::i18n::t("session.closing_it"),
            ),
            Self::Requery { .. }
            | Self::Refresh
            | Self::Filter { .. }
            | Self::ViewSorting(_)
            | Self::Sort(_) => (
                crate::i18n::t("palette.discard_edits"),
                crate::i18n::t("session.reading_the_rows_again"),
            ),
            Self::Run | Self::Rerun { .. } => (
                crate::i18n::t("palette.discard_edits"),
                crate::i18n::t("session.running_the_statement"),
            ),
            // Reached only over a row the server refused: any other Row view's
            // row is sent first, and a Draft view is not asked.
            Self::Activate(_) | Self::FocusPane { .. } | Self::CloseViews { .. } => (
                crate::i18n::t("palette.discard_edits"),
                crate::i18n::t("session.switching_to_another_tab"),
            ),
            Self::EditMode(_) => (
                crate::i18n::t("palette.discard_edits"),
                crate::i18n::t("session.switching_the_edit_mode"),
            ),
        }
    }

    /// The prompt's title and its sentence: what the edits are discarded by.
    pub(crate) fn discards(&self) -> (&'static str, String) {
        let (title, act) = self.leaves();
        (
            title,
            crate::i18n::tf(
                "session.this_tab_has_cell_edits_that_have",
                &[("act", &act)],
            ),
        )
    }

    /// The same prompt over a row of a Row view the server refused, whose
    /// edits are all that Discard drops.
    pub(crate) fn discards_refused_row(&self) -> (&'static str, String) {
        let (title, act) = self.leaves();
        (
            title,
            crate::i18n::tf("session.the_server_refused_a_row_of_this", &[("act", &act)]),
        )
    }
}

/// An action held up by the unapplied-edits question, and what to do once the
/// edits are gone. One slot: the prompt covers the tab, so no second action can
/// be raised behind it. Close All Tabs holds the other tabs it found edits in
/// as `also`, closed with `tab` when the edits go.
pub(crate) struct PendingDiscard {
    pub(crate) tab: Tab,
    pub(crate) then: AfterEdits,
    /// The row of a Row view the server refused, when that is what the prompt
    /// is over: Discard drops its edits and no other row's, which are sent as
    /// the action meets them. `None` for a draft, all of whose edits go.
    pub(crate) row: Option<usize>,
    /// The other tabs Close All Tabs found edits in, discarded and closed
    /// with `tab`, and the file tabs with unsaved changes it holds for the
    /// Save question after. Empty for every other action.
    pub(crate) also: Vec<Tab>,
    /// Asking Save / Don't Save about file tabs with unsaved changes, `tab`
    /// and `also`, rather than about cell edits.
    pub(crate) unsaved: bool,
}

impl PendingDiscard {
    /// Every tab the question is over: `tab`, then `also`.
    pub(crate) fn tabs(&self) -> impl Iterator<Item = Tab> + '_ {
        std::iter::once(self.tab).chain(self.also.iter().copied())
    }
}

/// File tabs whose Save is waiting on the Overwrite question, and whether
/// each closes once written, as Save in the close question asked.
pub(crate) struct PendingOverwrite {
    pub(crate) tabs: Vec<u64>,
    pub(crate) close: bool,
}

/// The question Auto asks while a transaction is open, and whether its list
/// of the statements that transaction has run is open.
pub(crate) struct AutoCommitPrompt {
    pub(crate) statements_shown: bool,
}

/// What takes focus when a surface comes to the front.
pub(crate) enum Focus {
    Buffer(Entity<EditorState>),
    Json(Entity<EditorState>),
    /// The switch holds the keyboard for views without an editor.
    ViewSwitch(gpui::FocusHandle),
    Grid(Entity<TableState<ResultGrid>>),
    /// The key tree of a relation whose view is grouped: the grid is not
    /// mounted there, so the tree holds the keyboard itself.
    KeyTree(gpui::FocusHandle),
    Structure(Entity<TableState<StructureGrid>>),
    Diagram(gpui::FocusHandle),
    BoardEditor(gpui::FocusHandle),
    /// The Users and roles list, which takes its own keys.
    Users(gpui::FocusHandle),
    /// The window itself, for a surface with nothing in it to type into. Not a
    /// no-op: a keystroke only reaches the workspace along the focused
    /// element's dispatch path, so focusing nothing at all is what makes every
    /// binding dead until something is clicked.
    Window,
}

/// What the result pane draws a result as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ResultView {
    #[default]
    Table,
    Json,
    Chart,
    /// Every row's value of one spatial column, on one map.
    Map,
    Compare,
}

impl ResultView {
    /// In the switch's order.
    pub(crate) const ALL: [Self; 5] = [
        Self::Table,
        Self::Json,
        Self::Chart,
        Self::Map,
        Self::Compare,
    ];

    /// The switch's display label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Table => crate::i18n::t("session.table"),
            Self::Json => "JSON",
            Self::Chart => crate::i18n::t("session.chart"),
            Self::Map => crate::i18n::t("session.map"),
            Self::Compare => crate::i18n::t("session.compare"),
        }
    }

    pub(crate) fn icon(self) -> &'static str {
        match self {
            Self::Table => crate::icons::icon::TABLE,
            Self::Json => crate::icons::icon::QUERIES_MONGO,
            Self::Chart => crate::icons::icon::CHART,
            Self::Map => crate::icons::icon::MAP,
            Self::Compare => crate::icons::icon::PIN,
        }
    }

    /// The keymap's name for the chord that flips Table and this view; the
    /// table, the view every chord flips back to, has none of its own.
    pub(crate) fn binding(self) -> Option<&'static str> {
        match self {
            Self::Table | Self::Chart | Self::Compare => None,
            Self::Json => Some("toggle_json_results"),
            Self::Map => Some("toggle_map_results"),
        }
    }

    /// How a sentence says a result is shown this way: "show the result
    /// on a map".
    pub(crate) fn phrase(self) -> &'static str {
        match self {
            Self::Table => crate::i18n::t("session.as_a_table"),
            Self::Json => crate::i18n::t("session.as_json"),
            Self::Chart => crate::i18n::t("session.as_a_chart"),
            Self::Map => crate::i18n::t("session.on_a_map"),
            Self::Compare => crate::i18n::t("session.in_comparison_view"),
        }
    }

    /// Why it does not open over an edit.
    pub(crate) fn after_editing(self) -> String {
        crate::i18n::tf(
            "session.finish_editing_to_show_the_result",
            &[("self_phrase", &(self.phrase()))],
        )
    }
}

/// The result pane's views of one open tab: which one is shown, and what
/// the other views keep once opened. Not persisted, like the rest of
/// an open tab's panes.
#[derive(Default)]
pub(crate) struct ResultViews {
    pub(crate) shown: ResultView,
    pub(crate) chart: Option<Box<crate::workspace::Chart>>,
    pub(crate) json: Option<crate::views::JsonResults>,
    pub(crate) map: Option<crate::workspace::ResultMap>,
    pub(crate) comparison: Option<Box<crate::workspace::Comparison>>,
}

/// How much of a server's roles is known, read on a side connection.
#[derive(Clone, Default)]
pub(crate) enum RolesState {
    #[default]
    Unloaded,
    Loading,
    Failed(String),
    Loaded(Arc<crate::db::roles::Roles>),
}

pub(crate) enum CatalogState {
    Loading,
    /// The relations, and how far the routines behind them have got.
    Loaded(Catalog, Routines),
    Failed(String),
}

/// Where a tab's reads and writes go, as [`Profile::connection_for`] finds
/// it. Resolved on the blocking pool, because opening a session is not
/// something to wait on from the frame.
pub(crate) enum Routed {
    /// The profile's own connection: the tab is not bound.
    Own(Connection),
    /// The session already open for the tab's database.
    Bound {
        session: Arc<Bound>,
        schema: Option<String>,
    },
    /// No session is open for the tab's database: one is opened from `from`
    /// ([`Connection::on_database`]), held to reads when `read_only`.
    Open {
        from: Connection,
        database: String,
        schema: Option<String>,
        read_only: bool,
    },
    /// The profile has no live connection to run on.
    Unavailable,
}

impl Routed {
    /// The connection to run on, with the schema a bound tab runs in. Opens
    /// the session when there is none, and so may take as long as a connect.
    pub(crate) fn resolve(self) -> Result<(Connection, Option<String>), DbError> {
        match self {
            Self::Own(connection) => Ok((connection, None)),
            Self::Bound { session, schema } => Ok((session.connection.clone(), schema)),
            Self::Open {
                from,
                database,
                schema,
                read_only,
            } => {
                let session = from.on_database(&database)?;
                // Only Read-only asks the server for anything, as at connect:
                // a session that fails to take the hold is dropped, not run
                // on looking held.
                if read_only {
                    session.set_read_only(true)?;
                }
                Ok((session, schema))
            }
            Self::Unavailable => Err(DbError {
                message: crate::i18n::t("session.the_connection_is_not_open").into(),
                position: None,
            }),
        }
    }

    /// The session already open that a run goes to, kept for what is
    /// recorded with it and to tell it from a replacement.
    pub(crate) fn bound(&self) -> Option<Arc<Bound>> {
        match self {
            Self::Bound { session, .. } => Some(session.clone()),
            _ => None,
        }
    }

    /// Whether there is a connection to run on, now or once a session opens.
    pub(crate) fn is_available(&self) -> bool {
        !matches!(self, Self::Unavailable)
    }

    /// A connection that exists now to ask something of, such as a statement
    /// to stop: the session of a bound tab, else the profile's own.
    pub(crate) fn existing(&self) -> Option<&Connection> {
        match self {
            Self::Own(connection) => Some(connection),
            Self::Bound { session, .. } => Some(&session.connection),
            Self::Open { from, .. } => Some(from),
            Self::Unavailable => None,
        }
    }
}

/// A session for one (profile, database) pair other than the profile's own.
pub(crate) enum BoundSession {
    /// Being opened on the blocking pool. Holds the database's place, so a
    /// second expand does not open a second session.
    Opening,
    /// Shared by every read and run that goes to the database. The `Arc` is
    /// the session's identity: what was read or run over one that has since
    /// been lost and replaced lands on none of the replacement's state
    /// ([`Profile::is_registered`]).
    Open(Arc<Bound>),
}

/// A session open for another database of a profile's server, and what is
/// kept with it.
pub(crate) struct Bound {
    pub(crate) connection: Connection,
    /// Orders `set_mode`'s holds on this session as [`Profile::holds`] does
    /// on the profile's own connection. A line of its own, so a hold here
    /// waits behind nothing running on another session.
    pub(crate) holds: HoldLine,
    /// Whether a statement of a tab's has left a transaction open on this
    /// session, read off what was sent as [`Profile::in_transaction`] is.
    /// Every tab bound to the database shares it, so a write of dbdelve's
    /// from another tab would run inside it ([`Bound::edit`]).
    transaction: AtomicBool,
    /// Whether one has changed the session in a way that lasts as long as it
    /// does, as [`Profile::session_changed`] says of the profile's own. The
    /// binding is put back before each run; a `SET ROLE` is not.
    settings: AtomicBool,
    /// Taken by a statement of a tab's that opens or ends a transaction, for
    /// as long as it runs, and by an edit of dbdelve's, which reads
    /// `transaction` under it: an edit waiting its turn on the session cannot
    /// be overtaken by a `BEGIN` it would then run inside.
    turn: Mutex<()>,
}

impl Bound {
    pub(crate) fn new(connection: Connection) -> Arc<Self> {
        Arc::new(Self {
            connection,
            holds: HoldLine::default(),
            transaction: AtomicBool::new(false),
            settings: AtomicBool::new(false),
            turn: Mutex::new(()),
        })
    }

    pub(crate) fn in_transaction(&self) -> bool {
        self.transaction.load(Ordering::SeqCst)
    }

    /// Whether a transaction or a changed setting means a session of its own
    /// would not read what this one does.
    pub(crate) fn changed(&self) -> bool {
        self.in_transaction() || self.settings.load(Ordering::SeqCst)
    }

    /// Runs a statement of a tab's that leaves `transaction` (`sql::leaves`:
    /// `Some(true)` opens one, `Some(false)` ends it) and, with `settings`,
    /// changes the session. One that opens a transaction or changes a setting
    /// is marked before it is sent, as one that fails part way may still have
    /// done either; one that ends a transaction is marked once it has run, and
    /// only if it succeeded. A COMMIT cancelled before it was sent leaves the
    /// transaction open, and nothing in the error tells that from one the
    /// server refused, so a failed one keeps edits refused until a ROLLBACK or
    /// COMMIT goes through.
    ///
    /// An end that succeeded is still not the end of the transaction when
    /// `still_open` says so of what it returned
    /// ([`crate::db::transaction_still_open`]).
    pub(crate) fn leave<T>(
        &self,
        transaction: Option<bool>,
        settings: bool,
        run: impl FnOnce() -> Result<T, DbError>,
        still_open: impl FnOnce(&T) -> bool,
    ) -> Result<T, DbError> {
        if settings {
            self.settings.store(true, Ordering::SeqCst);
        }
        let Some(open) = transaction else {
            return run();
        };
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if open {
            self.transaction.store(true, Ordering::SeqCst);
        }
        let ran = run();
        if !open && ran.as_ref().is_ok_and(|ran| !still_open(ran)) {
            self.transaction.store(false, Ordering::SeqCst);
        }
        ran
    }

    /// Runs a read of dbdelve's own, such as the catalog, on this session, or
    /// on one apart while a transaction is open on it: a failed read inside
    /// the transaction would fail it on Postgres. Under `turn`, so a `BEGIN`
    /// cannot be sent between the check and the read and have the read run
    /// inside it. A `BEGIN` would queue behind the read on the session anyway.
    pub(crate) fn metadata<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if self.in_transaction() {
            drop(turn);
            return read(&self.connection.apart()?);
        }
        read(&self.connection)
    }

    /// Runs an edit of dbdelve's on this session, the session of `database`,
    /// unless a transaction is open on it: the edit would run inside it and
    /// read back as applied while nothing has committed it.
    pub(crate) fn edit<T>(
        &self,
        database: &str,
        run: impl FnOnce() -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let _turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        match self.write_refusal(database) {
            Some(message) => Err(DbError {
                message,
                position: None,
            }),
            None => run(),
        }
    }

    /// Why an edit on this session of `database` is not sent; see
    /// [`Bound::edit`].
    pub(crate) fn write_refusal(&self, database: &str) -> Option<String> {
        self.in_transaction().then(|| {
            crate::i18n::tf(
                "session.not_sent_a_transaction_is_open_on_2",
                &[("database", &database)],
            )
        })
    }
}

/// Where a query tab opened with New Query Here runs: a database of its
/// connection's server, and where the engine picks one, a schema in it. Both
/// as the server listed them, handed to the driver unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binding {
    pub(crate) database: String,
    pub(crate) schema: Option<String>,
}

impl Binding {
    /// The database, or `database.schema`: how a notice and a chip name where
    /// the tab runs.
    pub(crate) fn label(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{}.{schema}", self.database),
            None => self.database.clone(),
        }
    }

    /// The binding for a tab opened on `database` and `schema`, or `None`
    /// where there is nothing to bind: a target that switches no database, and
    /// a blank name, which is the login default and so the profile's own
    /// session. The schema is kept only where the target picks one.
    pub(crate) fn for_target(
        target: Target,
        database: Option<&str>,
        schema: Option<&str>,
    ) -> Option<Self> {
        let database = database.filter(|database| !database.is_empty())?;
        if !target.switches_database() {
            return None;
        }
        Some(Self {
            database: database.to_string(),
            schema: schema
                .filter(|schema| !schema.is_empty() && target.picks_schema())
                .map(str::to_string),
        })
    }

    /// The binding for a tab opened on the schema row `row` of a connection
    /// whose tree shape is `target`'s, under `database` where the row sits
    /// under one. Where the catalog lists databases as schemas, or a
    /// database's one schema is the database, the row is the database.
    pub(crate) fn for_schema_row(
        target: Target,
        database: Option<&str>,
        row: &str,
    ) -> Option<Self> {
        match target.levels() {
            Levels::Flat => None,
            Levels::DatabaseIsSchema | Levels::DatabaseHoldsObjects => {
                Self::for_target(target, Some(row), None)
            }
            Levels::DatabaseThenSchema => Self::for_target(target, database, Some(row)),
        }
    }
}

/// The second half of a loaded catalog. A catalog whose routines are not
/// `Loaded` holds none, and a routine missing from it says nothing about the
/// database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Routines {
    Loading,
    Loaded,
    Failed,
    /// The profile's [`Depth`] chose not to read them. Not an error and no
    /// notice is written, but nothing about a routine can be said from it
    /// either, so a restored routine tab keeps waiting as under `Failed`.
    Skipped,
}

/// Which of the connect-time loads run. `Sizes` is every load, as before the
/// setting existed; columns are no level, since no connect reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Depth {
    /// The relations of the catalog.
    Relations,
    /// Then the routines and sequences.
    Routines,
    /// Then table sizes, which also need Show sizes.
    #[default]
    Sizes,
}

impl Depth {
    pub(crate) const ALL: [Depth; 3] = [Depth::Relations, Depth::Routines, Depth::Sizes];

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Depth::Relations => "relations",
            Depth::Routines => "routines",
            Depth::Sizes => "sizes",
        }
    }

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|depth| depth.slug() == slug)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Depth::Relations => crate::i18n::t("form.depth.relations"),
            Depth::Routines => crate::i18n::t("form.depth.routines"),
            Depth::Sizes => crate::i18n::t("form.depth.sizes"),
        }
    }
}

/// The fewest seconds between keep-alive pings. Under it a ping is traffic of
/// its own rather than a keep-alive, and a hand-edited file could set a storm.
pub(crate) const MIN_KEEP_ALIVE: u32 = 10;

/// The most seconds between keep-alive pings. Every cut-off a ping answers (a
/// load balancer, a pooler's idle limit) is under an hour, so past this the
/// timer would not fire in any session a user keeps; the number was one of two
/// in the phase with no ceiling at all.
pub(crate) const MAX_KEEP_ALIVE: u32 = 3600;

/// The most minutes an idle timeout may wait: a day. Past it the deadline is
/// one a session left open would not reach, so the setting would be a timer
/// that never fires.
pub(crate) const MAX_IDLE_TIMEOUT: u32 = 1440;

/// What a profile does with its connection rather than what the connection
/// is, so changing it never reconnects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Behaviour {
    pub(crate) depth: Depth,
    /// The user's text, as typed. Gated on every use and never stored gated: a
    /// mode lowered since it was written is judged at the next connect.
    pub(crate) startup_script: String,
    /// Seconds between pings of the sessions the user holds open; `None` is
    /// off. Never read by anything but the keep-alive timer.
    pub(crate) keep_alive: Option<u32>,
    pub(crate) auto_reconnect: bool,
    /// Whole minutes without use after which the profile closes its
    /// sessions; `None` is off. Read by the idle timer only.
    pub(crate) idle_timeout: Option<u32>,
}

/// Which surface the main pane is showing, and what a run targets. Both kinds
/// of tab are addressed by id rather than by index, so closing one cannot land
/// an in-flight result in its neighbour's grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tab {
    Query(u64),
    Object(u64),
}

/// Tab numbers are local to a connection. The profile ID survives reordering
/// and identifies the owner even when the workspace focuses another pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaneTab {
    pub profile: String,
    pub tab: Tab,
}

impl PaneTab {
    pub fn new(profile: &Profile, tab: Tab) -> Self {
        Self {
            profile: profile.id.clone(),
            tab,
        }
    }
}

/// Only the scroll handles belong to a view. The tab still owns the rows,
/// selection and edits, and replacing a result must let the old grid go.
pub(crate) struct GridViewport {
    tab: PaneTab,
    rows: gpui::UniformListScrollHandle,
    columns: gpui_base::VirtualListScrollHandle,
}

impl GridViewport {
    fn apply(&self, grid: &Entity<TableState<ResultGrid>>, cx: &mut App) {
        grid.update(cx, |grid, _| {
            grid.vertical_scroll_handle = self.rows.clone();
            grid.horizontal_scroll_handle = self.columns.clone();
        });
    }
}

pub(crate) struct Pane {
    pub id: usize,
    pub tabs: Vec<PaneTab>,
    pub selected: PaneTab,
    pub viewports:
        std::cell::RefCell<HashMap<gpui::WeakEntity<TableState<ResultGrid>>, GridViewport>>,
    pub bounds: Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    pub focus: gpui::FocusHandle,
    pub _subscription: gpui::Subscription,
}

impl Pane {
    /// The same tab can be a preview, editable, or temporarily hidden. Seed
    /// each pane from the live grid only when it first shares that result.
    pub fn show_grid(
        &self,
        live: &Entity<TableState<ResultGrid>>,
        shown: &Entity<TableState<ResultGrid>>,
        mirrored: bool,
        cx: &mut App,
    ) {
        use gpui_component::scroll::ScrollbarHandle as _;

        let mut views = self.viewports.borrow_mut();
        let key = live.downgrade();
        if let Some(view) = views.get(&key) {
            view.apply(shown, cx);
        } else if mirrored {
            views.retain(|grid, _| grid.is_upgradable());
            let grid = live.read(cx);
            let rows = gpui::UniformListScrollHandle::new();
            let columns = gpui_base::VirtualListScrollHandle::new();
            rows.set_offset(grid.vertical_scroll_handle.offset());
            columns.set_offset(grid.horizontal_scroll_handle.offset());
            let view = GridViewport {
                tab: self.selected.clone(),
                rows,
                columns,
            };
            view.apply(shown, cx);
            views.insert(key, view);
        }
    }

    /// On collapse the surviving pane may still be displaying a preview.
    pub fn restore_grids(&self, cx: &mut App) {
        for (grid, view) in self.viewports.borrow().iter() {
            if let Some(grid) = grid.upgrade() {
                view.apply(&grid, cx);
            }
        }
    }
}

pub(crate) enum TabSplit {
    Pane(Pane),
    Pair {
        axis: gpui::Axis,
        size: Entity<ResizableState>,
        children: Box<[TabSplit; 2]>,
    },
}

impl TabSplit {
    pub fn find(&self, predicate: &impl Fn(&Pane) -> bool) -> Option<&Pane> {
        match self {
            Self::Pane(p) => predicate(p).then_some(p),
            Self::Pair { children, .. } => children.iter().find_map(|c| c.find(predicate)),
        }
    }
    pub fn get(&self, id: usize) -> Option<&Pane> {
        self.find(&|p| p.id == id)
    }
    /// Follow a ray from the middle of the chosen edge. Measured
    /// bounds include nested resizes and scrolling. At a seam the
    /// top or left child wins a tie.
    pub fn neighbour(
        &self,
        from: gpui::Bounds<gpui::Pixels>,
        side: crate::tab_drag::Side,
    ) -> Option<usize> {
        use crate::tab_drag::Side;
        let center = from.center();
        self.find(&|pane| {
            let to = pane.bounds.get();
            let (gap, aim, start, end) = match side {
                Side::Left => (from.left() - to.right(), center.y, to.top(), to.bottom()),
                Side::Right => (to.left() - from.right(), center.y, to.top(), to.bottom()),
                Side::Up => (from.top() - to.bottom(), center.x, to.left(), to.right()),
                Side::Down => (to.top() - from.bottom(), center.x, to.left(), to.right()),
            };
            // Allow for the divider and fractional pixel rounding.
            gap.abs() <= gpui::px(2.) && start <= aim + gpui::px(1.) && aim <= end + gpui::px(1.)
        })
        .map(|p| p.id)
    }

    pub fn handles(
        &self,
        from: usize,
        to: usize,
    ) -> Option<(gpui::FocusHandle, gpui::FocusHandle)> {
        Some((self.get(from)?.focus.clone(), self.get(to)?.focus.clone()))
    }
    pub fn group_mut(&mut self, id: usize) -> Option<&mut Pane> {
        match self {
            Self::Pane(p) => (p.id == id).then_some(p),
            Self::Pair { children, .. } => children.iter_mut().find_map(|c| c.group_mut(id)),
        }
    }

    /// Keep the existing leaf (including its focus handle) intact as we nest it.
    pub fn split_at(self, id: usize, wrap: impl FnOnce(Self) -> Self) -> Self {
        match self {
            Self::Pane(_) => wrap(self),
            Self::Pair {
                axis,
                size,
                children,
            } => {
                let [a, b] = *children;
                let children = if a.get(id).is_some() {
                    [a.split_at(id, wrap), b]
                } else {
                    [a, b.split_at(id, wrap)]
                };
                Self::Pair {
                    axis,
                    size,
                    children: Box::new(children),
                }
            }
        }
    }
    pub fn sibling(&self, id: usize) -> Option<&Pane> {
        let Self::Pair { children, .. } = self else {
            return None;
        };
        children.iter().enumerate().find_map(|(i, c)| match c {
            Self::Pane(p) if p.id == id => children[1 - i].find(&|_| true),
            _ => c.sibling(id),
        })
    }
    pub fn detach(&mut self, from: Option<usize>, remove: &impl Fn(&PaneTab) -> bool) {
        match self {
            Self::Pane(p) => {
                if from.is_none_or(|id| id == p.id) {
                    let pos = p.tabs.iter().position(|t| t == &p.selected).unwrap_or(0);
                    p.tabs.retain(|t| !remove(t));
                    p.viewports.get_mut().retain(|_, view| !remove(&view.tab));
                    if remove(&p.selected) && !p.tabs.is_empty() {
                        // Batch closes and save prompts are scoped to the owner.
                        // Stay on it until its last local view has gone.
                        let adjacent = pos.saturating_sub(1).min(p.tabs.len() - 1);
                        p.selected = p
                            .tabs
                            .iter()
                            .enumerate()
                            .filter(|(_, v)| v.profile == p.selected.profile)
                            .min_by_key(|(i, _)| i.abs_diff(adjacent))
                            .map_or(&p.tabs[adjacent], |(_, v)| v)
                            .clone();
                    }
                }
            }
            Self::Pair { children, .. } => {
                for child in children.iter_mut() {
                    child.detach(from, remove)
                }
            }
        }
    }
    pub fn prune(self) -> Option<Self> {
        match self {
            Self::Pane(ref p) if p.tabs.is_empty() => None,
            Self::Pane(_) => Some(self),
            Self::Pair {
                axis,
                size,
                children,
            } => {
                let [a, b] = *children;
                match (a.prune(), b.prune()) {
                    (Some(a), Some(b)) => Some(Self::Pair {
                        axis,
                        size,
                        children: Box::new([a, b]),
                    }),
                    (a, b) => a.or(b),
                }
            }
        }
    }
}

impl Tab {
    /// A key unique to this tab in this profile, for scroll state
    /// (`scroller::smooth_scoped`) that must not bleed into another tab or
    /// profile reusing the same id -- `next_query_id` and `next_object_id`
    /// each count from zero per profile, so a bare id collides across both
    /// kinds and across profiles.
    pub(crate) fn scroll_scope(&self, profile_id: &str) -> String {
        format!("{profile_id}-{self:?}")
    }
}

/// A chip of the tab strip. A file tab's is keyed by its path rather than its
/// tab, which is what lets a rename keep the chip where it stands.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TabKey {
    Unsaved(u64),
    File(PathBuf),
    Object(u64),
}

/// Untitled buffers, then file tabs, then objects, each kind in the order its
/// tabs were opened.
fn default_chips<'a>(
    queries: impl Iterator<Item = (u64, Option<&'a Path>)> + Clone,
    objects: impl Iterator<Item = u64>,
) -> Vec<TabKey> {
    queries
        .clone()
        .filter(|(_, path)| path.is_none())
        .map(|(id, _)| TabKey::Unsaved(id))
        .chain(queries.filter_map(|(_, path)| path.map(|path| TabKey::File(path.to_path_buf()))))
        .chain(objects.map(TabKey::Object))
        .collect()
}

/// `chips` in default order, rearranged by the order the strip was last left
/// in. A chip that order does not mention follows it.
fn strip_order(mut chips: Vec<TabKey>, order: &[TabKey]) -> Vec<TabKey> {
    let mut ordered: Vec<TabKey> = order
        .iter()
        .filter(|key| chips.contains(key))
        .cloned()
        .collect();
    chips.retain(|key| !ordered.contains(key));
    ordered.extend(chips);
    ordered
}

fn placed_last(mut order: Vec<TabKey>, key: TabKey) -> Vec<TabKey> {
    order.retain(|candidate| *candidate != key);
    order.push(key);
    order
}

fn moved(mut order: Vec<TabKey>, key: &TabKey, step: isize) -> Option<Vec<TabKey>> {
    let at = order.iter().position(|candidate| candidate == key)?;
    let to = at.checked_add_signed(step).filter(|to| *to < order.len())?;
    order.swap(at, to);
    Some(order)
}

/// The chip `step` places from `current` among `chips`, wrapping at either
/// end as cycling tabs does.
pub(crate) fn stepped<T: PartialEq + Copy>(chips: &[T], current: T, step: isize) -> Option<T> {
    let at = chips.iter().position(|chip| *chip == current).unwrap_or(0) as isize;
    chips
        .get((at + step).rem_euclid(chips.len().max(1) as isize) as usize)
        .copied()
}

/// The tab beside `closing` on the left, or on the right when it was the
/// first: the chip the eye is already next to.
fn neighbour(tabs: &[Tab], closing: Tab) -> Option<Tab> {
    let at = tabs.iter().position(|tab| *tab == closing)?;
    at.checked_sub(1)
        .and_then(|left| tabs.get(left))
        .or(tabs.get(at + 1))
        .copied()
}

/// Who orders a view's rows on a header click. Per view, because a table read
/// a page at a time and a query whose rows are all here want different
/// answers; a new view starts from the Default sorting setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Sorting {
    /// The click goes into the statement's `ORDER BY` and the statement runs
    /// again, so the top of the sort is the table's, not the page's.
    Server,
    /// The click reorders the rows already held, by these keys: column
    /// expressions as `filter::sort_expression` writes them, so they follow a
    /// column by name into the next result. Nothing runs, and the statement
    /// keeps whatever `ORDER BY` it had.
    Client(Vec<SortKey>),
}

impl Sorting {
    pub(crate) fn new(client: bool) -> Self {
        match client {
            true => Self::Client(Vec::new()),
            false => Self::Server,
        }
    }

    /// This sorting, but in memory where the engine has no server sort to
    /// offer (`Engine::sorts_on_server`).
    pub(crate) fn on(self, engine: Engine) -> Self {
        match (self, engine.sorts_on_server()) {
            (Self::Server, false) => Self::Client(Vec::new()),
            (sorting, _) => sorting,
        }
    }

    pub(crate) fn client_keys(&self) -> Option<&[SortKey]> {
        match self {
            Self::Client(keys) => Some(keys),
            Self::Server => None,
        }
    }

    /// Switch between the server and memory, carrying across `shown`, the
    /// keys the rows on screen are in. Into memory they become the sort; into
    /// the server they come back as what it must now be asked for, `None`
    /// when there are none and nothing needs to run.
    pub(crate) fn switch(&mut self, client: bool, shown: Vec<SortKey>) -> Option<Vec<SortKey>> {
        match (client, &*self) {
            (true, Self::Server) => {
                *self = Self::Client(shown);
                None
            }
            (false, Self::Client(_)) => {
                *self = Self::Server;
                (!shown.is_empty()).then_some(shown)
            }
            _ => None,
        }
    }

    /// What a snapshot keeps: see `StoredGrid::client_sort`.
    pub(crate) fn stored(&self) -> Option<Vec<(String, bool)>> {
        self.client_keys().map(|keys| {
            keys.iter()
                .map(|key| (key.expression.clone(), key.ascending))
                .collect()
        })
    }

    pub(crate) fn restored(stored: Option<&[(String, bool)]>) -> Self {
        match stored {
            Some(keys) => Self::Client(
                keys.iter()
                    .map(|(expression, ascending)| SortKey::new(expression.clone(), *ascending))
                    .collect(),
            ),
            None => Self::Server,
        }
    }
}

/// The file a query tab is bound to.
pub(crate) struct FileBinding {
    /// Resolved through every link ([`sql_file::canonical`]), so one file is
    /// one path however it was reached.
    pub(crate) path: PathBuf,
    /// The text as last read from or written to `path`, or `None` while
    /// nothing is there: a tab whose file has gone has unsaved work whatever
    /// it holds, and says the file was deleted.
    pub(crate) saved: Option<String>,
    pub(crate) bom: bool,
    /// `path`'s stamp as of that read or write, `None` while nothing is there.
    pub(crate) stamp: Option<sql_file::Stamp>,
    pub(crate) conflict: Option<Conflict>,
}

/// The file changed on disk while its tab held changes of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conflict {
    /// The tab's bar asks Reload or Keep Mine.
    Asking,
    /// Keep Mine: the stamp is the file's again, so Save asks before writing
    /// over what someone else wrote.
    KeptMine,
}

/// What a look at a file tab's file does to the tab.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Settle {
    Keep,
    /// The tab has nothing unsaved, so it takes the file as it is now.
    Reload,
    /// Raise the bar: reloading would lose what the tab holds.
    Ask,
    /// Nothing is there any more.
    Gone,
}

impl FileBinding {
    /// What a tab on this file does about `now`, the file's stamp as a look
    /// finds it, while it is `dirty` or not.
    pub(crate) fn settle(&self, now: Option<sql_file::Stamp>, dirty: bool) -> Settle {
        match now {
            _ if now == self.stamp => Settle::Keep,
            None => Settle::Gone,
            Some(_) if self.conflict == Some(Conflict::Asking) => Settle::Keep,
            Some(_) if dirty => Settle::Ask,
            Some(_) => Settle::Reload,
        }
    }

    /// Whether Save asks before writing over the file whose stamp is `now`:
    /// someone else wrote it since the tab last read or wrote it, or did and
    /// the user chose to keep their own text. A file that has gone has
    /// nothing to overwrite, whatever was kept; one that could not be
    /// stat'ed is asked about only over a known conflict, the write saying
    /// what is wrong.
    ///
    /// An equal stamp is not trusted alone: a coarse clock, or a tool that
    /// keeps timestamps, leaves a same-length edit with the old one. So the
    /// file's text and byte order mark (`on_disk`, `None` when it will not
    /// read) are compared with the saved text, under the 4 MB cap a cheap
    /// read.
    pub(crate) fn overwrites(
        &self,
        now: &std::io::Result<Option<sql_file::Stamp>>,
        on_disk: impl FnOnce() -> Option<(String, bool)>,
    ) -> bool {
        match now {
            Ok(None) => false,
            Ok(Some(now)) => {
                self.conflict.is_some()
                    || self.stamp != Some(*now)
                    || on_disk().as_ref().map(|(text, bom)| (text.as_str(), *bom))
                        != self.saved.as_deref().map(|saved| (saved, self.bom))
            }
            Err(_) => self.conflict.is_some(),
        }
    }
}

/// Whether a tab holding `text` has changes its file does not. Compared
/// against the saved text rather than set by an edit, so an undo back to it
/// clears the mark.
pub(crate) fn is_dirty(file: Option<&FileBinding>, text: &(impl PartialEq<str> + ?Sized)) -> bool {
    file.is_some_and(|file| file.saved.as_deref().is_none_or(|saved| text != saved))
}

/// When a view's edits are sent. `Classic`, the default, is how editing worked
/// before a view had a mode: cell edits are held until Save shows their
/// `UPDATE`s. `Draft` holds every edit until it is applied through the review.
/// `Row` sends a row's `UPDATE` as the row is left or saved, with no review.
/// Per view, because a table the user is correcting row by row and a result
/// they are drafting a batch against want different answers; a new view starts
/// from the Edit mode setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) enum EditMode {
    #[default]
    Classic,
    Draft,
    Row,
}

impl EditMode {
    /// This mode, but `Draft` where the target does not offer Row: Row is
    /// offered exactly where `Target::keeps_edits` holds, the targets whose edit
    /// send keeps the grid and is verified, so a Row send is never made on one
    /// that clears it. Classic and Draft are offered on every target.
    pub(crate) fn on(self, target: Target) -> Self {
        match (self, target.keeps_edits()) {
            (Self::Row, false) => Self::Draft,
            (mode, _) => mode,
        }
    }

    /// The modes a view on `target` can be put in, in menu order: the ones
    /// [`Self::on`] leaves as they are.
    pub(crate) fn offered(target: Target) -> impl Iterator<Item = Self> {
        Self::ALL
            .into_iter()
            .filter(move |mode| mode.on(target) == *mode)
    }
}

impl EditMode {
    pub(crate) const ALL: [EditMode; 3] = [EditMode::Classic, EditMode::Draft, EditMode::Row];

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Draft => "draft",
            Self::Row => "row",
        }
    }

    /// Absent or unknown is `Classic`, how every view edited before there was
    /// a choice.
    pub(crate) fn from_slug(slug: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|mode| Some(mode.slug()) == slug)
            .unwrap_or_default()
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Classic => crate::i18n::t("edit_mode.classic"),
            Self::Draft => crate::i18n::t("edit_mode.draft"),
            Self::Row => crate::i18n::t("edit_mode.row"),
        }
    }
}

/// Only Ready participates in the separate file-sharing confirmation.
/// A legacy scratch tab has no path hint and must go through the picker.
pub(crate) enum DataSource {
    None,
    Reconnect(Option<PathBuf>),
    // A temporarily missing drive must not erase the identity we can retry
    // on the next launch. This is never an agent grant.
    Unavailable(PathBuf, Option<String>),
    Checking(PathBuf, Option<String>),
    Ready(crate::db::data_file::DataFile),
}

/// One query buffer, and everything that belongs to it.
///
/// There used to be exactly one of these per profile, held directly on
/// `Session`, and opening a saved query swapped its text in place. That is why
/// `cmd+t` on a dirty scratch buffer persisted it and then cleared it: there
/// was nowhere else for it to be. A buffer is a tab now, the same way an object
/// is, and for the same reason -- addressed by id, so closing one cannot land
/// another's result in its grid.
pub(crate) struct QueryTab {
    pub(crate) id: u64,
    /// Restored local associations must be reverified independently of SQL.
    /// Access for agents requires a separate, matching grant.
    pub(crate) source: DataSource,
    pub(crate) file_shared: bool,
    pub(crate) editor: Entity<EditorState>,
    pub(crate) results: Entity<TableState<ResultGrid>>,
    pub(crate) query: QueryState,
    /// The file this buffer is bound to, or `None` for an untitled one. Only
    /// Save writes it: a quit or a switch writes the buffer to this tab's own
    /// scratch file either way.
    pub(crate) file: Option<FileBinding>,
    /// [`is_dirty`], as of the editor's last change. Held because the strip
    /// and the window's edited mark read it every frame, and a file can be
    /// megabytes long.
    pub(crate) dirty: bool,
    /// [`StoredText::scratch_unread`], for the tab's life: neither Save nor
    /// a close removes that file, the one copy of whatever it holds.
    pub(crate) scratch_unread: bool,
    /// The statement behind this tab's grid.
    ///
    /// Held rather than derived from the buffer, unlike the sort path, and a
    /// deliberate exception to that rule (in-grid editing spec, §4): applying
    /// edits appends the `UPDATE` to the buffer, so the cursor no longer sits on
    /// the `SELECT` and the text can no longer say where these rows came from.
    pub(crate) last_query: Option<String>,
    /// Where in the buffer the statement last sent from it began, and its
    /// text. Taken by the run it was sent for once that run starts, so a run
    /// the mode gate stopped, or one refused while another was in flight,
    /// cannot re-label the error already on screen.
    pub(crate) sent_from: Option<(usize, String)>,
    /// The same for the statement behind `query`: what places an error's
    /// position in the buffer. `None` when the buffer did not supply it, as
    /// for a grid edit's or a sort's.
    pub(crate) ran_from: Option<(usize, String)>,
    /// Whether this tab's snapshot has been looked for yet. Set on the first
    /// attempt whether or not one was found, so a tab reached a second time
    /// cannot read the disk again and put stale rows over live ones.
    pub(crate) hydrated: bool,
    /// The last plan this tab asked for, or `None` until it asks for one.
    ///
    /// Kept beside the grid rather than over it, so flipping to the plan and
    /// back does not cost a re-run of either. A failed `EXPLAIN` is not here:
    /// it is a `QueryState::Failed` like any other, shown where every other
    /// statement's error is shown.
    pub(crate) plan: Option<Explained>,
    /// Which of the two the results pane is showing. Deliberately not derived
    /// from `plan.is_some()`: a plan that has been read and flipped away from
    /// is still worth keeping to flip back to.
    pub(crate) showing_plan: bool,
    /// Whether the switcher's Messages chip is selected, in place of whichever
    /// result `queue.showing` names. A flag beside the index rather than a
    /// value of it, so selecting Messages leaves the result to come back to,
    /// and so a run with no queue at all can still offer it.
    pub(crate) showing_messages: bool,
    /// The multi-statement run this tab is part way through, or `None` for an
    /// ordinary single-statement run. `query` and `results` stay what they
    /// always were -- the slot being run or shown right now -- and the
    /// statements already finished are in `queue.done`.
    pub(crate) queue: Option<Queue>,
    /// The slot's own grid and state, set aside while one of the queue's
    /// earlier results stands in as the slot: an edit applied to that result
    /// runs, and its rows are read again, on the profile's own connection,
    /// which is the session its statement ran on.
    pub(crate) lent: Option<(Entity<TableState<ResultGrid>>, QueryState)>,
    /// How many queued results this tab was written with, until it is
    /// hydrated and `queue` holds them. Taken by `hydrate_tab`, so a tab the
    /// user never looks at still reports what is on disk and keeps the prune
    /// off its files.
    pub(crate) queued_results: usize,
    /// Who orders this tab's rows on a header click. Per tab rather than per
    /// result: a queue's results are one view, read through one switcher.
    pub(crate) sorting: Sorting,
    /// The format the Export menu, Ctrl+C and the context menu write this
    /// tab's result in. Kept across runs, as the sort is, and not persisted:
    /// a restored tab starts at TSV.
    pub(crate) export_format: crate::export::ExportFormat,
    /// How many rows of a statement's result this tab keeps, or `None` for
    /// all of them. Starts at the Settings row limit and is not persisted, so
    /// a limit picked for one tab lasts only as long as the tab does.
    pub(crate) row_limit: Option<usize>,
    /// Whether this tab's results pane is hidden, giving the editor the whole
    /// height. Per tab, like the row panel's fold, and not persisted. A run
    /// that has something to read clears it ([`reveals_results`]).
    pub(crate) results_hidden: bool,
    /// Which view the result pane shows, and what the JSON and Map views
    /// keep, for this open tab only.
    pub(crate) result_views: ResultViews,
    /// Whether this tab's row-inspector panel is folded away. Per tab, like
    /// the panel itself (see `RowPanel`), and not persisted.
    pub(crate) row_panel_folded: bool,
    /// Whether this tab's row panel shows inputs rather than values. Held as
    /// the fold is.
    pub(crate) row_panel_editing: bool,
    /// What this tab's row panel is filtered by. The field is one for the
    /// window (`RowPanel::search`); this is what it shows while the tab is in
    /// front. Not persisted.
    pub(crate) row_panel_filter: gpui::SharedString,
    /// The row-inspector split's state, per tab: a width dragged to in one
    /// tab must not resize another's. Not persisted -- a fresh tab always
    /// starts at the built-in default.
    pub(crate) row_panel_split: Entity<ResizableState>,
    /// The database, and where the engine picks one the schema, this tab was
    /// opened for with New Query Here, or `None` for a tab that runs on the
    /// profile's own session. Kept for good: running the tab puts its
    /// session back here, and never moves the profile's own database or
    /// schema.
    pub(crate) binding: Option<Binding>,
}

/// A plan, and what it is a plan of.
#[derive(Debug, PartialEq)]
pub(crate) struct Explained {
    pub(crate) plan: Plan,
    /// What `plan` means, derived once where the plan landed (or was restored)
    /// and only read from then on: the plan view draws from it, and the compact
    /// form prints from the same field.
    pub(crate) analysis: Analysis,
    pub(crate) mode: ExplainMode,
    /// The statement that was explained. Held because it is not necessarily
    /// what the buffer says any more -- the user is free to keep typing, and a
    /// plan that silently re-labels itself against edited text would be
    /// describing a statement nobody ran.
    pub(crate) sql: String,
    /// Typed by the user as an `EXPLAIN` rather than asked of the Explain
    /// command. Its rows are the grid's own, so there is no other Data to
    /// flip to.
    pub(crate) typed: bool,
    /// The Explain command's answer as it arrived, which the grid never holds,
    /// kept for the snapshot to parse again. Empty for a typed plan, whose
    /// rows are the grid's.
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Row>,
}

impl Explained {
    /// A plan an `engine` printed, read once into its [`Analysis`].
    pub(crate) fn new(
        engine: Engine,
        plan: Plan,
        mode: ExplainMode,
        sql: String,
        typed: bool,
        columns: Vec<String>,
        rows: Vec<Row>,
    ) -> Self {
        Self {
            analysis: Analysis::new(&plan, engine),
            plan,
            mode,
            sql,
            typed,
            columns,
            rows,
        }
    }

    pub(crate) fn stored(&self, showing: bool) -> store::StoredPlan {
        store::StoredPlan {
            mode: self.mode,
            sql: self.sql.clone(),
            typed: self.typed,
            showing,
            columns: self.columns.clone(),
            rows: self
                .rows
                .iter()
                .take(store::GRID_ROW_CAP)
                .cloned()
                .collect(),
        }
    }

    /// The plan a snapshot was written beside, parsed again from the rows it
    /// came from, and whether it was the one on screen. The engine comes from
    /// the profile the snapshot is restored into, never from the snapshot.
    pub(crate) fn restored(grid: &store::StoredGrid, engine: Engine) -> Option<(Self, bool)> {
        let stored = grid.plan.as_ref()?;
        let (columns, rows) = match stored.typed {
            true => (&grid.columns, &grid.rows),
            false => (&stored.columns, &stored.rows),
        };
        let explained = Self::new(
            engine,
            explain::parse(columns, rows),
            stored.mode,
            stored.sql.clone(),
            stored.typed,
            stored.columns.clone(),
            stored.rows.clone(),
        );
        Some((explained, stored.showing))
    }
}

/// The statements a selection covers, run one at a time, and what each has
/// produced so far.
///
/// The buffer text is held rather than read back when a statement is sent:
/// the user is free to keep typing while the queue runs, and every range in
/// `remaining` is an offset into the text as it was when Run was
/// pressed.
///
/// Generic over the grid only so its bookkeeping can be checked without a
/// window to build one in.
pub(crate) struct Queue<G = Entity<TableState<ResultGrid>>> {
    pub(crate) sql: String,
    /// Statements not yet sent, in order.
    pub(crate) remaining: Vec<Range<usize>>,
    /// One per statement already run, in order; for a queue run at once,
    /// one per statement from the start, waiting in `Idle` until it is sent.
    pub(crate) done: Vec<Finished<G>>,
    /// Which of `done` is the result on screen, or `done.len()` for the
    /// statement still in flight, whose result is in the tab's own slot.
    ///
    /// A queue's results are read from `done` rather than swapped into the
    /// tab's `query`/`results`, so the slot a run writes to is never the slot
    /// the user is looking at. That is the whole reason an earlier result can
    /// be read while a later statement is still running.
    pub(crate) showing: usize,
    /// Whether a statement this queue sent is still out.
    ///
    /// Load-bearing: a finished queue stays on the tab so its results can be
    /// switched between, and every completion on that tab reaches the queue.
    /// Without this an ordinary Run, a header sort or a grid edit on such a
    /// tab would land in `done` as another of the queue's statements.
    pub(crate) awaiting: bool,
    /// One empty grid per later statement in a sequential queue. Extra sets
    /// get their own grids when the submission lands, so they cannot use up
    /// the grids reserved for statements that have yet to run.
    pub(crate) spare: Vec<G>,
}

/// A statement of a queue running at once with others, as it was issued: to
/// which profile's connection, for which run (the token in the tab's slot,
/// which names the run; each statement is stopped by a token of its own), and
/// where it starts in [`Queue::sql`]. The profile is named rather than taken to be the
/// one in front, which the user may have switched away from by the time it
/// lands.
#[derive(Clone)]
pub(crate) struct Lane {
    pub(crate) profile: String,
    pub(crate) generation: u64,
    pub(crate) run: CancelToken,
    pub(crate) start: usize,
}

/// One statement of a queue that has run, with the result it produced.
pub(crate) struct Finished<G = Entity<TableState<ResultGrid>>> {
    /// The statement that produced this result, which is both what the chip is
    /// labelled from and what the snapshot carries. Held rather than sliced out
    /// of [`Queue::sql`] on demand because a queue restored from disk has no
    /// text to slice: the statements are gone and the results are not.
    pub(crate) sql: String,
    /// Where the statement begins in [`Queue::sql`].
    pub(crate) start: usize,
    pub(crate) state: QueryState,
    pub(crate) grid: G,
}

impl<G: Clone> Queue<G> {
    /// How many of the statements already in `done` were committed, said
    /// beside the failure of the one after them, which leaves them in place.
    /// Only when that is certain: never with a transaction open, a session
    /// setting changed (one may have turned autocommit off), or a statement
    /// of the queue's own having opened or ended a transaction or run a
    /// procedure or block that may have.
    pub(crate) fn committed_note(&self, engine: Engine, uncertain: bool) -> Option<String> {
        if uncertain
            || self.done.iter().any(|finished| {
                sql::leaves(engine, &finished.sql).transaction.is_some()
                    || sql::runs_unseen(engine, &finished.sql)
            })
        {
            return None;
        }
        let committed = self
            .done
            .iter()
            .filter(|finished| {
                matches!(
                    finished.state,
                    QueryState::Complete { .. } | QueryState::Explained { .. }
                )
            })
            .count();
        match committed {
            0 => None,
            1 => Some(crate::i18n::t("session.1_statement_before_it_was_already_committed").into()),
            n => Some(crate::i18n::tf(
                "session.statements_before_it_were_already_committed",
                &[("n", &n)],
            )),
        }
    }

    /// Whether its statements are running at once and not all back yet. Each
    /// is then in a slot of its own in `done`, which is what the status bar
    /// reads and Cancel stops, where a queue run in turn has its one statement
    /// out in the tab's slot.
    pub(crate) fn at_once(&self) -> bool {
        self.done.iter().any(|finished| {
            matches!(
                finished.state,
                QueryState::Running { .. } | QueryState::Idle
            )
        })
    }

    /// Where in `done` a statement running at once with others has its
    /// entry: found by where it starts, not by position, since a batch that
    /// lands more than one set puts results ahead of those still running.
    pub(crate) fn lane(&self, start: usize) -> Option<usize> {
        self.done
            .iter()
            .position(|finished| finished.start == start)
    }

    /// A standalone submission opens its result picker on the first set.
    /// A queue already in progress keeps following its newest result unless
    /// the user has selected an earlier one.
    pub(crate) fn land_statement(&mut self, first: Finished<G>, rest: Vec<Finished<G>>) {
        let first_at = self.done.len();
        let standalone = self.done.is_empty() && self.remaining.is_empty();
        self.done.push(first);
        self.done.extend(rest);
        if self.showing >= first_at {
            self.showing = if standalone {
                first_at
            } else {
                self.done.len() - 1
            };
        }
    }

    /// Insert the submission's later sets beside its first. Keep the result
    /// being read on screen even if some sets land ahead of it.
    pub(crate) fn land_sets(&mut self, at: usize, rest: Vec<Finished<G>>) {
        if self.showing >= at {
            self.showing += rest.len();
        }
        self.done.splice(at..at, rest);
    }
}

impl<G: PartialEq> Queue<G> {
    /// Where the tab's slot sits in the strip: its entry in `done`, or one
    /// past the end for a slot that is none of them, which `QueryTab::shown`
    /// reads as the slot itself.
    pub(crate) fn slot_index(&self, slot: &G) -> usize {
        self.done
            .iter()
            .position(|finished| finished.grid == *slot)
            .unwrap_or(self.done.len())
    }
}

/// Whether the plan is what the pane shows. Messages selected over it win, as
/// the chip the user last picked; and only over the slot's result, the one
/// the plan was asked of, so picking another of a queue's results shows it.
pub(crate) fn plan_in_front(showing_plan: bool, messages_shown: bool, on_slot: bool) -> bool {
    showing_plan && !messages_shown && on_slot
}

/// `QueryTab::lend`, over the fields it touches so it is checkable without
/// a window. A result already in the slot is not lent again, and an existing
/// loan is kept, since a second would set the borrowed result aside as the
/// slot's own.
fn lend_slot<G: Clone + PartialEq>(
    queue: Option<&Queue<G>>,
    index: usize,
    (results, query): (&mut G, &mut QueryState),
    lent: &mut Option<(G, QueryState)>,
) {
    if lent.is_some() {
        return;
    }
    let Some(finished) = queue.and_then(|queue| queue.done.get(index)) else {
        return;
    };
    if finished.grid == *results {
        return;
    }
    let grid = std::mem::replace(results, finished.grid.clone());
    let state = std::mem::replace(query, finished.state.clone());
    *lent = Some((grid, state));
}

/// `QueryTab::give_back`. The lent result keeps the state its run ended in.
/// An abandoned run (still `Running`, or idled by `drop_stale_run`) has
/// already blanked its grid, so the result says so rather than keep a row
/// count it no longer shows -- and never `Idle`, which a queue reads as a
/// statement still waiting to be sent.
fn give_slot_back<G: PartialEq>(
    queue: Option<&mut Queue<G>>,
    (results, query): (&mut G, &mut QueryState),
    lent: &mut Option<(G, QueryState)>,
) {
    let Some((grid, state)) = lent.take() else {
        return;
    };
    let borrowed = std::mem::replace(results, grid);
    let left = match std::mem::replace(query, state) {
        QueryState::Running { .. } | QueryState::Idle => QueryState::Failed(DbError {
            message: crate::i18n::t("session.this_result_was_interrupted_run_the_statement").into(),
            position: None,
        }),
        left => left,
    };
    if let Some(finished) = queue.and_then(|queue| {
        queue
            .done
            .iter_mut()
            .find(|finished| finished.grid == borrowed)
    }) {
        finished.state = left;
    }
}

/// `QueryTab::apply_refresh`: on a queue's earlier result, that result read
/// again in its own place; otherwise the statement behind the slot. `None`
/// where dbdelve cannot say which statement produced the rows, as for a
/// batch's set after its first, which has none of its own to ask again.
fn apply_refresh<G: Clone + PartialEq>(
    queue: Option<&Queue<G>>,
    slot: &G,
    last_query: Option<&String>,
) -> Option<Refresh> {
    let earlier = queue.and_then(|queue| {
        let finished = queue.done.get(queue.showing)?;
        (finished.grid != *slot).then_some((queue, finished))
    });
    match earlier {
        Some((queue, finished)) => {
            (queue.lane(finished.start) == Some(queue.showing)).then(|| Refresh::Earlier {
                index: queue.showing,
                sql: finished.sql.clone(),
                verify: None,
            })
        }
        None => last_query
            .cloned()
            .map(|sql| Refresh::Statement { sql, verify: None }),
    }
}

/// One statement's share of a run's server messages.
#[derive(Debug, PartialEq)]
pub(crate) struct Said<'a> {
    /// Where its chip sits in the switcher.
    pub(crate) index: usize,
    pub(crate) sql: &'a str,
    pub(crate) messages: &'a [String],
}

/// `QueryTab::messages`, over the fields it reads so it is checkable without
/// a window: each of a queue's results, read as its chip reads it, or with no
/// queue the slot's own, and only those the server said something during.
fn run_messages<'a, G: PartialEq>(
    queue: Option<&'a Queue<G>>,
    (results, query): (&G, &'a QueryState),
    ran: Option<&'a str>,
) -> Vec<Said<'a>> {
    let said: Vec<Said<'a>> = match queue {
        Some(queue) => queue
            .done
            .iter()
            .enumerate()
            .map(|(index, finished)| Said {
                index,
                sql: &finished.sql,
                messages: match finished.grid == *results {
                    true => query.messages(),
                    false => finished.state.messages(),
                },
            })
            .collect(),
        None => vec![Said {
            index: 0,
            sql: ran.unwrap_or_default(),
            messages: query.messages(),
        }],
    };
    said.into_iter()
        .filter(|said| !said.messages.is_empty())
        .collect()
}

const QUERY_LABEL_LIMIT: usize = 32;

/// A statement as a switcher chip reads it: whitespace collapsed, clipped to
/// what a chip can hold.
pub(crate) fn query_label(statement: &str) -> String {
    crate::ui::clipped_line(statement, QUERY_LABEL_LIMIT)
}

/// What a finished statement leaves a queue to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Next(Range<usize>),
    /// The statement failed with more to run, so the user decides whether the
    /// rest still runs.
    Ask,
    Finished,
}

/// Split out of the completion handler so the one branch the queue turns on is
/// checkable without a window.
pub(crate) fn next_step(failed: bool, remaining: &[Range<usize>]) -> Step {
    match remaining.first() {
        // Nothing follows the failure, so there is nothing to decide.
        None => Step::Finished,
        Some(_) if failed => Step::Ask,
        Some(next) => Step::Next(next.clone()),
    }
}

/// How many of a queue's statements run at once, each on a connection of its
/// own; the rest start as those finish. A bound on what one Run asks of the
/// server's connection limit.
pub(crate) const STATEMENTS_AT_ONCE: usize = 8;

/// Whether a queue's statements can all go out at once rather than in turn:
/// only when each is a plain read the gate lets through as it stands, and
/// (`Profile::in_turn`, asked separately so it can be said) nothing run on the
/// session so far makes a fresh connection read differently from it. Anything
/// else runs in turn, as it always has.
pub(crate) fn runs_at_once(engine: Engine, mode: Mode, statements: &[&str]) -> bool {
    statements.iter().all(|statement| {
        sql::plain_read(engine, statement)
            && sql::gate(&sql::classify(engine, statement), mode, &[]).is_none()
    })
}

impl QueryTab {
    pub(crate) fn data_file(&self) -> Option<&crate::db::data_file::DataFile> {
        match &self.source {
            DataSource::Ready(file) => Some(file),
            _ => None,
        }
    }

    pub(crate) fn can_reconnect(&self) -> bool {
        matches!(
            self.source,
            DataSource::Reconnect(_) | DataSource::Unavailable(..)
        )
    }

    pub(crate) fn data_file_hint(&self) -> Option<&Path> {
        match &self.source {
            DataSource::Ready(file) => Some(file.path()),
            DataSource::Reconnect(hint) => hint.as_deref(),
            DataSource::Checking(path, _) | DataSource::Unavailable(path, _) => Some(path),
            DataSource::None => None,
        }
    }

    fn grids(&self) -> impl Iterator<Item = &Entity<TableState<ResultGrid>>> {
        std::iter::once(&self.results)
            .chain(self.lent.iter().map(|(grid, _)| grid))
            .chain(
                self.queue
                    .iter()
                    .flat_map(|queue| queue.done.iter().map(|finished| &finished.grid)),
            )
    }

    /// Whether the results pane offers Data and Plan to flip between.
    pub(crate) fn flips_to_plan(&self) -> bool {
        self.plan.as_ref().is_some_and(|plan| !plan.typed)
    }

    /// The result on screen: whichever of a queue's finished statements the
    /// switcher has selected, else the tab's own slot, which is what a run
    /// writes into.
    pub(crate) fn shown(&self) -> (&QueryState, &Entity<TableState<ResultGrid>>) {
        match self
            .queue
            .as_ref()
            .and_then(|queue| queue.done.get(queue.showing))
        {
            Some(finished) => (self.state_of(finished), &finished.grid),
            None => (&self.query, &self.results),
        }
    }

    /// A queue's result as its chip reads it: the slot's live state for the
    /// result whose grid is the slot, which a run on it (an edit applied
    /// there, a refresh, a sort) is writing, and its own for the rest.
    pub(crate) fn state_of<'a>(&'a self, finished: &'a Finished) -> &'a QueryState {
        match finished.grid == self.results {
            true => &self.query,
            false => &finished.state,
        }
    }

    /// What the server said during this tab's run, statement by statement.
    pub(crate) fn messages(&self) -> Vec<Said<'_>> {
        run_messages(
            self.queue.as_ref(),
            (&self.results, &self.query),
            self.ran_from.as_ref().map(|(_, sql)| sql.as_str()),
        )
    }

    /// What the result switcher's chips select, left to right: a result by
    /// its index, then `None` for Messages. A statement not yet sent is not
    /// one, and neither is anything while the switcher is not drawn.
    pub(crate) fn switcher_chips(&self) -> Vec<Option<usize>> {
        let mut chips: Vec<Option<usize>> = match &self.queue {
            Some(queue) => queue
                .done
                .iter()
                .enumerate()
                .filter(|(_, finished)| !matches!(self.state_of(finished), QueryState::Idle))
                .map(|(index, _)| Some(index))
                .chain(queue.awaiting.then_some(Some(queue.done.len())))
                .collect(),
            None => vec![Some(0)],
        };
        if self.messages().is_empty() {
            if self.queue.is_none() {
                return Vec::new();
            }
        } else {
            chips.push(None);
        }
        if chips.len() < 2 {
            return Vec::new();
        }
        chips
    }

    /// The switcher chip selected, in the terms of [`QueryTab::switcher_chips`].
    pub(crate) fn switcher_selected(&self) -> Option<usize> {
        match self.messages_shown() {
            true => None,
            false => Some(self.queue.as_ref().map_or(0, |queue| queue.showing)),
        }
    }

    /// Whether the pane is showing the run's messages rather than a result.
    /// Read through the messages themselves, so Messages left selected over a
    /// run that has since said nothing falls back to its result rather than
    /// an empty list.
    pub(crate) fn messages_shown(&self) -> bool {
        self.showing_messages && !self.messages().is_empty()
    }

    /// The plan, when it is what the results pane shows (`plan_in_front`).
    pub(crate) fn plan_shown(&self) -> Option<&Explained> {
        let on_slot = *self.shown().1 == self.results;
        plan_in_front(self.showing_plan, self.messages_shown(), on_slot)
            .then_some(self.plan.as_ref())
            .flatten()
    }

    /// Bring the slot's result to the front, for a plan of it to be read.
    /// Whether that moved the switcher off another result.
    pub(crate) fn show_slot(&mut self) -> bool {
        self.showing_messages = false;
        let Some(queue) = &mut self.queue else {
            return false;
        };
        let slot = queue.slot_index(&self.results);
        std::mem::replace(&mut queue.showing, slot) != slot
    }

    /// Make the queue's result at `index` the slot, for a run on its rows.
    pub(crate) fn lend(&mut self, index: usize) {
        lend_slot(
            self.queue.as_ref(),
            index,
            (&mut self.results, &mut self.query),
            &mut self.lent,
        );
    }

    /// Put the slot back once the run on a lent result has ended.
    pub(crate) fn give_back(&mut self) {
        give_slot_back(
            self.queue.as_mut(),
            (&mut self.results, &mut self.query),
            &mut self.lent,
        );
    }

    /// What runs after an edit applied to the rows on screen.
    pub(crate) fn apply_refresh(&self) -> Option<Refresh> {
        apply_refresh(self.queue.as_ref(), &self.results, self.last_query.as_ref())
    }

    /// The statement behind the restored rows in front, and the queue slot
    /// to lend for its re-read if those rows are in a separate grid.
    pub(crate) fn snapshot_refresh(
        &self,
        engine: Engine,
        cx: &App,
    ) -> Option<(Option<usize>, &str)> {
        let index = self.queue.as_ref().and_then(|queue| {
            let finished = queue.done.get(queue.showing)?;
            (finished.grid != self.results).then_some(queue.showing)
        });
        let (sql, _) = self.snapshot_read_at(index, engine, cx)?;
        Some((index, sql))
    }

    /// A reconnect can land with another chip in front. Recheck the slot
    /// the user confirmed, including whether a lane can still reach it.
    pub(crate) fn snapshot_read_at(
        &self,
        index: Option<usize>,
        engine: Engine,
        cx: &App,
    ) -> Option<(&str, (u64, u64))> {
        let (results, sql) = match index {
            Some(index) => {
                let queue = self.queue.as_ref()?;
                let finished = queue.done.get(index)?;
                if finished.grid == self.results || queue.lane(finished.start) != Some(index) {
                    return None;
                }
                (&finished.grid, finished.sql.as_str())
            }
            None => (&self.results, self.last_query.as_deref()?),
        };
        let grid = results.read(cx).delegate();
        (grid.has_json_rows() && sql::snapshot_read(engine, sql))
            .then_some((sql, grid.fetched_revision()))
    }

    /// Read one stored buffer back off disk.
    ///
    /// Returns the message rather than reporting it: several tabs are restored
    /// at once and the session shows one notice, so the caller decides which
    /// failure is the one worth saying. A buffer that could not be read is
    /// empty either way, and silence would make it look like it never held
    /// anything.
    pub(crate) fn restore(
        profile_id: &str,
        stored: &store::StoredQueryTab,
        engine: Engine,
        sorting: Sorting,
        row_limit: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> (Self, Option<String>) {
        let StoredText {
            file,
            text,
            notice,
            scratch_unread,
        } = stored_text(profile_id, stored);
        // Older builds saved only a scratch buffer. Offer the picker on
        // nonempty restored scratch tabs without interpreting their SQL.
        let reconnect = stored.data_file_hint.is_some() || (file.is_none() && !text.is_empty());
        let mut tab = Self::new(
            profile_id, stored.id, text, file, engine, sorting, row_limit, window, cx,
        );
        if reconnect {
            tab.source = match (&stored.data_file_hint, &stored.data_file_stamp) {
                (Some(path), Some(stamp)) if tab.file.is_none() && engine == Engine::DuckDb => {
                    DataSource::Checking(path.clone(), Some(stamp.clone()))
                }
                _ => DataSource::Reconnect(stored.data_file_hint.clone()),
            };
        }
        tab.scratch_unread = scratch_unread;
        tab.queued_results = stored.queued_results;
        // Kept as written, and handed to the driver as data on the first
        // run: a database the server no longer has fails that run with the
        // open's own words, and the tab stays bound to it.
        tab.binding = stored
            .database
            .clone()
            .filter(|database| !database.is_empty())
            .map(|database| Binding {
                database,
                schema: stored.schema.clone().filter(|schema| !schema.is_empty()),
            });
        (tab, notice)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        profile_id: &str,
        id: u64,
        text: String,
        file: Option<FileBinding>,
        engine: Engine,
        sorting: Sorting,
        row_limit: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let dirty = is_dirty(file.as_ref(), &text);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(engine.syntax().highlighter())
                .soft_wrap(false)
                .placeholder(engine.syntax().placeholder())
                .default_value(text)
        });
        cx.subscribe(&editor, {
            let profile_id = profile_id.to_string();
            move |workspace, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    workspace.buffer_changed(&profile_id, id, cx);
                }
            }
        })
        .detach();
        completion::close_past_literal(&editor, cx);
        Self {
            id,
            editor,
            results: result_grid::new_grid(window, cx),
            query: QueryState::Idle,
            file,
            source: DataSource::None,
            file_shared: false,
            dirty,
            scratch_unread: false,
            last_query: None,
            sent_from: None,
            ran_from: None,
            hydrated: false,
            plan: None,
            // A restored queue is rebuilt in `hydrate_tab`, which has the
            // window its grids need; it is never part way through, since
            // nothing of a run in flight is kept.
            queue: None,
            lent: None,
            queued_results: 0,
            sorting: sorting.on(engine),
            export_format: crate::export::ExportFormat::default(),
            row_limit,
            showing_plan: false,
            showing_messages: false,
            results_hidden: false,
            result_views: Default::default(),
            row_panel_folded: false,
            row_panel_editing: false,
            row_panel_filter: Default::default(),
            row_panel_split: cx.new(|_| ResizableState::default()),
            binding: None,
        }
    }

    /// Whether [`Self::dirty`] moved, read again off the editor.
    pub(crate) fn refresh_dirty(&mut self, cx: &App) -> bool {
        // The rope compares chunks directly and rejects a length mismatch
        // without flattening the entire document on every edit.
        let dirty = is_dirty(self.file.as_ref(), self.editor.read(cx).text());
        std::mem::replace(&mut self.dirty, dirty) != dirty
    }

    /// The file's name without its extension, as its chip shows it.
    pub(crate) fn file_stem(&self) -> Option<String> {
        let path = &self.file.as_ref()?.path;
        Some(
            path.file_stem()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
        )
    }

    pub(crate) fn stored(&self, active: bool) -> store::StoredQueryTab {
        store::StoredQueryTab {
            id: self.id,
            name: None,
            path: self.file.as_ref().map(|file| file.path.clone()),
            data_file_stamp: match &self.source {
                DataSource::Ready(file) => Some(file.stamp.clone()),
                DataSource::Checking(_, stamp) | DataSource::Unavailable(_, stamp) => stamp.clone(),
                _ => None,
            },
            data_file_hint: self
                .data_file_hint()
                .filter(|p| p.to_str().is_some())
                .map(Path::to_owned),
            active,
            // The live queue is the truth once there is one; until the tab is
            // hydrated, what was written last time is.
            queued_results: self
                .queue
                .as_ref()
                .map_or(self.queued_results, |queue| queue.done.len()),
            database: self
                .binding
                .as_ref()
                .map(|binding| binding.database.clone()),
            schema: self
                .binding
                .as_ref()
                .and_then(|binding| binding.schema.clone()),
            // Only for a dirty tab: a clean one has nothing to lose to a file
            // changed while the app was closed. Always for one, a gone file's
            // as empty, since a dirty file tab stored without it is how
            // `stored_text` knows a scratch beside it is not its own.
            saved_hash: self.file.as_ref().filter(|_| self.dirty).map(|file| {
                sql_file::text_hash(file.saved.as_deref().unwrap_or_default(), file.bom)
            }),
            kept_mine: self
                .file
                .as_ref()
                .is_some_and(|file| file.conflict == Some(Conflict::KeptMine)),
            asking: self
                .file
                .as_ref()
                .is_some_and(|file| file.conflict == Some(Conflict::Asking)),
        }
    }
}

/// An opened database object. It stays in the tab strip until it is closed, so
/// coming back to a table does not mean finding it in the explorer again.
pub(crate) struct ObjectTab {
    pub(crate) id: u64,
    pub(crate) schema: String,
    /// A relation's name, or a routine's name with its argument types — which
    /// is the only thing that tells two overloads of one function apart.
    pub(crate) name: String,
    /// `None` for a diagram, which is no sidebar row and must never answer
    /// for one.
    pub(crate) kind: Option<ObjectKind>,
    /// The database of the connection's server this tab's object is in, as the
    /// server listed it, or `None` for the connection's own. Every read and
    /// write the tab makes runs on that database's session
    /// ([`Profile::connection_for`]).
    pub(crate) database: Option<String>,
    pub(crate) body: ObjectBody,
    /// What a relation's rows are written as, as a query tab's is.
    pub(crate) export_format: crate::export::ExportFormat,
}

impl ObjectTab {
    /// Whether New row is offered here: on a relation the engine inserts into.
    pub(crate) fn takes_inserts(&self, target: Target) -> bool {
        matches!(self.kind, Some(ObjectKind::Relation(kind)) if target.takes_inserts(kind))
    }

    /// Whether Import Rows is offered here.
    pub(crate) fn takes_imports(&self, target: Target) -> bool {
        matches!(self.kind, Some(ObjectKind::Relation(kind)) if target.takes_imports(kind))
    }

    /// What the tab strip calls the tab: its relation's or routine's name, and
    /// a diagram's schema, since a diagram's own name is kept blank.
    pub(crate) fn label(&self) -> &str {
        match &self.body {
            ObjectBody::Board(board) => board.title(),
            ObjectBody::Diagram { .. } => &self.schema,
            ObjectBody::Relation { .. }
            | ObjectBody::Routine(_)
            | ObjectBody::Structure { .. }
            | ObjectBody::Users { .. } => &self.name,
        }
    }

    /// The `WHERE` this tab reads the relation under, and `""` for a routine
    /// and for an unfiltered relation -- which is what makes an unfiltered tab
    /// dedupe exactly as it did before the filter joined the key.
    pub(crate) fn filter(&self) -> &str {
        match &self.body {
            ObjectBody::Relation { filter, .. } => filter,
            ObjectBody::Routine(_)
            | ObjectBody::Structure { .. }
            | ObjectBody::Board(_)
            | ObjectBody::Diagram { .. }
            | ObjectBody::Users { .. } => "",
        }
    }

    /// The bars this tab's `WHERE` was derived from, the ones that narrow
    /// something only.
    pub(crate) fn filters(&self, engine: Engine) -> Vec<store::StoredFilter> {
        match &self.body {
            ObjectBody::Relation { filters, .. } => applied_filters(engine, &filter_bars(filters))
                .iter()
                .map(stored_filter)
                .collect(),
            ObjectBody::Routine(_)
            | ObjectBody::Structure { .. }
            | ObjectBody::Board(_)
            | ObjectBody::Diagram { .. }
            | ObjectBody::Users { .. } => Vec::new(),
        }
    }

    pub(crate) fn stored(&self, engine: Engine, cx: &gpui::App) -> store::StoredObject {
        let diagram_view = match &self.body {
            ObjectBody::Diagram { view, .. } => Some(view.read(cx).stored()),
            ObjectBody::Board(_)
            | ObjectBody::Relation { .. }
            | ObjectBody::Routine(_)
            | ObjectBody::Structure { .. }
            | ObjectBody::Users { .. } => None,
        };
        store::StoredObject {
            database: self.database.clone(),
            schema: self.schema.clone(),
            name: self.name.clone(),
            filter: self.filter().to_string(),
            filter_engine: (!self.filter().is_empty()).then(|| engine.as_str().to_string()),
            origin: match &self.body {
                ObjectBody::Structure { origin, .. } => origin.clone(),
                ObjectBody::Relation { .. }
                | ObjectBody::Routine(_)
                | ObjectBody::Board(_)
                | ObjectBody::Diagram { .. }
                | ObjectBody::Users { .. } => None,
            },
            // Nothing writes the two-field rows an older build did; they are
            // read once on the way in and superseded by `bars` on this save.
            filters: Vec::new(),
            bars: self.filters(engine),
            routine: matches!(self.kind, Some(ObjectKind::Routine(_))),
            structure: matches!(self.body, ObjectBody::Structure { .. }),
            diagram: diagram_view.is_some(),
            diagram_view,
            kind: match self.kind {
                Some(ObjectKind::Relation(kind)) => kind,
                // A sequence opens no tab, so this is never stored.
                Some(ObjectKind::Routine(_) | ObjectKind::Sequence) | None => {
                    RelationKind::default()
                }
            },
            active: false,
        }
    }
}

/// What the explorer -- or a session read back from disk -- hands over to open
/// a tab. A routine arrives as the catalog has it.
pub(crate) enum OpenedObject {
    Relation {
        schema: String,
        name: String,
        kind: RelationKind,
        /// The `WHERE` the tab opens under, empty for the whole relation. Part
        /// of the tab's identity (spec §6.3), so following a key opens a tab
        /// beside the relation's own rather than taking it over.
        filter: String,
        /// The bars `filter` was derived from, so the tab opens with the
        /// controls that produced it rather than with an expression nothing can
        /// edit. Derived and expression travel together for the length of the
        /// open: nothing parses one back into the other.
        filters: Vec<FilterBar>,
    },
    Structure {
        schema: String,
        name: String,
        kind: RelationKind,
        /// See `ObjectBody::Structure`'s.
        origin: Option<String>,
    },
    Routine {
        schema: String,
        routine: Routine,
    },
}

impl OpenedObject {
    pub(crate) fn schema(&self) -> &str {
        match self {
            Self::Relation { schema, .. }
            | Self::Structure { schema, .. }
            | Self::Routine { schema, .. } => schema,
        }
    }

    pub(crate) fn name(&self) -> String {
        match self {
            Self::Relation { name, .. } | Self::Structure { name, .. } => name.clone(),
            Self::Routine { routine, .. } => routine_name(routine),
        }
    }

    pub(crate) fn kind(&self) -> ObjectKind {
        match self {
            Self::Relation { kind, .. } | Self::Structure { kind, .. } => {
                ObjectKind::Relation(*kind)
            }
            Self::Routine { routine, .. } => ObjectKind::Routine(routine.kind),
        }
    }

    pub(crate) fn filter(&self) -> &str {
        match self {
            Self::Relation { filter, .. } => filter,
            Self::Structure { .. } | Self::Routine { .. } => "",
        }
    }

    pub(crate) fn resolve(
        engine: Engine,
        catalog: &Catalog,
        stored: &store::StoredObject,
    ) -> Option<Self> {
        let schema = catalog
            .schemas
            .iter()
            .find(|schema| schema.name == stored.schema)?;
        if stored.routine {
            let routine = schema
                .routines
                .iter()
                .find(|routine| matches_routine_name(routine, &stored.name))?;
            Some(Self::Routine {
                schema: schema.name.clone(),
                routine: routine.clone(),
            })
        } else {
            let relation = schema
                .relations
                .iter()
                .find(|relation| relation.name == stored.name)?;
            let (filter, filters) = restored_filter(engine, stored);
            Some(Self::Relation {
                schema: schema.name.clone(),
                name: relation.name.clone(),
                kind: relation.kind,
                filter,
                filters,
            })
        }
    }
}

/// The tab an object would reuse, if it has one. Dedup is on
/// `(database, schema, name, filter)` rather than `(schema, name)` (spec
/// §6.3), so `customers` and `customers WHERE id = 42` are two tabs, and
/// `main.t` under two databases of one server is two. Fed an iterator
/// rather than a session, so the invariant has a test that needs no window.
pub(crate) fn matching_tab<'a>(
    open: impl Iterator<Item = (u64, Option<&'a str>, &'a str, &'a str, &'a str)>,
    database: Option<&str>,
    schema: &str,
    name: &str,
    filter: &str,
) -> Option<u64> {
    open.filter(
        |(_, candidate_database, candidate_schema, candidate_name, candidate_filter)| {
            *candidate_database == database
                && *candidate_schema == schema
                && *candidate_name == name
                && *candidate_filter == filter
        },
    )
    .map(|(id, ..)| id)
    .next()
}

/// What the catalog says a relation is. The only authority on it: a stored
/// tab's kind is a cache of this, and can be a default rather than a kind.
///
/// A relation a table list left out of the catalog is still answered, from the
/// record the narrowing kept: a tab on one keeps the right icon.
pub(crate) fn relation_kind(catalog: &Catalog, schema: &str, name: &str) -> Option<RelationKind> {
    catalog_relation(catalog, schema, name)
        .map(|relation| relation.kind)
        .or_else(|| {
            let hidden = catalog.hidden_relations.get(schema)?;
            hidden
                .iter()
                .find(|(hidden, _)| hidden == name)
                .map(|(_, kind)| *kind)
        })
}

pub(crate) fn catalog_relation<'a>(
    catalog: &'a Catalog,
    schema: &str,
    name: &str,
) -> Option<&'a Relation> {
    catalog
        .schemas
        .iter()
        .find(|candidate| candidate.name == schema)?
        .relations
        .iter()
        .find(|relation| relation.name == name)
}

/// A routine's name carries its argument types, because a schema can hold
/// several routines with the same name and nothing else to tell them apart.
pub(crate) fn routine_name(routine: &Routine) -> String {
    format!("{}({})", routine.name, routine.identity_arguments)
}

/// Compare with [`routine_name`] without allocating a label for every candidate.
/// Strip the known name whole, since the identifier itself can contain '('.
pub(crate) fn matches_routine_name(routine: &Routine, label: &str) -> bool {
    label
        .strip_prefix(&routine.name)
        .and_then(|rest| rest.strip_prefix('('))
        .and_then(|rest| rest.strip_suffix(')'))
        == Some(routine.identity_arguments.as_str())
}

// One per open tab, and a routine tab is the rarity: boxing the relation's
// fields would put an indirection on every one of them to save a few hundred
// bytes per tab.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ObjectBody {
    /// An opened relation: its rows, full height. Its definition is a tab of
    /// its own, [`ObjectBody::Structure`] (spec §3.2).
    ///
    /// No editor. A generated `SELECT` shown above the grid read as a query the
    /// user had written and invited edits to a buffer that then stopped being a
    /// view of the relation at all. The SQL dbdelve runs here is its own, and the
    /// only thing the user changes about it is the sort.
    Relation {
        structure: StructureState,
        results: Entity<TableState<ResultGrid>>,
        query: QueryState,
        result_views: ResultViews,
        /// The `ORDER BY` the header clicks have built up. dbdelve owns this
        /// statement, so sorting regenerates it rather than editing text.
        sort: Vec<SortKey>,
        /// Who orders these rows on a header click. A sort in memory orders
        /// this page alone, and is never written into `sort`, which is what
        /// the statement is rebuilt from.
        sorting: Sorting,
        /// When this view's edits are sent. Per view and never in the tab's
        /// snapshot, so a restored tab starts from the default.
        edit_mode: EditMode,
        /// The `WHERE` expression this preview narrows the relation by, without
        /// the keyword; empty means none. The fifth control of the same kind as
        /// the sort, the limit and the offset: a change regenerates the
        /// statement rather than patching it. Unlike `offset`, it persists in
        /// the tab's snapshot — a tab that forgot its filter would come back as
        /// a different tab.
        ///
        /// Derived from `filters` on every apply, never edited directly: it is
        /// what runs, what keys the snapshot and what the tab strip shows.
        filter: String,
        /// The filter bars, stacked above the grid, which are the editable
        /// state (spec §2.4). Per tab, because the filter is.
        filters: Vec<FilterRow>,
        /// The joiner the next bar added will carry, shown on the "Add filter"
        /// row. Not persisted: it is a choice about a bar that does not exist
        /// yet, and a restart that forgot it has forgotten nothing.
        next_join: Conjunction,
        /// How many rows this preview asks for, `None` for every row. This is
        /// the tab's own copy of the cap, so raising it for one wide table does
        /// not raise it everywhere.
        limit: Option<usize>,
        /// How far into the relation this preview's page starts, in rows.
        /// Always a multiple of `limit`, and zero without one: paging moves it
        /// by one page, and a change of sort or limit puts it back to zero,
        /// because a window into an ordering that no longer exists is not a
        /// page of anything.
        offset: usize,
        /// Whether the rows on screen are owed a refresh that keeps them on
        /// screen until it lands: rows that came off disk or over a connection
        /// since replaced, which are refreshed on the tab's next activation
        /// rather than at startup or reconnect -- a session of restored tabs
        /// would otherwise open by firing one query per tab at a database
        /// nobody has looked at yet -- and rows a refresh has just been asked
        /// for. Spent by the run that refreshes them, or by the refusal of one
        /// that never could.
        stale: bool,
        /// Whether this tab's snapshot has been looked for yet. See
        /// [`QueryTab::hydrated`].
        hydrated: bool,
        /// Whether this tab's row-inspector panel is folded away. Per tab:
        /// see `RowPanel`.
        row_panel_folded: bool,
        /// See [`QueryTab::row_panel_editing`].
        row_panel_editing: bool,
        /// See [`QueryTab::row_panel_filter`].
        row_panel_filter: gpui::SharedString,
        /// The row-inspector split's state, per tab. See
        /// [`QueryTab::row_panel_split`].
        row_panel_split: Entity<ResizableState>,
        /// `COUNT(*)` under the current `filter`, run only when the user asks:
        /// on a large table it is a full scan holding the connection.
        count: RowCount,
        /// The statement last sent, with the one it was paged from. An engine
        /// that pages by key writes the key's `ORDER BY` into the first, which
        /// the headers must not show as a sort the user chose.
        sent_from: Option<(String, String)>,
        /// Delimiter-grouped folder tree state for key-value results.
        key_tree: crate::key_tree::KeyTreeState,
        /// The key tree's own keyboard route. Tree mode unmounts the grid, so
        /// the tree cannot borrow the grid's handle: a handle whose element is
        /// gone takes every binding with it, and the grid's own handlers are
        /// what the keyboard would find while it is still mapped.
        key_tree_focus: gpui::FocusHandle,
        /// Inline delimiter input for the key tree toolbar, present when the
        /// engine supports key tree grouping.
        key_delimiter_input: Option<Entity<InputState>>,
    },
    /// A relation's definition, opened only when asked for. It runs no query:
    /// the structure is all it loads.
    Structure {
        structure: StructureState,
        /// Over whichever section its chips picked.
        grid: Entity<TableState<StructureGrid>>,
        /// The filter of the data tab that last switched here, which going back
        /// to Data returns to: a relation can have several, filtered ones among
        /// them, and its unfiltered rows are not the ones the user left. The
        /// filter rather than the id, because ids do not survive a restart.
        /// A filter edited since names no tab, and Data falls back to any.
        origin: Option<String>,
    },
    Routine(OpenRoutine),
    /// A bounded snapshot with its own filters and layout editor. Only explicit
    /// saves go into the board library, never the restored catalog tabs.
    Board(Box<crate::workspace::Studio>),
    /// A schema's ER diagram. One per schema: the table in focus and where
    /// the cards are are the view's state, not the tab's identity.
    Diagram {
        view: Entity<crate::diagram_view::DiagramView>,
        /// The side connection the read runs on while it runs, so closing the
        /// tab can cancel it. Dropped when the read lands, so an open diagram
        /// holds no connection.
        side: Option<std::sync::Arc<crate::workspace::SideRead<Connection>>>,
        /// Read before a Refresh or a reconnect, so read again the next time
        /// the tab is looked at, with the old diagram on screen meanwhile.
        stale: bool,
    },
    /// A server's Users and roles: one per connection. The view holds what
    /// was read; the slot is where a role change it put up for review runs,
    /// never drawn, since the tab reads its roles again once one lands.
    Users {
        view: Entity<crate::users_view::UsersView>,
        query: QueryState,
        results: Entity<TableState<ResultGrid>>,
        /// The side session its reads run on, opened by the first and kept
        /// while the tab is ([`crate::workspace::RolesSide`]).
        side: std::sync::Arc<crate::workspace::RolesSide>,
    },
}

/// A relation's row count, each state carrying the filter it was asked under so
/// that an answer for an older filter is never shown under a newer one.
pub(crate) enum RowCount {
    Unasked,
    /// In flight. `started` tells this run's answer from an earlier one's, and
    /// `cancelling` says a Cancel has gone out, as `QueryState::Running`'s does.
    Counting {
        filter: String,
        started: std::time::Instant,
        cancel: CancelToken,
        cancelling: bool,
    },
    Counted(String, u64),
}

impl RowCount {
    pub(crate) fn answers(&self, filter: &str) -> bool {
        match self {
            Self::Unasked => false,
            Self::Counting { filter: asked, .. } | Self::Counted(asked, _) => asked == filter,
        }
    }
}

/// What the status bar says a relation tab's relation holds, or `None` to leave
/// it to the rows on screen: a count the user asked for under the current
/// filter, else the catalog's estimate for an unfiltered tab.
///
/// No estimate when the first page came back short (`whole`), since that page
/// is the whole relation and its own readout is exact; and none of zero unless
/// it is `exact`, because zero is what a table never analyzed reads as on
/// several engines, and claiming an empty table is the misleading way to be
/// wrong.
pub(crate) fn relation_rows(
    count: &RowCount,
    filter: &str,
    estimate: Option<u64>,
    exact: bool,
    whole: bool,
) -> Option<String> {
    if let RowCount::Counted(asked, rows) = count
        && asked == filter
    {
        return Some(row_readout(*rows as usize, *rows as usize));
    }
    let rows = estimate.filter(|_| filter.trim().is_empty() && !whole)? as usize;
    match exact {
        true => Some(row_readout(rows, rows)),
        false => (rows > 0).then(|| format!("\u{2248}{}", row_readout(rows, rows))),
    }
}

/// A routine as its tab shows it.
pub(crate) struct OpenRoutine {
    pub(crate) routine: Routine,
    /// The catalog's own, or read when the tab is shown where the catalog has
    /// only the body (`Target::reads_routine_ddl`).
    pub(crate) definition: DdlText,
}

pub(crate) enum StructureState {
    Loading,
    Loaded(Structure),
    Failed(String),
}

/// Put a snapshot's rows on screen.
pub(crate) fn show_snapshot(
    results: &Entity<TableState<ResultGrid>>,
    grid: &store::StoredGrid,
    mode: Mode,
    target: Target,
    cx: &mut Context<Workspace>,
) {
    results.update(cx, |table, cx| {
        *table.delegate_mut() = ResultGrid::restored(grid, mode).with_target(target);
        table.refresh(cx);
    });
}

/// The state a tab restored from a snapshot is in.
///
/// `Complete` rather than `Idle`, for two reasons: the rows are a result and
/// the status bar has to be able to count them, and it is what makes
/// `load_relation` leave a restored tab's rows alone instead of re-querying
/// them the moment the tab is reached. The cost fields are zero because a
/// snapshot knows none of them -- it is not the run, it is what the run left --
/// and the status readout says "snapshot" rather than reporting the zeroes.
///
/// `rows` is the result's own size, which can be larger than the rows the grid
/// holds: a snapshot is capped. `row_readout` is what says so, and
/// `export_results` asks which rows to write rather than writing a short file
/// unasked.
pub(crate) fn restored_state(grid: &store::StoredGrid) -> QueryState {
    QueryState::Complete {
        rows: grid.total_rows,
        bytes: 0,
        elapsed: std::time::Duration::ZERO,
        rows_affected: None,
        messages: grid.messages.clone(),
    }
}

/// What runs once a generated batch has succeeded.
pub(crate) enum Refresh {
    /// The query tab's stashed `SELECT`. `verify` is what an applied edit's run
    /// is checked against (see `Relation`); `None` for the tab's own re-run.
    Statement {
        sql: String,
        verify: Option<Verification>,
    },
    /// A queue's earlier result, `index` in `done`, which the batch runs in:
    /// it is lent the slot as the batch starts, and `sql`, its own statement,
    /// reads it again there. On the profile's own connection rather than one
    /// of its own, which would see neither the session's settings and
    /// temporary tables nor a transaction the batch wrote into, and in its
    /// own grid, so the last result is never blanked for it.
    Earlier {
        index: usize,
        sql: String,
        verify: Option<Verification>,
    },
    /// A re-read that gives the slot back once it lands. The user's own
    /// statement keeps the row limit. A snapshot re-read borrows at `index`.
    /// An edit's re-read already has the slot.
    Return { index: Option<usize> },
    /// A relation tab, refreshed the way its own controls refresh it — so it
    /// picks up whatever sort and row limit the tab is now set to. `verify` is
    /// what a reviewed draft's run is checked against, which a run held by the
    /// mode prompt keeps with it.
    Relation {
        id: u64,
        verify: Option<Verification>,
    },
    /// A Row-mode send of one row's `UPDATE`, whose verified step reads the row
    /// back by its key, landing in `row` of the grid whose rows are `rows_id`.
    /// No refresh of the relation follows: the row is replaced where it stands.
    Row {
        row: usize,
        rows_id: u64,
        /// The cells that went with the send, by column, which the landing
        /// clears: an edit staged on the row while it was out is not among them.
        sent: Vec<(usize, NewValue)>,
        /// The row the ring moved to when a row leave started the send, which a
        /// refusal puts the ring back from; `None` for Save, which does not
        /// move it.
        to: Option<usize>,
        /// What the user asked for that this row had to be saved before: a page
        /// turn, a sort, a tab switch. Carried out only when the send lands.
        then: Option<AfterEdits>,
        /// The row's one verified step: the row read again and compared before
        /// the `UPDATE`, the write counted, and the row read back inside the
        /// same transaction. A Row send without one is refused
        /// (`Workspace::execute_unchecked`).
        verify: Option<Verification>,
    },
    /// The Users and roles tab: its roles read again after a role change.
    Roles,
}

impl Refresh {
    /// The refresh of a query tab's edit, carrying what the run is checked
    /// against. Any other refresh is returned as it is.
    pub(crate) fn verified(mut self, check: Option<Verification>) -> Self {
        if let Self::Statement { verify, .. } | Self::Earlier { verify, .. } = &mut self {
            *verify = check;
        }
        self
    }

    /// The action a Row send was carrying, for a send that is dropped before
    /// it runs: its owner puts back what the action had changed.
    pub(crate) fn into_parked(self) -> Option<AfterEdits> {
        match self {
            Self::Row { then, .. } => then,
            _ => None,
        }
    }
}

/// `Clone` because a queue keeps the state of every statement it has run
/// beside the one on screen; the clone is a finished slot, never a `Running`
/// one.
#[derive(Clone)]
pub(crate) enum QueryState {
    Idle,
    /// `cancelling` says when a cancel was *sent* for this slot, and nothing
    /// more: the statement is still in flight, so this is still `Running` to
    /// everything that asks. It leaves the flag behind when it leaves the
    /// variant, which is why nothing resets it. `cancel` is what the run went
    /// out under, and all a cancel for this slot may stop.
    Running {
        started: std::time::Instant,
        cancelling: Option<std::time::Instant>,
        cancel: CancelToken,
    },
    Complete {
        rows: usize,
        bytes: usize,
        elapsed: std::time::Duration,
        rows_affected: Option<u64>,
        /// What the server said while running it (`QueryResult::messages`).
        /// On the state rather than the grid so it goes wherever the state
        /// goes: into a queue's `done`, through a lend and back, and onto a
        /// restored tab.
        messages: Vec<String>,
    },
    /// An `EXPLAIN` came back. Its own variant rather than a `Complete` because
    /// the rows it returned are not results and never reach the grid: the grid
    /// still holds whatever the last real run put there, and a readout claiming
    /// this many rows had just arrived would be describing the plan while
    /// pointing at someone else's data.
    Explained {
        elapsed: std::time::Duration,
        mode: ExplainMode,
        /// As `Complete`'s: an `EXPLAIN ANALYZE` runs the statement, and
        /// whatever it raises is said while it does.
        messages: Vec<String>,
    },
    Failed(DbError),
}

/// How many files a profile's recent list keeps.
pub(crate) const RECENT_FILES_CAP: usize = 20;

/// The recent files as `profiles.toml` holds them, as [`remember_recent`]
/// would have left them: no saved query, each once, most recently used
/// first, twenty, and the same files in the order they were added. A file
/// `added` does not hold, which is every file of a list written before it
/// existed, counts as added in the order it was last used, so an older
/// list comes up oldest first.
///
/// ponytail: compared as written, not resolved through links, since a stat
/// per path at launch waits on a stalled mount as long as it does. Every
/// path DBDelve writes is already resolved, so only a hand edit can list a
/// file twice; resolving on the blocking pool with the look at launch is
/// the upgrade.
pub(crate) fn restored_recent(
    stored: Vec<PathBuf>,
    added: Vec<PathBuf>,
    query_directory: &Path,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut recent = Vec::new();
    for path in stored {
        if recent.len() == RECENT_FILES_CAP {
            break;
        }
        if path.parent() != Some(query_directory) && !recent.contains(&path) {
            recent.push(path);
        }
    }
    let mut order = Vec::new();
    for path in added.into_iter().chain(recent.iter().rev().cloned()) {
        if recent.contains(&path) && !order.contains(&path) {
            order.push(path);
        }
    }
    (recent, order)
}

fn still_missing(
    looked_at: u64,
    now: u64,
    gone: HashSet<PathBuf>,
    recent: &[PathBuf],
) -> Option<HashSet<PathBuf>> {
    (looked_at == now).then(|| {
        gone.into_iter()
            .filter(|path| recent.contains(path))
            .collect()
    })
}

/// `path`, already resolved through its links, to the front of `recent`,
/// once, and to the end of `added` only if it is new to the list, so using a
/// file again never moves it there. Past the cap the least recently used
/// leaves both.
pub(crate) fn remember_recent(recent: &mut Vec<PathBuf>, added: &mut Vec<PathBuf>, path: PathBuf) {
    if !recent.contains(&path) {
        added.push(path.clone());
    }
    recent.retain(|held| *held != path);
    recent.insert(0, path);
    recent.truncate(RECENT_FILES_CAP);
    added.retain(|held| recent.contains(held));
}

/// The stored tabs, each holding a saved query by name as a build before file
/// tabs wrote it, bound to that query's file instead. Nothing moves: the next
/// Save writes the file where it is. The name stays, to tell the tab's
/// scratch from one an older build left beside a file tab.
fn adopted(
    stored: Vec<store::StoredQueryTab>,
    query_directory: &Path,
) -> Vec<store::StoredQueryTab> {
    stored
        .into_iter()
        .map(|mut stored| {
            if let Some(name) = &stored.name {
                stored.path = stored.path.or_else(|| {
                    Some(sql_file::canonical(
                        &query_directory.join(format!("{name}.sql")),
                    ))
                });
            }
            stored
        })
        .collect()
}

/// What a stored tab comes back as.
struct StoredText {
    file: Option<FileBinding>,
    text: String,
    /// What went wrong reading the file or the scratch file.
    notice: Option<String>,
    /// The scratch file is there, could not be read, and could not be moved
    /// aside: it may hold unsaved text the buffer does not, so nothing writes
    /// or removes it.
    scratch_unread: bool,
}

/// What a stored tab comes back as. An untitled tab holds its scratch file.
/// A file tab holds its scratch file when it was left with unsaved text,
/// which is what makes it come back dirty, and its file when not; one whose
/// file has gone stays bound to it, holding what it last had.
fn stored_text(profile_id: &str, stored: &store::StoredQueryTab) -> StoredText {
    let path = stored.path.as_deref().map(sql_file::canonical);
    let scratch = match &path {
        None => store::read_scratch(profile_id, stored.id),
        Some(_) => store::read_own_scratch(profile_id, stored.id),
    };
    // Set aside, the tab is free to keep its unsaved text again; left where
    // it is, nothing may write or remove it, and so nothing keeps the tab's.
    let (scratch, notice, scratch_unread) = match scratch {
        Ok(scratch) => (scratch, None, false),
        Err(message) => match store::set_aside_scratch(profile_id, stored.id) {
            Ok(aside) => (
                None,
                Some(crate::i18n::tf(
                    "session.it_was_kept_as",
                    &[("message", &(message)), ("aside", &(aside.display()))],
                )),
                false,
            ),
            Err(_) => (None, Some(message), true),
        },
    };
    let Some(path) = path else {
        return StoredText {
            file: None,
            text: scratch.unwrap_or_default(),
            notice,
            scratch_unread,
        };
    };
    // ponytail: read on the window's thread, as the scratch files beside it
    // are, so a file on a stalled mount holds the launch; reading the bound
    // files on the blocking pool before the tabs are built is the upgrade.
    match sql_file::read(&path) {
        Ok(on_disk) => {
            let bom = on_disk.as_ref().is_some_and(|on_disk| on_disk.bom);
            let stamp = on_disk.as_ref().map(|on_disk| on_disk.stamp);
            let saved = on_disk.map(|on_disk| on_disk.text);
            // Every file tab left dirty is stored with its `saved_hash`, so a
            // scratch beside one stored without it was written by a build
            // before file tabs, which showed it untitled and empty; taken as
            // unsaved text, a Save would put it over the file. A tab adopted
            // from a saved query's name is the exception: that build showed
            // it holding the query, and its scratch is the buffer. Over a
            // file gone, the scratch is all the tab can hold, whoever wrote it.
            let (scratch, notice, scratch_unread) = match scratch {
                Some(foreign)
                    if saved.is_some() && stored.saved_hash.is_none() && stored.name.is_none() =>
                {
                    let (notice, scratch_unread) = put_aside_foreign_scratch(
                        profile_id,
                        stored.id,
                        &foreign,
                        saved.as_deref(),
                        &path,
                    );
                    (None, notice, scratch_unread)
                }
                scratch => (scratch, notice, scratch_unread),
            };
            let text = scratch.or_else(|| saved.clone()).unwrap_or_default();
            let conflict = restored_conflict(stored, saved.as_deref(), bom, &text);
            StoredText {
                file: Some(FileBinding {
                    path,
                    saved,
                    bom,
                    stamp,
                    conflict,
                }),
                text,
                notice,
                scratch_unread,
            }
        }
        // Unbound rather than bound to text nobody has seen: Save would put
        // the buffer over whatever the file holds.
        Err(message) => StoredText {
            file: None,
            text: scratch.unwrap_or_default(),
            notice: notice.or(Some(message)),
            scratch_unread,
        },
    }
}

/// An older build's scratch for the file tab on `path`: deleted when empty
/// or what the file holds, and otherwise moved aside as one that will not
/// read is, since it may hold text typed there. The notice to show, and
/// whether it had to stay put.
fn put_aside_foreign_scratch(
    profile_id: &str,
    id: u64,
    text: &str,
    saved: Option<&str>,
    path: &Path,
) -> (Option<String>, bool) {
    if text.is_empty() || saved == Some(text) {
        return (store::delete_scratch(profile_id, id).err(), false);
    }
    match store::set_aside_scratch(profile_id, id) {
        Ok(aside) => (
            Some(crate::i18n::tf(
                "session.text_an_older_dbdelve_left_for_was",
                &[
                    ("sql_file_file_name_path", &(sql_file::file_name(path))),
                    ("aside", &(aside.display())),
                ],
            )),
            false,
        ),
        Err(message) => (Some(message), true),
    }
}

/// The conflict a file tab left with unsaved text comes back with, its file
/// reading `saved` and its buffer `text`: the bar, when the file is not what
/// that text was written against or the bar was left up, or Keep Mine, as it
/// was left.
fn restored_conflict(
    stored: &store::StoredQueryTab,
    saved: Option<&str>,
    bom: bool,
    text: &str,
) -> Option<Conflict> {
    let saved = saved.filter(|saved| *saved != text)?;
    match &stored.saved_hash {
        Some(hash) if *hash != sql_file::text_hash(saved, bom) => Some(Conflict::Asking),
        _ if stored.asking => Some(Conflict::Asking),
        _ => stored.kept_mine.then_some(Conflict::KeptMine),
    }
}

impl QueryState {
    pub(crate) fn messages(&self) -> &[String] {
        match self {
            QueryState::Complete { messages, .. } | QueryState::Explained { messages, .. } => {
                messages
            }
            _ => &[],
        }
    }
}

/// Write every one of a profile's buffers to its scratch file, or remove the
/// scratch of a file tab with nothing unsaved. A scratch file that could not
/// be read back is left as it is (`QueryTab::scratch_unread`).
///
/// All of them rather than the one in front: a buffer that is not visible is
/// still someone's unsaved work. The first failure is the one reported and
/// the rest are still attempted — a full disk must not cost more buffers
/// than it has to.
pub(crate) fn write_buffer(profile: &Profile, cx: &App) -> Result<(), String> {
    let mut failure = None;
    for tab in profile
        .session
        .queries
        .iter()
        .filter(|tab| !tab.scratch_unread)
    {
        let sql = tab.editor.read(cx).text();
        // Never the file itself: only Save writes the user's file.
        let written = match &tab.file {
            Some(file) if !is_dirty(Some(file), sql) => store::delete_scratch(&profile.id, tab.id),
            _ => store::write_scratch(&profile.id, tab.id, &std::borrow::Cow::from(sql)),
        };
        if let Err(message) = written {
            failure = failure.or(Some(message));
        }
    }
    match failure {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

/// Snapshot every tab's grid, so reopening a profile shows the rows it was
/// showing rather than an empty grid waiting on a re-run.
///
/// Write completed results, landed Explains and rows retained during refresh.
/// Cache write failures are dropped rather than reported, unlike the buffers
/// this runs beside -- a cache that did not land costs a re-run.
///
/// A queue's results are written one per key beside the tab's own, each
/// carrying its statement as `last_query`, which is what a restored chip is
/// labelled from. They do not wait on the tab's own state: a statement that
/// finished is a result whether or not the one after it is still running.
pub(crate) fn write_grids(profile: &Profile, cx: &App) {
    for tab in &profile.session.queries {
        // An earlier chip can borrow the slot while the primary result stays put.
        let (results, query) = tab
            .lent
            .as_ref()
            .map_or((&tab.results, &tab.query), |(results, query)| {
                (results, query)
            });
        let mut primary_messages = query.messages();
        let batch_save = tab.queue.as_ref().and_then(|_| {
            let mut id = [0; 16];
            SystemRandom::new().fill(&mut id).ok()?;
            Some(id)
        });
        for (index, finished) in tab
            .queue
            .iter()
            .flat_map(|queue| queue.done.iter().enumerate())
        {
            let grid = finished.grid.read(cx).delegate();
            let primary = finished.grid == *results;
            let state = if primary {
                query
            } else {
                tab.state_of(finished)
            };
            let key = store::queued_grid_key(tab.id, index);
            let complete = matches!(
                state,
                QueryState::Complete { .. } | QueryState::Explained { .. }
            );
            let messages = if complete { state } else { &finished.state }.messages();
            // A restored chip can have moved when hydration skipped empty slots.
            let retained = grid.captured().is_some() && grid.has_json_rows();
            if !retained && (!complete || !grid.has_json_rows() && messages.is_empty()) {
                if grid.captured().is_none() {
                    let _ = store::remove_grid(&profile.id, &key);
                }
                continue;
            }
            if primary {
                primary_messages = messages;
            }
            let sql = tab
                .last_query
                .as_ref()
                .filter(|_| primary)
                .unwrap_or(&finished.sql);
            let _ = store::write_grid(
                &profile.id,
                &key,
                &store::StoredGrid {
                    last_query: Some(sql.clone()),
                    batch_save,
                    messages: messages.to_vec(),
                    ..grid.stored()
                },
            );
        }
        // An `EXPLAIN` from the command leaves the grid as the last real run
        // did, and is written for the plan beside it.
        let grid = results.read(cx).delegate();
        let key = store::query_grid_key(tab.id);
        let explained = matches!(query, QueryState::Explained { .. });
        let retained = tab.queue.is_some() && grid.captured().is_some() && grid.has_json_rows();
        if !retained && !explained && !matches!(query, QueryState::Complete { .. }) {
            if matches!(query, QueryState::Failed(_))
                && tab.queue.is_some()
                && grid.captured().is_none()
            {
                let _ = store::remove_grid(&profile.id, &key);
            }
            continue;
        }
        if !grid.has_json_rows() && !explained && primary_messages.is_empty() {
            // A fresh command supersedes the old cache even without data to save.
            if grid.captured().is_none() {
                let _ = store::remove_grid(&profile.id, &key);
            }
            continue;
        }
        let _ = store::write_grid(
            &profile.id,
            &key,
            &store::StoredGrid {
                last_query: tab.last_query.clone(),
                queued_slot: tab.queue.as_ref().map(|queue| queue.slot_index(results)),
                batch_save,
                client_sort: tab.sorting.stored(),
                plan: tab
                    .plan
                    .as_ref()
                    .map(|explained| explained.stored(tab.showing_plan)),
                messages: primary_messages.to_vec(),
                ..grid.stored()
            },
        );
    }

    for tab in &profile.session.objects {
        let ObjectBody::Relation {
            results,
            query,
            sort,
            sorting,
            filter,
            limit,
            ..
        } = &tab.body
        else {
            continue;
        };
        if !matches!(query, QueryState::Complete { .. }) {
            continue;
        }
        let grid = results.read(cx).delegate();
        if !grid.has_json_rows() {
            continue;
        }
        let _ = store::write_grid(
            &profile.id,
            &store::object_grid_key_in(tab.database.as_deref(), &tab.schema, &tab.name, filter),
            &store::StoredGrid {
                limit: Some(limit.unwrap_or(0)),
                filter: filter.clone(),
                order_by: sort
                    .iter()
                    .map(|key| (key.expression.clone(), key.ascending))
                    .collect(),
                client_sort: sorting.stored(),
                ..grid.stored()
            },
        );
    }
}

/// The id the next new buffer gets.
///
/// `stored` is what the profile last wrote, and the maximum over the open tabs
/// is the floor: a profile written before the field was kept has none, and one
/// written by a build that derived it could hand out an id a tab already holds.
/// Never the derived value alone -- that decreases when the highest tab closes,
/// and the reused id would hydrate the closed tab's snapshot.
pub(crate) fn next_query_id(stored: u64, tabs: &[store::StoredQueryTab]) -> u64 {
    stored.max(tabs.iter().map(|tab| tab.id + 1).max().unwrap_or(0))
}

/// Whether the rows on screen are only waiting to be replaced. A relation
/// keeps its rows on screen while it is refreshed, and the result replaces the
/// grid wholesale, edits staged on it included. A query tab's run blanks its
/// grid first, but for an `EXPLAIN`, which never touches it.
pub(crate) fn refreshing(active: Tab, query: Option<&QueryState>) -> bool {
    matches!(active, Tab::Object(_)) && matches!(query, Some(QueryState::Running { .. }))
}

pub(crate) fn result_pane_is_expanded(query: &QueryState) -> bool {
    !matches!(query, QueryState::Idle)
}

/// Whether a run that just landed brings a hidden results pane back: a result
/// set (including an empty one), a plan, an error and what the server
/// said while running are answers the user would otherwise not know were
/// there. A statement that returned nothing to read, a `CREATE TABLE` say,
/// leaves the pane as it was.
pub(crate) fn reveals_results(landed: &QueryState, produced_grid: bool) -> bool {
    produced_grid
        || match landed {
            QueryState::Failed(_) | QueryState::Explained { .. } => true,
            QueryState::Complete { messages, .. } => !messages.is_empty(),
            _ => false,
        }
}

/// The active schema where the engine picks one, the database where that is
/// the schema, else the one the server put the session in: on SQL Server, the
/// login's default.
fn schema_in(
    target: Target,
    active: Option<&str>,
    database: Option<String>,
    connected: Option<&str>,
) -> Option<String> {
    match target.catalog_lists_databases() {
        true => database,
        false => active.or(connected).map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routine_labels_match_whole_names_and_arguments() {
        let mut routine = Routine {
            name: "測(試)".into(),
            kind: crate::db::RoutineKind::Function,
            identity_arguments: String::new(),
            result_type: String::new(),
            language: String::new(),
            definition: String::new(),
        };
        for arguments in ["", "x numeric(12,2)", "x text"] {
            routine.identity_arguments = arguments.into();
            for label in [
                "測(試)()",
                "測(試)(x numeric(12,2))",
                "測(試)(x text)",
                "測(試)",
                "測(試)(x text) ",
            ] {
                assert_eq!(
                    matches_routine_name(&routine, label),
                    routine_name(&routine) == label
                );
            }
        }
    }

    #[test]
    fn a_postgres_failure_ahead_of_the_end_keeps_the_transaction_open() {
        let failed = DbError {
            message: "division by zero".into(),
            position: None,
        };
        let left_open = |engine, sql| failed_end_left_open(engine, sql, true, &failed);
        // Postgres skips the rest of the submission after the failure, so
        // the COMMIT never ran: the transaction is open, and aborted.
        assert!(left_open(Engine::Postgres, "UPDATE t SET a = 1/0; COMMIT"));
        assert!(left_open(
            Engine::Postgres,
            "UPDATE t SET a = 1/0; ROLLBACK"
        ));
        // The end failed itself, or ran first and committed before it.
        assert!(!left_open(Engine::Postgres, "COMMIT"));
        assert!(!left_open(Engine::Postgres, "COMMIT; UPDATE t SET a = 1/0"));
        // Elsewhere the end is not known to be skipped.
        assert!(!left_open(Engine::MySql, "UPDATE t SET a = 1/0; COMMIT"));
    }

    #[test]
    fn a_metadata_read_waits_out_a_begin_being_sent_and_then_stays_off_its_transaction() {
        let connection = Connection::open(crate::db::ConnectionConfig::duckdb(
            crate::db::DUCKDB_IN_MEMORY.to_string(),
            0,
        ))
        .expect("an in-memory database opens");
        let run = |connection: &Connection, sql: &str| {
            connection.query(
                sql,
                &crate::db::CancelToken::default(),
                crate::db::Fetch::default(),
            )
        };
        let bound = Bound::new(connection);
        let read = Arc::new(AtomicBool::new(false));
        // A tab's BEGIN holds the turn while it is sent (`Bound::leave`).
        let begin = bound.turn.lock().expect("the turn is free");
        let reader = {
            let (bound, read) = (bound.clone(), read.clone());
            std::thread::spawn(move || {
                bound.metadata(|connection| {
                    read.store(true, Ordering::SeqCst);
                    run(
                        connection,
                        "SELECT count(*) FROM duckdb_tables() WHERE table_name = 'uncommitted'",
                    )
                })
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!read.load(Ordering::SeqCst), "the read waits for the BEGIN");
        bound.transaction.store(true, Ordering::SeqCst);
        run(&bound.connection, "BEGIN").expect("the transaction opens");
        run(&bound.connection, "CREATE TABLE uncommitted (id INTEGER)").expect("created");
        drop(begin);
        let counted = reader
            .join()
            .expect("the read does not panic")
            .expect("the read runs apart");
        assert_eq!(
            counted.rows[0].iter().next().flatten(),
            Some("0"),
            "the read did not run inside the transaction"
        );
    }

    #[test]
    fn a_hold_overtaken_by_a_newer_one_is_skipped_and_the_newer_one_sent() {
        let holds = HoldLine::default();
        let read_only = holds.stamp();
        let read_write = holds.stamp();
        let mut sent = Vec::new();
        assert!(matches!(
            holds.send(read_write, || {
                sent.push("read-write");
                Ok(())
            }),
            Ok(true)
        ));
        assert!(matches!(
            holds.send(read_only, || {
                sent.push("read-only");
                Ok(())
            }),
            Ok(false)
        ));
        assert_eq!(sent, ["read-write"]);
        assert!(holds.is_latest(read_write) && !holds.is_latest(read_only));
    }

    #[test]
    fn read_only_runs_the_unreadable_unasked_only_once_its_hold_has_landed() {
        let unreadable = sql::classify(Engine::Postgres, "SELCT 1");
        let gate = |own_run, mode, held| {
            sql::gate_own_run(
                &unreadable,
                mode,
                &[],
                skips_run_once(true, own_run, mode, held),
            )
        };
        assert_eq!(gate(true, Mode::ReadOnly, true), None);
        // On its way, or failed: the prompt, as if nobody had opted in.
        assert_eq!(gate(true, Mode::ReadOnly, false), Some(sql::Stop::RunOnce));
        assert_eq!(gate(true, Mode::ReadWrite, false), None);
        assert_eq!(gate(false, Mode::ReadWrite, true), Some(sql::Stop::RunOnce));
    }
    use crate::sql;

    fn complete() -> QueryState {
        QueryState::Complete {
            rows: 0,
            bytes: 0,
            elapsed: std::time::Duration::ZERO,
            rows_affected: None,
            messages: Vec::new(),
        }
    }

    fn binding(database: &str, schema: Option<&str>) -> Binding {
        Binding {
            database: database.into(),
            schema: schema.map(str::to_string),
        }
    }

    #[test]
    fn only_a_database_or_a_picked_schema_makes_a_binding() {
        let target = Target::built_in;
        assert_eq!(
            Binding::for_target(target(Engine::Sqlite), Some("main"), None),
            None,
            "SQLite switches no database"
        );
        assert_eq!(
            Binding::for_target(target(Engine::Postgres), Some(""), None),
            None,
            "a blank name is the login default, which is the profile's own session"
        );
        assert_eq!(
            Binding::for_target(target(Engine::Postgres), None, Some("s")),
            None,
            "a schema alone names no database"
        );
        assert_eq!(
            Binding::for_target(target(Engine::Postgres), Some("d"), Some("s")),
            Some(binding("d", Some("s")))
        );
        assert_eq!(
            Binding::for_target(target(Engine::Postgres), Some("d"), None),
            Some(binding("d", None))
        );
        assert_eq!(
            Binding::for_target(target(Engine::SqlServer), Some("d"), Some("s")),
            Some(binding("d", None)),
            "SQL Server picks no schema, so none is kept"
        );
    }

    #[test]
    fn a_schema_row_binds_by_the_levels_of_its_connection() {
        let target = Target::built_in;
        assert_eq!(
            Binding::for_schema_row(target(Engine::MySql), None, "shop"),
            Some(binding("shop", None)),
            "MySQL lists a database as a schema"
        );
        assert_eq!(
            Binding::for_schema_row(target(Engine::Redis), None, "db3"),
            Some(binding("db3", None))
        );
        assert_eq!(
            Binding::for_schema_row(target(Engine::Postgres), Some("app"), "billing"),
            Some(binding("app", Some("billing")))
        );
        assert_eq!(
            Binding::for_schema_row(target(Engine::Postgres), None, "billing"),
            None,
            "a schema whose database is not known binds nothing"
        );
        assert_eq!(
            Binding::for_schema_row(target(Engine::Sqlite), None, "main"),
            None
        );
        assert_eq!(
            Binding::for_schema_row(target(Engine::MySql), None, ""),
            None,
            "a blank row is never a database"
        );
    }

    #[test]
    fn a_statement_that_returns_rows_shows_hidden_results_again() {
        assert!(reveals_results(&complete(), true));
    }

    #[test]
    fn a_statement_with_nothing_to_read_leaves_hidden_results_hidden() {
        assert!(!reveals_results(&complete(), false));
    }

    #[test]
    fn a_failed_statement_shows_hidden_results_so_its_error_is_seen() {
        let failed = QueryState::Failed(DbError {
            message: "relation already exists".into(),
            position: None,
        });
        assert!(reveals_results(&failed, false));
    }

    #[test]
    fn a_plan_shows_hidden_results_again() {
        let explained = QueryState::Explained {
            elapsed: std::time::Duration::ZERO,
            mode: ExplainMode::Plan,
            messages: Vec::new(),
        };
        assert!(reveals_results(&explained, false));
    }

    #[test]
    fn a_statement_that_only_sent_messages_shows_hidden_results_so_they_are_read() {
        let notice = QueryState::Complete {
            rows: 0,
            bytes: 0,
            elapsed: std::time::Duration::ZERO,
            rows_affected: None,
            messages: vec!["NOTICE: vacuumed".into()],
        };
        assert!(reveals_results(&notice, false));
    }

    #[test]
    fn a_failed_queue_statement_says_what_before_it_was_committed() {
        let complete = || QueryState::Complete {
            rows: 0,
            bytes: 0,
            elapsed: std::time::Duration::ZERO,
            rows_affected: Some(1),
            messages: Vec::new(),
        };
        let failed = || {
            QueryState::Failed(DbError {
                message: "no".into(),
                position: None,
            })
        };
        let queue = |done: Vec<(&str, QueryState)>| Queue {
            sql: String::new(),
            remaining: Vec::new(),
            done: done
                .into_iter()
                .map(|(sql, state)| Finished {
                    sql: sql.into(),
                    start: 0,
                    state,
                    grid: (),
                })
                .collect(),
            showing: 0,
            awaiting: true,
            spare: Vec::new(),
        };
        let engine = Engine::Generic;
        let insert = "INSERT INTO t VALUES (1)";

        assert_eq!(queue(vec![]).committed_note(engine, false), None);
        assert_eq!(
            queue(vec![(insert, complete())]).committed_note(engine, false),
            Some("1 statement before it was already committed.".into())
        );
        assert_eq!(
            queue(vec![
                (insert, complete()),
                (insert, failed()),
                (insert, complete())
            ])
            .committed_note(engine, false),
            Some("2 statements before it were already committed.".into())
        );
        // A transaction open, or a session setting that may have turned
        // autocommit off, and nothing is claimed.
        assert_eq!(
            queue(vec![(insert, complete())]).committed_note(engine, true),
            None
        );
        // Nor when the queue itself opened or ended one: a `ROLLBACK` took
        // back what came before it.
        for bracket in ["BEGIN", "ROLLBACK", "COMMIT"] {
            assert_eq!(
                queue(vec![(bracket, complete()), (insert, complete())])
                    .committed_note(engine, false),
                None,
                "{bracket}"
            );
        }
        // Nor after a procedure or block whose statements the queue does not
        // show, which may have turned autocommit off or opened a transaction.
        for (engine, call) in [
            (Engine::MySql, "CALL p()"),
            (Engine::MariaDb, "BEGIN NOT ATOMIC SET autocommit = 0; END"),
            (Engine::SqlServer, "EXEC p"),
            (Engine::SqlServer, "BEGIN EXEC p END"),
            (Engine::Postgres, "CALL p()"),
            (Engine::Postgres, "DO $$ BEGIN PERFORM 1; END $$"),
            (Engine::Generic, "CALL DELVETEST.P()"),
        ] {
            assert_eq!(
                queue(vec![(call, complete()), (insert, complete())]).committed_note(engine, false),
                None,
                "{engine:?} {call}"
            );
        }
    }

    #[test]
    fn the_schema_a_session_is_in_is_its_database_or_its_default_where_none_is_picked() {
        let database = || Some("shop".to_string());
        for engine in [Engine::MySql, Engine::MariaDb, Engine::ClickHouse] {
            assert_eq!(
                schema_in(Target::built_in(engine), None, database(), None).as_deref(),
                Some("shop"),
                "{engine:?}"
            );
        }
        assert_eq!(
            schema_in(
                Target::built_in(Engine::SqlServer),
                None,
                database(),
                Some("sales")
            )
            .as_deref(),
            Some("sales")
        );
        assert_eq!(
            schema_in(
                Target::built_in(Engine::Postgres),
                Some("picked"),
                database(),
                Some("public")
            )
            .as_deref(),
            Some("picked")
        );
    }

    fn review_from(tab: Tab) -> ApplyReview {
        ApplyReview {
            tab,
            title: "Apply edits",
            sql: "UPDATE t SET a = 1".into(),
            notes: Vec::new(),
            error: None,
            edits: true,
            verify: None,
            ran_on: None,
            joining: false,
            grants: None,
        }
    }

    #[test]
    fn a_shortcut_names_the_database_the_shown_catalog_was_read_from() {
        let read_from = |database: Option<&str>| Catalog {
            database: database.map(str::to_string),
            ..Catalog::default()
        };
        let opened_on = || Some("memory".to_string());
        // A user's `USE other` then a refresh: the catalog is `other`'s,
        // whatever the profile was opened or picked on.
        assert_eq!(
            shortcut_database(
                Target::built_in(Engine::DuckDb),
                Some(&read_from(Some("other"))),
                opened_on
            ),
            ShortcutDatabase::On("other".into())
        );
        assert_eq!(
            shortcut_database(
                Target::built_in(Engine::DuckDb),
                Some(&read_from(None)),
                opened_on
            ),
            ShortcutDatabase::On("memory".into())
        );
        assert_eq!(
            shortcut_database(Target::built_in(Engine::DuckDb), None, || None),
            ShortcutDatabase::Unknown
        );
        assert_eq!(
            shortcut_database(
                Target::built_in(Engine::MySql),
                Some(&read_from(Some("other"))),
                opened_on
            ),
            ShortcutDatabase::Unnamed
        );
    }

    #[test]
    fn the_sidebar_opens_on_the_active_schema_or_where_databases_are_schemas_the_database() {
        let database = || Some("dbdelve_dev".to_string());
        assert_eq!(
            explorer_opens_on(Target::built_in(Engine::Postgres), Some("public"), database),
            Some("public".into())
        );
        for listing_databases in [Engine::MySql, Engine::MariaDb, Engine::ClickHouse] {
            assert_eq!(
                explorer_opens_on(Target::built_in(listing_databases), None, database),
                Some("dbdelve_dev".into())
            );
        }
        // Its schemas are `dbo` and the like, never the database it is on.
        assert_eq!(
            explorer_opens_on(Target::built_in(Engine::SqlServer), None, database),
            None
        );
    }

    #[test]
    fn large_pin_lists_keep_the_first_occurrence_in_saved_order() {
        let pins: Vec<_> = (0..40)
            .rev()
            .cycle()
            .take(100)
            .map(|n| store::StoredShortcut {
                query: Some(n.to_string()),
                ..Default::default()
            })
            .collect();
        let expected: Vec<_> = (0..40)
            .rev()
            .map(|n| Pin::Member(Member::Query(n.to_string())))
            .collect();
        assert_eq!(restored_shortcuts(&[], &pins).pins, expected);
    }

    #[test]
    fn shortcuts_read_back_less_what_cannot_be_read_or_repeats() {
        let entry =
            |query: Option<&str>, folder: Option<&str>, kind: Option<&str>| store::StoredShortcut {
                query: query.map(str::to_string),
                folder: folder.map(str::to_string),
                schema: Some("public".into()),
                name: Some("accounts".into()),
                kind: kind.map(str::to_string),
                ..Default::default()
            };
        let folders = [
            store::StoredFolder {
                name: "Hot".into(),
                members: vec![
                    entry(None, None, Some("table")),
                    entry(None, None, Some("view")),
                    entry(None, None, Some("table")),
                    entry(None, None, Some("trigger")),
                    entry(Some("daily"), None, None),
                ],
            },
            store::StoredFolder {
                name: "hot".into(),
                members: Vec::new(),
            },
        ];
        let pins = [
            entry(None, Some("hot"), None),
            entry(None, Some(" Hot "), None),
            entry(None, Some("Gone"), None),
            entry(Some("daily"), None, None),
            entry(Some("daily"), None, None),
        ];
        let shortcuts = restored_shortcuts(&folders, &pins);

        assert_eq!(shortcuts.folders.len(), 1);
        let held = &shortcuts.folders[0].members;
        // A table and a view of one name are two objects.
        assert_eq!(held.len(), 3, "{held:?}");
        assert_eq!(held[2], Member::Query("daily".into()));
        assert_eq!(
            shortcuts.pins,
            [
                Pin::Folder("Hot".into()),
                Pin::Member(Member::Query("daily".into()))
            ]
        );
    }

    #[test]
    fn a_review_covers_only_the_tab_it_was_written_from() {
        let review = review_from(Tab::Query(1));
        assert!(review.covers(Tab::Query(1)));
        assert!(!review.covers(Tab::Query(2)));
        assert!(!review.covers(Tab::Object(1)));
    }

    fn slot(held: Option<&ApplyReview>, from: Tab, replaces_own: bool, open: bool) -> ReviewSlot {
        ReviewSlot::for_review_from(held, from, replaces_own, |_| open)
    }

    #[test]
    fn a_new_review_is_written_into_an_empty_slot() {
        assert_eq!(slot(None, Tab::Object(2), false, true), ReviewSlot::Free);
        assert_eq!(slot(None, Tab::Object(2), true, true), ReviewSlot::Free);
    }

    #[test]
    fn a_new_review_jumps_to_another_open_tab_holding_the_slot() {
        let held = review_from(Tab::Object(1));
        assert_eq!(
            slot(Some(&held), Tab::Object(2), false, true),
            ReviewSlot::JumpTo(Tab::Object(1))
        );
        // Replacing is only ever of the tab's own review.
        assert_eq!(
            slot(Some(&held), Tab::Query(1), true, true),
            ReviewSlot::JumpTo(Tab::Object(1))
        );
    }

    #[test]
    fn a_review_held_by_a_closed_tab_is_stale_and_never_jumped_to() {
        let held = review_from(Tab::Object(1));
        let mut asked = None;
        let decided = ReviewSlot::for_review_from(Some(&held), Tab::Object(2), false, |tab| {
            asked = Some(tab);
            false
        });
        assert_eq!(decided, ReviewSlot::Stale);
        assert_eq!(asked, Some(Tab::Object(1)));
    }

    #[test]
    fn apply_edits_replaces_its_own_tabs_review() {
        let held = review_from(Tab::Object(1));
        assert_eq!(
            slot(Some(&held), Tab::Object(1), true, true),
            ReviewSlot::Replace
        );
    }

    #[test]
    fn other_creators_leave_their_own_tabs_review_in_place() {
        let held = review_from(Tab::Object(1));
        assert_eq!(
            slot(Some(&held), Tab::Object(1), false, true),
            ReviewSlot::Refuse
        );
    }

    #[test]
    fn staging_into_a_reviewed_grid_behind_the_active_tab_is_refused() {
        // Typed into tab 1's row panel, then tab 2 brought forward: the blur
        // stages into tab 1's grid, which its review is holding.
        let (owner, active) = (Tab::Object(1), Tab::Object(2));
        let held = review_from(owner);
        assert!(!may_stage_into(Some(&held), false, owner));
        assert!(may_stage_into(Some(&held), false, active));
    }

    #[test]
    fn staging_behind_the_active_tab_is_allowed_while_only_the_active_tab_is_reviewed() {
        let (owner, active) = (Tab::Object(1), Tab::Object(2));
        let held = review_from(active);
        assert!(may_stage_into(Some(&held), false, owner));
        assert!(may_stage_into(Some(&held), false, Tab::Query(1)));
        assert!(may_stage_into(None, false, owner));
    }

    #[test]
    fn staging_is_refused_while_rows_are_being_imported() {
        assert!(!may_stage_into(None, true, Tab::Object(1)));
    }

    fn form_on(tab: Tab) -> InsertForm {
        InsertForm {
            tab,
            schema: "public".into(),
            table: "t".into(),
            fields: Vec::new(),
            typing: None,
        }
    }

    #[test]
    fn closing_a_tab_forgets_its_review_and_form() {
        for closed in [Tab::Object(1), Tab::Query(1)] {
            let mut form = Some(form_on(closed));
            let mut review = Some(review_from(closed));
            forget_tab(&mut form, &mut review, closed);
            assert!(form.is_none());
            assert!(review.is_none());
        }
    }

    #[test]
    fn closing_a_tab_leaves_another_tabs_review_and_form() {
        let mut form = Some(form_on(Tab::Object(2)));
        let mut review = Some(review_from(Tab::Object(2)));
        forget_tab(&mut form, &mut review, Tab::Object(1));
        assert!(form.is_some_and(|form| form.tab == Tab::Object(2)));
        assert!(review.is_some_and(|review| review.tab == Tab::Object(2)));
    }

    #[test]
    fn discarding_one_tab_leaves_another_tabs_review_in_place() {
        let mut slot = Some(review_from(Tab::Object(1)));
        drop_review_of(&mut slot, Tab::Object(2));
        assert!(
            slot.as_ref()
                .is_some_and(|review| review.tab == Tab::Object(1))
        );
        drop_review_of(&mut slot, Tab::Object(1));
        assert!(slot.is_none());
    }

    #[test]
    fn a_plan_survives_the_round_trip_through_a_snapshot() {
        let lines = || {
            crate::db::rows(vec![
                vec![Some(
                    "Seq Scan on t  (cost=0.00..1.01 rows=1 width=4)".into(),
                )],
                vec![Some("  Filter: (a = 1)".into())],
            ])
        };
        let plan_columns = || vec!["QUERY PLAN".to_string()];
        let grid = |columns: Vec<String>, rows: Vec<Row>| {
            let mut grid: store::StoredGrid =
                serde_json::from_str(r#"{"columns":[],"rows":[],"total_rows":0}"#).unwrap();
            grid.total_rows = rows.len();
            (grid.columns, grid.rows) = (columns, rows);
            grid
        };
        let typed = (
            grid(plan_columns(), lines()),
            Explained::new(
                Engine::Postgres,
                explain::parse(&plan_columns(), &lines()),
                ExplainMode::Analyze,
                "EXPLAIN ANALYZE SELECT 1".into(),
                true,
                Vec::new(),
                Vec::new(),
            ),
            true,
        );
        // The command's rows are its own: the grid still holds the last run's.
        let command = (
            grid(
                vec!["id".into()],
                crate::db::rows(vec![vec![Some("1".into())]]),
            ),
            Explained::new(
                Engine::Postgres,
                explain::parse(&plan_columns(), &lines()),
                ExplainMode::Plan,
                "SELECT 1".into(),
                false,
                plan_columns(),
                lines(),
            ),
            false,
        );

        for (grid, explained, showing) in [typed, command] {
            let snapshot = store::StoredGrid {
                plan: Some(explained.stored(showing)),
                ..grid
            };
            let text = serde_json::to_string(&snapshot).unwrap();
            let read: store::StoredGrid = serde_json::from_str(&text).unwrap();
            assert!(!explained.plan.nodes.is_empty());
            assert_eq!(
                Explained::restored(&read, Engine::Postgres),
                Some((explained, showing))
            );
        }
    }

    #[test]
    fn an_edit_mode_reads_back_from_its_slug_and_anything_else_is_classic() {
        assert_eq!(EditMode::default(), EditMode::Classic);
        assert_eq!(
            EditMode::ALL,
            [EditMode::Classic, EditMode::Draft, EditMode::Row]
        );
        for mode in EditMode::ALL {
            assert_eq!(EditMode::from_slug(Some(mode.slug())), mode);
        }
        for unknown in [None, Some(""), Some("instant")] {
            assert_eq!(
                EditMode::from_slug(unknown),
                EditMode::Classic,
                "{unknown:?}"
            );
        }
        assert_eq!(
            EditMode::Row.on(Target::built_in(Engine::Redis)),
            EditMode::Draft
        );
        assert_eq!(
            EditMode::Row.on(Target::built_in(Engine::Postgres)),
            EditMode::Row
        );
        for engine in Engine::ALL {
            for mode in [EditMode::Classic, EditMode::Draft] {
                assert_eq!(mode.on(Target::built_in(engine)), mode, "{engine:?}");
            }
        }
    }

    #[test]
    fn row_mode_is_offered_on_mongodb_through_the_target_predicate() {
        assert_eq!(
            EditMode::Row.on(Target::built_in(Engine::MongoDb)),
            EditMode::Row
        );
        assert_eq!(
            EditMode::Row.on(Target::built_in(Engine::Turso)),
            EditMode::Row
        );
        for engine in [Engine::Redis, Engine::ClickHouse, Engine::Snowflake] {
            assert_eq!(
                EditMode::Row.on(Target::built_in(engine)),
                EditMode::Draft,
                "{engine:?}"
            );
        }
        let odbc = Box::leak(Box::new(crate::db::Plugin {
            id: "odbc".into(),
            name: "ODBC".into(),
            version: "1".into(),
            executable: "dbdelve-odbc".into(),
        }));
        let plugin = Target {
            engine: Engine::Postgres,
            driver: crate::db::Driver::Plugin(odbc),
        };
        assert_eq!(EditMode::Row.on(plugin), EditMode::Row);
        for engine in Engine::ALL
            .into_iter()
            .filter(|engine| Target::built_in(*engine).row_edits())
        {
            assert_eq!(
                EditMode::Row.on(Target::built_in(engine)),
                EditMode::Row,
                "{engine:?}"
            );
        }
    }

    #[test]
    fn a_views_sorting_survives_its_snapshot_and_an_unsorted_client_view_stays_client() {
        for sorting in [
            Sorting::Server,
            Sorting::Client(Vec::new()),
            Sorting::Client(vec![
                SortKey::new("\"name\"", false),
                SortKey::new("2", true),
            ]),
        ] {
            assert_eq!(Sorting::restored(sorting.stored().as_deref()), sorting);
        }
    }

    #[test]
    fn a_snapshot_and_settings_from_before_client_sorting_read_as_the_server() {
        let grid: store::StoredGrid = serde_json::from_str(
            r#"{"columns": ["id"], "rows": [["1"]], "total_rows": 1,
                "sort": [[0, false]], "order_by": [["\"id\"", false]]}"#,
        )
        .expect("an older snapshot must still decode");
        assert_eq!(
            Sorting::restored(grid.client_sort.as_deref()),
            Sorting::Server
        );

        let settings: store::StoredSettings =
            toml::from_str("color_titlebar = true").expect("older settings must still decode");
        assert_eq!(settings.client_sort, None);
        assert_eq!(settings.qualify_completions, None);
        assert_eq!(settings.alias_completions, None);
        assert_eq!(
            Sorting::new(settings.client_sort.unwrap_or(false)),
            Sorting::Server
        );
    }

    #[test]
    fn settings_from_before_the_edit_mode_read_as_classic() {
        let read = |text: &str| -> store::StoredSettings {
            toml::from_str(text).expect("the settings must still decode")
        };
        let settings = read("color_titlebar = true");
        assert_eq!(settings.edit_mode, None);
        assert_eq!(
            EditMode::from_slug(settings.edit_mode.as_deref()),
            EditMode::Classic
        );

        for mode in EditMode::ALL {
            let settings = read(&format!("edit_mode = \"{}\"", mode.slug()));
            assert_eq!(EditMode::from_slug(settings.edit_mode.as_deref()), mode);
        }
        for unreadable in ["instant", ""] {
            let settings = read(&format!("edit_mode = \"{unreadable}\""));
            assert_eq!(
                EditMode::from_slug(settings.edit_mode.as_deref()),
                EditMode::Classic,
                "{unreadable:?}"
            );
        }
    }

    #[test]
    fn switching_sorting_carries_the_sort_on_screen_across() {
        let shown = vec![SortKey::new("\"name\"", false)];

        // Into memory: what the server sorted by becomes the sort.
        let mut sorting = Sorting::Server;
        assert_eq!(sorting.switch(true, shown.clone()), None);
        assert_eq!(sorting, Sorting::Client(shown.clone()));
        // Already there: nothing changes.
        assert_eq!(sorting.switch(true, Vec::new()), None);
        assert_eq!(sorting, Sorting::Client(shown.clone()));

        // Out of memory: the server is asked for what is on screen, which
        // leaves behind a key whose column a re-run dropped.
        let mut stale = Sorting::Client(vec![SortKey::new("\"gone\"", true), shown[0].clone()]);
        assert_eq!(stale.switch(false, shown.clone()), Some(shown.clone()));
        assert_eq!(stale, Sorting::Server);

        // Nothing sorted, nothing to ask for; and the server staying the
        // server runs nothing.
        let mut unsorted = Sorting::Client(Vec::new());
        assert_eq!(unsorted.switch(false, Vec::new()), None);
        assert_eq!(unsorted, Sorting::Server);
        assert_eq!(unsorted.switch(false, shown), None);
        assert_eq!(unsorted, Sorting::Server);
    }

    #[test]
    fn a_scroll_scope_tells_apart_tabs_that_share_an_id() {
        // next_query_id and next_object_id each count from zero per profile,
        // so a query tab and an object tab in the same profile -- or the same
        // kind of tab in two profiles -- can share a bare id.
        assert_ne!(
            Tab::Query(1).scroll_scope("a"),
            Tab::Object(1).scroll_scope("a")
        );
        assert_ne!(
            Tab::Query(1).scroll_scope("a"),
            Tab::Query(1).scroll_scope("b")
        );
        assert_eq!(
            Tab::Query(1).scroll_scope("a"),
            Tab::Query(1).scroll_scope("a")
        );
    }

    #[test]
    fn a_queue_asks_after_a_failure_only_when_something_is_left_to_run() {
        let remaining = [10..18, 20..27];
        assert_eq!(next_step(false, &remaining), Step::Next(10..18));
        assert_eq!(next_step(true, &remaining), Step::Ask);
        assert_eq!(next_step(true, &[]), Step::Finished);
        assert_eq!(next_step(false, &[]), Step::Finished);
    }

    #[test]
    fn only_plain_reads_run_at_once() {
        let at_once =
            |engine, statements: &[&str]| runs_at_once(engine, Mode::ReadOnly, statements);
        assert!(at_once(
            Engine::Postgres,
            &[
                "SELECT pg_sleep(1), 1",
                "WITH a AS (SELECT 1) SELECT * FROM a"
            ]
        ));
        assert!(at_once(Engine::MySql, &["SELECT SLEEP(1)", "(SELECT 1)"]));
        // A batch of reads is one unit, however many sets it answers with.
        assert!(at_once(
            Engine::SqlServer,
            &["SELECT 1; SELECT 2", "SELECT 3"]
        ));
        assert!(at_once(
            Engine::MongoDb,
            &["db.a.find({})", "db.b.aggregate([{ $match: {} }])"]
        ));

        for unsafe_one in [
            "INSERT INTO t VALUES (1)",
            "SELECT * INTO t2 FROM t",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SET search_path TO other",
            "BEGIN",
            "COMMIT",
            "CREATE TEMPORARY TABLE t (a int)",
            "SELEC 1",
        ] {
            assert!(
                !at_once(Engine::Postgres, &["SELECT 1", unsafe_one]),
                "{unsafe_one}"
            );
        }
        assert!(!at_once(Engine::MySql, &["USE other", "SELECT 1"]));
        assert!(!at_once(
            Engine::SqlServer,
            &["DECLARE @a int = 1; SELECT @a", "SELECT 1"]
        ));
        for unsafe_one in [
            "db.a.aggregate([{ $out: 'b' }])",
            "db.a.aggregate([{ $merge: 'b' }])",
            "db.a.insertOne({ x: 1 })",
        ] {
            assert!(
                !at_once(Engine::MongoDb, &["db.a.find({})", unsafe_one]),
                "{unsafe_one}"
            );
        }
    }

    #[test]
    fn a_statement_run_at_once_lands_in_its_own_entry_whatever_lands_ahead_of_it() {
        let entry = |start: usize, state: QueryState| Finished {
            sql: format!("SELECT {start}"),
            start,
            state,
            grid: start,
        };
        let running = || QueryState::Running {
            started: std::time::Instant::now(),
            cancelling: None,
            cancel: CancelToken::alongside(),
        };
        let complete = QueryState::Complete {
            rows: 1,
            bytes: 1,
            elapsed: std::time::Duration::ZERO,
            rows_affected: None,
            messages: Vec::new(),
        };
        let mut queue = Queue {
            sql: String::new(),
            remaining: Vec::new(),
            done: vec![
                entry(0, running()),
                entry(30, complete.clone()),
                entry(60, running()),
                entry(90, QueryState::Idle),
            ],
            // Reading the statement that finished first.
            showing: 1,
            awaiting: false,
            spare: vec![100, 101],
        };

        // The batch at 0 finishes last of the three and answers with three
        // sets: the two after its first go right behind it.
        let at = queue.lane(0).unwrap();
        let later = |number, grid| Finished {
            sql: format!("Result {number}"),
            start: 0,
            state: complete.clone(),
            grid,
        };
        queue.land_sets(at + 1, vec![later(2, 102), later(3, 103)]);
        let labels: Vec<_> = queue.done.iter().map(|f| f.sql.as_str()).collect();
        assert_eq!(
            labels,
            [
                "SELECT 0",
                "Result 2",
                "Result 3",
                "SELECT 30",
                "SELECT 60",
                "SELECT 90"
            ]
        );
        // Every statement still finds its own entry, not the one now at the
        // position it started in.
        assert_eq!(queue.lane(30), Some(3));
        assert_eq!(queue.lane(60), Some(4));
        assert_eq!(queue.done[4].grid, 60);
        assert_eq!(queue.lane(90), Some(5));
        // And the result being read is still the one on screen.
        assert_eq!(queue.done[queue.showing].sql, "SELECT 30");
        // Additional sets must leave the next statements their own grids.
        assert_eq!(queue.spare, [100, 101]);
    }

    #[test]
    fn a_runs_messages_stay_with_the_statements_that_said_them() {
        let said = |messages: &[&str]| QueryState::Complete {
            rows: 0,
            bytes: 0,
            elapsed: std::time::Duration::ZERO,
            rows_affected: Some(0),
            messages: messages.iter().map(|message| message.to_string()).collect(),
        };
        let entry = |sql: &str, start: usize, state: QueryState, grid: usize| Finished {
            sql: sql.into(),
            start,
            state,
            grid,
        };
        let mut queue = Queue {
            sql: String::new(),
            remaining: Vec::new(),
            done: vec![
                entry("CREATE TABLE t (n int)", 0, said(&["created"]), 10),
                entry("SELECT 1", 30, said(&[]), 11),
                // The slot's: its live state is the one read, not what was
                // left here when it landed.
                entry("PRINT 'done'", 60, said(&["stale"]), 12),
            ],
            showing: 1,
            awaiting: false,
            spare: vec![13],
        };
        // A batch's later sets carry none: the batch's are on its first.
        queue.land_sets(1, vec![entry("Result 2", 0, said(&[]), 14)]);
        assert!(queue.done[1].state.messages().is_empty());

        let slot = said(&["done", "twice"]);
        let strings = |messages: &[&str]| -> Vec<String> {
            messages.iter().map(|message| message.to_string()).collect()
        };
        let (created, done) = (strings(&["created"]), strings(&["done", "twice"]));
        assert_eq!(
            run_messages(Some(&queue), (&12, &slot), None),
            [
                Said {
                    index: 0,
                    sql: "CREATE TABLE t (n int)",
                    messages: &created,
                },
                Said {
                    index: 3,
                    sql: "PRINT 'done'",
                    messages: &done,
                },
            ]
        );

        // With no queue, the slot is the whole run.
        assert_eq!(
            run_messages::<usize>(None, (&12, &slot), Some("PRINT 'done'")),
            [Said {
                index: 0,
                sql: "PRINT 'done'",
                messages: &done,
            }]
        );
        // A run that said nothing, or has not finished, offers no Messages.
        assert!(run_messages::<usize>(None, (&12, &said(&[])), Some("SELECT 1")).is_empty());
        let running = QueryState::Running {
            started: std::time::Instant::now(),
            cancelling: None,
            cancel: CancelToken::default(),
        };
        assert!(run_messages::<usize>(None, (&12, &running), Some("SELECT 1")).is_empty());
    }

    #[test]
    fn a_plan_gives_way_to_messages_and_to_another_results_chip() {
        // Messages picked over the plan win; picking the plan's own result
        // chip clears them and shows the plan again.
        assert!(plan_in_front(true, false, true));
        assert!(!plan_in_front(true, true, true));
        // Another of a queue's results is shown as rows, plan or no plan.
        assert!(!plan_in_front(true, false, false));
        assert!(!plan_in_front(false, false, true));

        // A typed `EXPLAIN ANALYZE` reaches the switcher with what it raised.
        let notice = vec!["NOTICE: f() ran".to_string()];
        let explained = QueryState::Explained {
            elapsed: std::time::Duration::ZERO,
            mode: ExplainMode::Analyze,
            messages: notice.clone(),
        };
        assert_eq!(
            run_messages::<usize>(None, (&0, &explained), Some("EXPLAIN ANALYZE SELECT f()")),
            [Said {
                index: 0,
                sql: "EXPLAIN ANALYZE SELECT f()",
                messages: &notice,
            }]
        );

        // The slot is found wherever it sits in the strip, and a slot that is
        // none of its results is the one past the end.
        let queue = finished_queue(0);
        assert_eq!(queue.slot_index(&12), 2);
        assert_eq!(queue.slot_index(&99), queue.done.len());
    }

    #[test]
    fn a_snapshot_keeps_its_messages_and_one_from_before_them_has_none() {
        let older: store::StoredGrid =
            serde_json::from_str(r#"{"columns": [], "rows": [], "total_rows": 0}"#)
                .expect("an older snapshot must still decode");
        assert!(restored_state(&older).messages().is_empty());

        let said = store::StoredGrid {
            messages: vec!["Changed database context to 'dbdelve_dev'.".into()],
            ..older
        };
        let read: store::StoredGrid =
            serde_json::from_str(&serde_json::to_string(&said).unwrap()).unwrap();
        assert_eq!(restored_state(&read).messages(), said.messages);
    }

    fn finished_queue(showing: usize) -> Queue<usize> {
        let complete = QueryState::Complete {
            rows: 1,
            bytes: 1,
            elapsed: std::time::Duration::ZERO,
            rows_affected: None,
            messages: Vec::new(),
        };
        // A batch at 0 that answered with two sets, then a statement at 40,
        // whose grid is the slot's.
        let entry = |sql: &str, start: usize, grid: usize| Finished {
            sql: sql.into(),
            start,
            state: complete.clone(),
            grid,
        };
        Queue {
            sql: String::new(),
            remaining: Vec::new(),
            done: vec![
                entry("SELECT 0", 0, 10),
                entry("Result 2", 0, 11),
                entry("SELECT 40", 40, 12),
            ],
            showing,
            awaiting: false,
            spare: Vec::new(),
        }
    }

    #[test]
    fn a_standalone_submission_opens_its_picker_on_the_first_result() {
        let finished = |grid| Finished {
            sql: String::new(),
            start: 0,
            state: QueryState::Idle,
            grid,
        };
        let mut queue = finished_queue(0);
        queue.done.clear();
        queue.land_statement(finished(0), vec![finished(1), finished(2)]);
        assert_eq!(queue.done[queue.showing].grid, 0);
        assert_eq!(queue.done.len(), 3);

        queue.showing = 1;
        queue.land_statement(finished(3), vec![finished(4)]);
        assert_eq!(queue.done[queue.showing].grid, 1);

        queue.showing = queue.done.len();
        queue.land_statement(finished(5), vec![finished(6)]);
        assert_eq!(queue.done[queue.showing].grid, 6);
    }

    #[test]
    fn an_edit_on_an_earlier_result_reads_that_result_again() {
        let last = Some("SELECT 40".to_string());
        assert!(matches!(
            apply_refresh(Some(&finished_queue(0)), &12, last.as_ref()),
            Some(Refresh::Earlier { index: 0, sql, .. }) if sql == "SELECT 0"
        ));
        // A batch's later set has no statement of its own to ask again, and
        // the slot's is not it.
        assert!(apply_refresh(Some(&finished_queue(1)), &12, last.as_ref()).is_none());
        assert!(matches!(
            apply_refresh(Some(&finished_queue(2)), &12, last.as_ref()),
            Some(Refresh::Statement { sql, .. }) if sql == "SELECT 40"
        ));
        assert!(matches!(
            apply_refresh(None::<&Queue<usize>>, &12, last.as_ref()),
            Some(Refresh::Statement { .. })
        ));
        assert!(apply_refresh(Some(&finished_queue(2)), &12, None).is_none());
    }

    #[test]
    fn a_lent_slot_comes_back_with_the_result_keeping_how_its_run_ended() {
        let failed = || {
            QueryState::Failed(DbError {
                message: "denied".into(),
                position: None,
            })
        };
        let mut queue = Some(finished_queue(0));
        let (mut results, mut query, mut lent) = (12, QueryState::Idle, None);
        lend_slot(queue.as_ref(), 0, (&mut results, &mut query), &mut lent);
        assert_eq!(results, 10);
        assert!(matches!(query, QueryState::Complete { .. }));
        // A second loan would lose the slot's own grid.
        lend_slot(queue.as_ref(), 1, (&mut results, &mut query), &mut lent);
        assert_eq!(results, 10);

        query = failed();
        give_slot_back(queue.as_mut(), (&mut results, &mut query), &mut lent);
        assert_eq!(results, 12);
        assert!(matches!(query, QueryState::Idle));
        assert!(matches!(
            queue.as_ref().unwrap().done[0].state,
            QueryState::Failed(_)
        ));
        assert!(lent.is_none());

        // An abandoned run's result says its rows are gone, without reading
        // as a statement still to send.
        lend_slot(queue.as_ref(), 1, (&mut results, &mut query), &mut lent);
        query = QueryState::Idle;
        give_slot_back(queue.as_mut(), (&mut results, &mut query), &mut lent);
        assert!(matches!(
            queue.as_ref().unwrap().done[1].state,
            QueryState::Failed(_)
        ));

        // The slot's own result is never lent to itself.
        lend_slot(queue.as_ref(), 2, (&mut results, &mut query), &mut lent);
        assert!(lent.is_none());
    }

    #[test]
    fn a_queue_reads_as_at_once_only_while_a_statement_of_it_is_out() {
        let entry = |start: usize, state: QueryState| Finished {
            sql: format!("SELECT {start}"),
            start,
            state,
            grid: start,
        };
        let complete = QueryState::Complete {
            rows: 1,
            bytes: 1,
            elapsed: std::time::Duration::ZERO,
            rows_affected: None,
            messages: Vec::new(),
        };
        let queue = |done| Queue {
            sql: String::new(),
            remaining: Vec::new(),
            done,
            showing: 0,
            awaiting: false,
            spare: Vec::<usize>::new(),
        };
        let running = QueryState::Running {
            started: std::time::Instant::now(),
            cancelling: None,
            cancel: CancelToken::alongside(),
        };
        assert!(queue(vec![entry(0, complete.clone()), entry(9, running)]).at_once());
        assert!(queue(vec![entry(0, complete.clone()), entry(9, QueryState::Idle)]).at_once());
        // Finished, or run in turn: the statement out is in the tab's slot.
        assert!(!queue(vec![entry(0, complete.clone()), entry(9, complete)]).at_once());
        assert!(!queue(Vec::new()).at_once());
    }

    #[test]
    fn a_query_label_is_one_clipped_line() {
        assert_eq!(query_label("SELECT\n  1"), "SELECT 1");
        assert_eq!(
            query_label("SELECT a, b, c, d, e, f, g, h FROM accounts"),
            "SELECT a, b, c, d, e, f, g, h FR…"
        );
    }

    #[test]
    fn a_count_answers_only_the_filter_it_was_asked_under() {
        let count = RowCount::Counted("id > 3".into(), 40);
        assert!(count.answers("id > 3"));
        assert!(!count.answers(""));
        assert!(!RowCount::Unasked.answers(""));
        let counting = RowCount::Counting {
            filter: String::new(),
            started: std::time::Instant::now(),
            cancel: CancelToken::default(),
            cancelling: false,
        };
        assert!(counting.answers(""));
        assert_eq!(relation_rows(&counting, "", None, false, false), None);
    }

    #[test]
    fn the_status_bar_shows_a_count_over_an_estimate_and_neither_when_unsure() {
        let unasked = RowCount::Unasked;
        let counted = RowCount::Counted("id > 3".into(), 1_234);

        assert_eq!(
            relation_rows(&unasked, "", Some(1_000_000), false, false).as_deref(),
            Some("\u{2248}1,000,000 rows")
        );
        // Snowflake's count is the table's, not a sample's.
        assert_eq!(
            relation_rows(&unasked, "", Some(1_000_000), true, false).as_deref(),
            Some("1,000,000 rows")
        );
        assert_eq!(
            relation_rows(&counted, "id > 3", Some(1_000_000), false, false).as_deref(),
            Some("1,234 rows")
        );
        // An estimate is of the whole table, so it says nothing under a filter,
        // and a count asked under another filter says nothing under this one.
        assert_eq!(
            relation_rows(&unasked, "id > 3", Some(9), false, false),
            None
        );
        assert_eq!(relation_rows(&counted, "id > 4", None, false, false), None);
        // A never-analyzed table's zero, and a short first page whose own
        // readout is already exact.
        assert_eq!(relation_rows(&unasked, "", Some(0), false, false), None);
        assert_eq!(
            relation_rows(&unasked, "", Some(0), true, false).as_deref(),
            Some("0 rows")
        );
        assert_eq!(relation_rows(&unasked, "", Some(900), false, true), None);
        assert_eq!(relation_rows(&unasked, "", None, false, false), None);
    }

    #[test]
    fn one_relation_and_one_filter_is_one_tab() {
        let open = [
            (7u64, None, "public", "customers", ""),
            (9u64, None, "public", "customers", r#""id" = '42'"#),
        ];
        assert_eq!(
            matching_tab(open.iter().copied(), None, "public", "customers", ""),
            Some(7)
        );
        assert_eq!(
            matching_tab(
                open.iter().copied(),
                None,
                "public",
                "customers",
                r#""id" = '42'"#
            ),
            Some(9)
        );
    }

    #[test]
    fn a_tabs_identity_includes_its_database() {
        let open = [
            (7u64, Some("other"), "main", "t", ""),
            (9u64, None, "main", "t", ""),
        ];
        assert_eq!(
            matching_tab(open.iter().copied(), Some("other"), "main", "t", ""),
            Some(7)
        );
        assert_eq!(
            matching_tab(open.iter().copied(), None, "main", "t", ""),
            Some(9),
            "no database matches only a tab with none"
        );
        assert_eq!(
            matching_tab(open.iter().copied(), Some("third"), "main", "t", ""),
            None
        );
        assert_eq!(
            matching_tab(open[..1].iter().copied(), None, "main", "t", ""),
            None,
            "a tab of another database is not the profile's own"
        );
    }

    #[test]
    fn a_filtered_relation_does_not_take_over_the_unfiltered_tab() {
        // The invariant this tier changes: following a key cannot clobber what
        // the relation's own tab was showing.
        let open = [(7u64, None, "public", "customers", "")];
        assert_eq!(
            matching_tab(
                open.iter().copied(),
                None,
                "public",
                "customers",
                r#""id" = '42'"#
            ),
            None
        );
    }

    #[test]
    fn two_schemas_can_hold_a_relation_of_the_same_name_and_filter() {
        let open = [(7u64, None, "public", "customers", r#""id" = '42'"#)];
        assert_eq!(
            matching_tab(
                open.iter().copied(),
                None,
                "archive",
                "customers",
                r#""id" = '42'"#
            ),
            None
        );
    }

    #[test]
    fn a_field_nobody_touched_is_left_out_so_the_servers_default_applies() {
        // The whole design of the form in one function: absent, NULL, or a
        // value -- and the first of those is not a value at all.
        assert_eq!(insert_value(false, false, ""), None);
        assert_eq!(insert_value(true, false, ""), Some(None));
        // Typed and emptied is a value: `''` has to be reachable.
        assert_eq!(insert_value(false, true, ""), Some(Some(String::new())));
        assert_eq!(
            insert_value(false, true, "42"),
            Some(Some("42".to_string()))
        );
        // The form keeps the two exclusive; if both were ever set, NULL is the
        // answer that cannot send stray text.
        assert_eq!(insert_value(true, true, "42"), Some(None));
    }

    #[test]
    fn an_emptied_field_reads_as_left_out_where_the_engine_drops_it() {
        assert_eq!(insert_placeholder(false, true, true), "empty string");
        assert!(!insert_left_out(false, true, true, ""));
        assert_eq!(insert_placeholder(false, true, false), "DEFAULT");
        assert!(insert_left_out(false, true, false, ""));
        assert!(!insert_left_out(false, true, false, "42"));
        assert_eq!(insert_placeholder(true, false, false), "NULL");
        assert!(!insert_left_out(true, false, false, ""));
    }

    #[test]
    fn a_half_filled_form_names_only_the_columns_it_filled() {
        // `id` untouched so the sequence fills it, `note` deliberately nulled,
        // `bio` typed and emptied so it inserts an empty string.
        let filled: Vec<(String, Option<String>)> = [
            ("id", false, false, ""),
            ("name", false, true, "Ada"),
            ("note", true, false, ""),
            ("bio", false, true, ""),
        ]
        .into_iter()
        .filter_map(|(column, nulled, touched, typed)| {
            insert_value(nulled, touched, typed).map(|value| (column.to_string(), value))
        })
        .collect();
        let borrowed: Vec<(&str, Option<&str>)> = filled
            .iter()
            .map(|(column, value)| (column.as_str(), value.as_deref()))
            .collect();

        let statement =
            sql::insert_row(Engine::Postgres, "public", "accounts", &borrowed, &[]).unwrap();
        assert_eq!(
            statement,
            r#"INSERT INTO "public"."accounts" ("name", "note", "bio") VALUES ('Ada', NULL, '')"#
        );
        assert!(
            sql::is_generated_write(&statement),
            "{statement} was refused"
        );
    }

    #[test]
    fn the_recent_files_restore_without_saved_queries_or_repeats_and_keep_twenty() {
        let queries = Path::new("/support/queries/e2e");
        let path = |n: usize| PathBuf::from(format!("/work/{n}.sql"));
        let mut stored = vec![path(0), queries.join("q.sql"), path(1), path(0)];
        stored.extend((2..30).map(path));
        let (recent, added) = restored_recent(stored, Vec::new(), queries);
        assert_eq!(recent.len(), RECENT_FILES_CAP);
        assert_eq!(recent[..3], [path(0), path(1), path(2)]);
        assert_eq!(recent[19], path(19));
        let reversed: Vec<_> = recent.iter().rev().cloned().collect();
        assert_eq!(added, reversed, "an older list is added oldest first");
    }

    #[test]
    fn the_recent_files_restore_in_the_order_they_were_added() {
        let queries = Path::new("/support/queries/e2e");
        let path = |n: usize| PathBuf::from(format!("/work/{n}.sql"));
        let stored = vec![path(2), path(0), path(1), path(3)];
        let added = vec![path(0), path(9), path(1), path(2), path(0)];
        let (_, added) = restored_recent(stored, added, queries);
        assert_eq!(added, [path(0), path(1), path(2), path(3)]);
    }

    #[test]
    fn a_look_at_the_recent_files_lands_only_if_nothing_changed_since() {
        let gone: HashSet<PathBuf> = [PathBuf::from("/a.sql"), PathBuf::from("/b.sql")].into();
        let recent = [PathBuf::from("/a.sql")];
        assert_eq!(still_missing(3, 4, gone.clone(), &recent), None);
        assert_eq!(
            still_missing(4, 4, gone, &recent),
            Some([PathBuf::from("/a.sql")].into())
        );
    }

    #[test]
    fn the_recent_files_put_the_last_used_first_and_keep_where_each_was_added() {
        let path = |n: usize| PathBuf::from(format!("/work/{n}.sql"));
        let (mut recent, mut added) = (Vec::new(), Vec::new());
        for n in 0..25 {
            remember_recent(&mut recent, &mut added, path(n));
        }
        assert_eq!(recent.len(), RECENT_FILES_CAP);
        assert_eq!(recent[0], path(24));
        assert_eq!(recent[19], path(5));
        assert_eq!(added, (5..25).map(path).collect::<Vec<_>>());
        remember_recent(&mut recent, &mut added, path(5));
        assert_eq!(recent[0], path(5));
        assert_eq!(recent.len(), RECENT_FILES_CAP);
        assert_eq!(recent.iter().filter(|held| **held == path(5)).count(), 1);
        assert_eq!(
            added,
            (5..25).map(path).collect::<Vec<_>>(),
            "using a file again leaves where it was added"
        );
        remember_recent(&mut recent, &mut added, path(25));
        assert!(
            !recent.contains(&path(6)) && !added.contains(&path(6)),
            "the least recently used goes, not the first added"
        );
        assert_eq!(added.first(), Some(&path(5)));
        assert_eq!(added.last(), Some(&path(25)));
    }

    #[test]
    fn a_tab_holding_a_saved_query_by_name_is_bound_to_its_file_where_it_is() {
        let tab = |name: Option<&str>, path: Option<&str>| store::StoredQueryTab {
            id: 3,
            name: name.map(str::to_string),
            path: path.map(PathBuf::from),
            active: true,
            queued_results: 0,
            database: None,
            schema: None,
            saved_hash: None,
            kept_mine: false,
            data_file_stamp: None,
            data_file_hint: None,
            asking: false,
        };
        let adopted = adopted(
            vec![
                tab(Some("daily"), None),
                tab(None, None),
                tab(None, Some("/q/a.sql")),
            ],
            Path::new("/support/queries/dev"),
        );
        // Resolved, it is on the current drive on Windows.
        let daily = sql_file::canonical(Path::new("/support/queries/dev/daily.sql"));
        assert_eq!(
            adopted,
            [
                store::StoredQueryTab {
                    path: Some(daily),
                    ..tab(Some("daily"), None)
                },
                tab(None, None),
                tab(None, Some("/q/a.sql")),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_query_that_is_a_link_is_bound_to_the_file_it_leads_to() {
        store::tests::with_home(|| {
            let home = sql_file::canonical(&store::home().unwrap());
            let (queries, target) = (home.join("queries"), home.join("shared.sql"));
            std::fs::create_dir_all(&queries).unwrap();
            std::fs::write(&target, "SELECT 1").unwrap();
            std::os::unix::fs::symlink(&target, queries.join("daily.sql")).unwrap();
            let stored = |name: Option<&str>, path: Option<PathBuf>| store::StoredQueryTab {
                id: 3,
                name: name.map(str::to_string),
                path,
                active: true,
                queued_results: 0,
                database: None,
                schema: None,
                saved_hash: None,
                kept_mine: false,
                data_file_stamp: None,
                data_file_hint: None,
                asking: false,
            };

            let adopted = adopted(vec![stored(Some("daily"), None)], &queries);
            assert_eq!(adopted, [stored(Some("daily"), Some(target.clone()))]);
            let restored = stored_text("dev", &stored(None, Some(queries.join("daily.sql"))));
            assert_eq!(restored.file.map(|file| file.path), Some(target));
        });
    }

    #[test]
    fn a_file_tab_comes_back_holding_its_unsaved_text_and_stays_bound_when_its_file_goes() {
        store::tests::with_home(|| {
            let path = sql_file::canonical(&store::home().unwrap().join("q.sql"));
            std::fs::write(&path, "SELECT 1").unwrap();
            let stored = store::StoredQueryTab {
                id: 3,
                name: None,
                path: Some(path.clone()),
                active: true,
                queued_results: 0,
                database: None,
                schema: None,
                saved_hash: None,
                kept_mine: false,
                data_file_stamp: None,
                data_file_hint: None,
                asking: false,
            };
            let StoredText {
                file, text, notice, ..
            } = stored_text("dev", &stored);
            assert_eq!(text, "SELECT 1");
            assert!(!is_dirty(file.as_ref(), &text));
            assert_eq!(notice, None);

            store::write_scratch("dev", 3, "SELECT 2").unwrap();
            let left_dirty = store::StoredQueryTab {
                saved_hash: Some(sql_file::text_hash("SELECT 1", false)),
                ..stored.clone()
            };
            let StoredText { file, text, .. } = stored_text("dev", &left_dirty);
            assert_eq!(text, "SELECT 2");
            assert!(is_dirty(file.as_ref(), &text));

            std::fs::remove_file(&path).unwrap();
            store::delete_scratch("dev", 3).unwrap();
            let StoredText { file, text, .. } = stored_text("dev", &left_dirty);
            let file = file.expect("still bound");
            assert_eq!((file.path.as_path(), text.as_str()), (path.as_path(), ""));
            assert!(
                is_dirty(Some(&file), &text),
                "nothing on disk is unsaved work"
            );
        });
    }

    /// A build before file tabs showed this tab untitled and empty and left
    /// a scratch for it, empty or holding what was typed there.
    #[test]
    fn a_scratch_an_older_build_left_beside_a_clean_file_tab_is_not_its_text() {
        store::tests::with_home(|| {
            let path = sql_file::canonical(&store::home().unwrap().join("q.sql"));
            std::fs::write(&path, "SELECT 1").unwrap();
            let stored = store::StoredQueryTab {
                id: 3,
                name: None,
                path: Some(path.clone()),
                active: true,
                queued_results: 0,
                database: None,
                schema: None,
                saved_hash: None,
                kept_mine: false,
                data_file_stamp: None,
                data_file_hint: None,
                asking: false,
            };
            let scratch = store::query_directory("dev")
                .unwrap()
                .join(".scratch-3.sql");

            store::write_scratch("dev", 3, "").unwrap();
            let StoredText {
                file, text, notice, ..
            } = stored_text("dev", &stored);
            assert_eq!(text, "SELECT 1");
            assert!(!is_dirty(file.as_ref(), &text));
            assert_eq!(notice, None);
            assert!(!scratch.exists());

            store::write_scratch("dev", 3, "SELECT 1").unwrap();
            let StoredText { text, notice, .. } = stored_text("dev", &stored);
            assert_eq!((text.as_str(), notice), ("SELECT 1", None));
            assert!(!scratch.exists());

            store::write_scratch("dev", 3, "SELECT 2").unwrap();
            let StoredText {
                file, text, notice, ..
            } = stored_text("dev", &stored);
            assert_eq!(text, "SELECT 1");
            assert!(!is_dirty(file.as_ref(), &text));
            let aside = scratch.with_file_name(".scratch-3.unread-1.sql");
            assert_eq!(std::fs::read_to_string(&aside).unwrap(), "SELECT 2");
            assert!(notice.is_some_and(|notice| notice.contains(".unread-1.sql")));
        });
    }

    /// A build before file tabs held this tab as the saved query "daily",
    /// and its scratch is that buffer's text, edited since the last Save.
    #[test]
    fn a_saved_query_tab_an_older_build_left_comes_back_holding_its_scratch() {
        store::tests::with_home(|| {
            let queries = store::query_directory("dev").unwrap();
            std::fs::create_dir_all(&queries).unwrap();
            let daily = sql_file::canonical(&queries.join("daily.sql"));
            std::fs::write(&daily, "SELECT 1").unwrap();
            store::write_scratch("dev", 3, "SELECT 2").unwrap();
            let stored = store::StoredQueryTab {
                id: 3,
                name: Some("daily".into()),
                path: None,
                active: true,
                queued_results: 0,
                database: None,
                schema: None,
                saved_hash: None,
                kept_mine: false,
                data_file_stamp: None,
                data_file_hint: None,
                asking: false,
            };

            let [stored] = adopted(vec![stored], &sql_file::canonical(&queries))
                .try_into()
                .unwrap();
            let StoredText {
                file, text, notice, ..
            } = stored_text("dev", &stored);
            assert_eq!(text, "SELECT 2");
            assert_eq!(file.as_ref().map(|file| file.path.clone()), Some(daily));
            assert!(is_dirty(file.as_ref(), &text));
            assert_eq!(notice, None);
            assert!(queries.join(".scratch-3.sql").exists());
            assert!(!queries.join(".scratch-3.unread-1.sql").exists());
        });
    }

    #[test]
    fn dirty_is_whether_the_text_differs_from_the_saved_text() {
        let file = FileBinding {
            path: PathBuf::from("/q/a.sql"),
            saved: Some("SELECT 1".into()),
            bom: false,
            stamp: None,
            conflict: None,
        };
        assert!(
            !is_dirty(None, "anything"),
            "an untitled tab is never dirty"
        );
        let text = gpui_component::input::Rope::from("SELECT 1");
        assert!(!is_dirty(Some(&file), &text));
        assert!(is_dirty(
            Some(&file),
            &gpui_component::input::Rope::from("SELECT 2")
        ));
        assert!(is_dirty(Some(&file), "SELECT 12"));
        assert!(!is_dirty(Some(&file), "SELECT 1"), "an undo back clears it");
    }

    fn file_read_at(stamp: sql_file::Stamp) -> FileBinding {
        FileBinding {
            path: PathBuf::from("/q/a.sql"),
            saved: Some("SELECT 1".into()),
            bom: false,
            stamp: Some(stamp),
            conflict: None,
        }
    }

    #[test]
    fn a_file_changed_on_disk_reloads_a_clean_tab_and_asks_a_dirty_one() {
        let (read, written) = (sql_file::Stamp::of_len(8), sql_file::Stamp::of_len(9));
        let mut file = file_read_at(read);
        assert_eq!(file.settle(Some(read), true), Settle::Keep);
        assert_eq!(file.settle(Some(written), false), Settle::Reload);
        assert_eq!(file.settle(Some(written), true), Settle::Ask);
        assert_eq!(file.settle(None, false), Settle::Gone);
        file.conflict = Some(Conflict::Asking);
        assert_eq!(
            file.settle(Some(written), true),
            Settle::Keep,
            "the bar is already up"
        );
        assert_eq!(file.settle(None, true), Settle::Gone);

        let gone = FileBinding {
            saved: None,
            stamp: None,
            ..file_read_at(read)
        };
        assert_eq!(gone.settle(None, true), Settle::Keep, "already said");
        assert_eq!(gone.settle(Some(written), true), Settle::Ask, "back again");
    }

    #[test]
    fn a_relaunch_asks_again_where_the_file_moved_under_unsaved_text() {
        let left = |saved_hash: Option<&str>, kept_mine| store::StoredQueryTab {
            saved_hash: saved_hash.map(str::to_string),
            kept_mine,
            ..toml::from_str("id = 1").expect("a tab from before these fields")
        };
        let theirs = sql_file::text_hash("SELECT 1", false);
        let ours = sql_file::text_hash("SELECT 0", false);
        let conflict = |stored: &store::StoredQueryTab, text: &str| {
            restored_conflict(stored, Some("SELECT 1"), false, text)
        };
        assert_eq!(conflict(&left(Some(&theirs), false), "mine"), None);
        assert_eq!(
            conflict(&left(Some(&ours), false), "mine"),
            Some(Conflict::Asking)
        );
        assert_eq!(
            conflict(&left(Some(&theirs), true), "mine"),
            Some(Conflict::KeptMine)
        );
        assert_eq!(
            conflict(&left(Some(&ours), false), "SELECT 1"),
            None,
            "clean"
        );
        assert_eq!(conflict(&left(None, false), "mine"), None);
    }

    #[test]
    fn save_asks_before_writing_over_a_file_someone_else_wrote() {
        let (read, written) = (sql_file::Stamp::of_len(8), sql_file::Stamp::of_len(9));
        let unknown = || Err(std::io::Error::other("no stat"));
        let as_saved = || Some(("SELECT 1".to_string(), false));
        let mut file = file_read_at(read);
        assert!(!file.overwrites(&Ok(Some(read)), as_saved));
        assert!(file.overwrites(&Ok(Some(written)), as_saved));
        assert!(
            file.overwrites(&Ok(Some(read)), || Some(("SELECT 2".into(), false))),
            "the stamp kept, the text not"
        );
        assert!(file.overwrites(&Ok(Some(read)), || None), "will not read");
        assert!(
            !file.overwrites(&Ok(None), as_saved),
            "a deleted file is written again"
        );
        assert!(!file.overwrites(&unknown(), as_saved), "the write says why");
        file.conflict = Some(Conflict::KeptMine);
        assert!(
            file.overwrites(&Ok(Some(read)), as_saved),
            "kept, but still theirs on disk"
        );
        assert!(file.overwrites(&unknown(), as_saved));
        assert!(
            !file.overwrites(&Ok(None), as_saved),
            "kept, then deleted: nothing to overwrite"
        );
    }

    #[test]
    fn a_query_name_is_refused_when_taken_but_a_rename_may_keep_its_own() {
        let saved = ["daily".to_string(), "weekly".to_string()];
        assert_eq!(query_name_refusal("monthly", Some("daily"), &saved), None);
        assert_eq!(query_name_refusal("daily", Some("daily"), &saved), None);
        assert_eq!(
            query_name_refusal("weekly", Some("daily"), &saved).as_deref(),
            Some("A query named weekly already exists.")
        );
        assert!(query_name_refusal("weekly", None, &saved).is_some());
        // A name another query has in another case is that query's file.
        assert_eq!(
            query_name_refusal("WEEKLY", Some("daily"), &saved).as_deref(),
            Some("A query named weekly already exists.")
        );
        assert_eq!(query_name_refusal("Daily", Some("daily"), &saved), None);
        assert!(query_name_refusal(".hidden", None, &saved).is_some());
        assert!(query_name_refusal("  ", None, &saved).is_some());
    }

    #[test]
    fn a_file_is_a_chip_only_while_a_tab_holds_it() {
        // The strip draws open tabs and nothing else: a query closed is still
        // on disk and in the sidebar, but takes no room here.
        let queries = [
            (0, None),
            (1, Some(Path::new("/q/daily.sql"))),
            (2, None),
            (3, Some(Path::new("/q/adhoc.sql"))),
        ];
        assert_eq!(
            default_chips(queries.into_iter(), [4].into_iter()),
            [
                TabKey::Unsaved(0),
                TabKey::Unsaved(2),
                TabKey::File("/q/daily.sql".into()),
                TabKey::File("/q/adhoc.sql".into()),
                TabKey::Object(4),
            ]
        );
    }

    #[test]
    fn a_new_tab_opens_at_the_right_end_of_the_strip_as_drawn() {
        let restored = vec![
            TabKey::Unsaved(0),
            TabKey::File("/q/daily.sql".into()),
            TabKey::Object(0),
        ];
        // Nothing has been dragged, so the restored chips are in no order but
        // the default one -- which files a new buffer beside the old one.
        let mut chips = restored.clone();
        chips.insert(1, TabKey::Unsaved(1));
        let order = placed_last(strip_order(chips.clone(), &[]), TabKey::Unsaved(1));
        assert_eq!(
            strip_order(chips.clone(), &order),
            [restored.clone(), vec![TabKey::Unsaved(1)]].concat()
        );

        // And the next one, an object, lands after that.
        chips.push(TabKey::Object(1));
        let order = placed_last(strip_order(chips.clone(), &order), TabKey::Object(1));
        assert_eq!(
            strip_order(chips, &order),
            [restored, vec![TabKey::Unsaved(1), TabKey::Object(1)]].concat()
        );
    }

    #[test]
    fn a_tab_moves_one_slot_and_stops_at_either_end() {
        let order = vec![TabKey::Unsaved(0), TabKey::Object(1), TabKey::Unsaved(2)];
        assert_eq!(
            moved(order.clone(), &TabKey::Object(1), 1),
            Some(vec![
                TabKey::Unsaved(0),
                TabKey::Unsaved(2),
                TabKey::Object(1)
            ])
        );
        assert_eq!(
            moved(order.clone(), &TabKey::Object(1), -1),
            Some(vec![
                TabKey::Object(1),
                TabKey::Unsaved(0),
                TabKey::Unsaved(2)
            ])
        );
        assert_eq!(moved(order.clone(), &TabKey::Unsaved(0), -1), None);
        assert_eq!(moved(order, &TabKey::Unsaved(2), 1), None);
    }

    #[test]
    fn stepping_through_the_switcher_wraps_at_either_end() {
        let chips = [Some(0), Some(2), None];
        assert_eq!(stepped(&chips, Some(0), 1), Some(Some(2)));
        assert_eq!(stepped(&chips, None, 1), Some(Some(0)));
        assert_eq!(stepped(&chips, Some(0), -1), Some(None));
        // A selection the chips no longer offer steps from the first.
        assert_eq!(stepped(&chips, Some(1), 1), Some(Some(2)));
    }

    #[test]
    fn a_dragged_order_survives_chips_it_does_not_mention() {
        let chips = vec![TabKey::Unsaved(0), TabKey::Unsaved(1), TabKey::Object(0)];
        let dragged = [TabKey::Object(0), TabKey::Unsaved(5), TabKey::Unsaved(0)];
        // A key whose tab has gone is skipped, and a chip the order does not
        // name follows it.
        assert_eq!(
            strip_order(chips, &dragged),
            [TabKey::Object(0), TabKey::Unsaved(0), TabKey::Unsaved(1)]
        );
    }

    #[test]
    fn a_closed_tab_hands_the_front_to_its_neighbour_in_the_strip() {
        let strip = [Tab::Query(0), Tab::Object(3), Tab::Query(7)];
        assert_eq!(neighbour(&strip, Tab::Object(3)), Some(Tab::Query(0)));
        assert_eq!(neighbour(&strip, Tab::Query(7)), Some(Tab::Object(3)));
        // The first has nothing on its left.
        assert_eq!(neighbour(&strip, Tab::Query(0)), Some(Tab::Object(3)));
        // The last of all leaves nothing, and a tab not in the strip names no
        // neighbour.
        assert_eq!(neighbour(&[Tab::Query(0)], Tab::Query(0)), None);
        assert_eq!(neighbour(&strip, Tab::Object(9)), None);
    }

    #[test]
    fn only_a_relation_running_with_rows_kept_holds_them_read_only() {
        let running = QueryState::Running {
            started: std::time::Instant::now(),
            cancelling: None,
            cancel: CancelToken::default(),
        };
        let landed = QueryState::Complete {
            rows: 1,
            bytes: 0,
            elapsed: std::time::Duration::ZERO,
            rows_affected: None,
            messages: Vec::new(),
        };
        assert!(refreshing(Tab::Object(3), Some(&running)));
        assert!(!refreshing(Tab::Object(3), Some(&landed)));
        // A query tab running over rows is running an `EXPLAIN`, which leaves
        // them where they are.
        assert!(!refreshing(Tab::Query(0), Some(&running)));
        // A routine runs nothing.
        assert!(!refreshing(Tab::Object(3), None));
    }

    #[test]
    fn result_pane_expands_as_soon_as_a_query_starts() {
        assert!(!result_pane_is_expanded(&QueryState::Idle));
        assert!(result_pane_is_expanded(&QueryState::Running {
            started: std::time::Instant::now(),
            cancelling: None,
            cancel: CancelToken::default(),
        }));
    }

    /// A cancel that has been sent has not stopped anything yet, so every
    /// question asked of a running query has to keep its old answer.
    #[test]
    fn a_query_being_cancelled_is_still_running() {
        let cancelling = QueryState::Running {
            started: std::time::Instant::now(),
            cancelling: Some(std::time::Instant::now()),
            cancel: CancelToken::default(),
        };
        assert!(result_pane_is_expanded(&cancelling));
        assert!(matches!(cancelling, QueryState::Running { .. }));
    }

    #[test]
    fn the_next_buffer_id_never_goes_backwards_over_a_closed_tab() {
        let tabs = |ids: &[u64]| {
            ids.iter()
                .map(|id| store::StoredQueryTab {
                    id: *id,
                    name: None,
                    path: None,
                    active: false,
                    queued_results: 0,
                    database: None,
                    schema: None,
                    saved_hash: None,
                    kept_mine: false,
                    data_file_stamp: None,
                    data_file_hint: None,
                    asking: false,
                })
                .collect::<Vec<_>>()
        };

        // Tab 1 closed, so the highest surviving id is 0 -- and deriving the
        // next id from it would hand out 1 again, over tab 1's snapshot.
        assert_eq!(next_query_id(2, &tabs(&[0])), 2);
        // A profile written before the id was persisted has no stored value,
        // and the derived one is all there is.
        assert_eq!(next_query_id(0, &tabs(&[0, 1])), 2);
        // A stored value behind the open tabs -- an older build's file beside
        // a newer build's tabs -- must not hand out a live id.
        assert_eq!(next_query_id(1, &tabs(&[0, 4])), 5);
        assert_eq!(next_query_id(0, &tabs(&[])), 0);
    }

    #[test]
    fn the_discard_prompt_names_what_discards_the_edits() {
        let close = (
            "Close tab",
            "This tab has cell edits that have not been applied. Closing it discards them."
                .to_string(),
        );
        assert_eq!(AfterEdits::Close { deleting: None }.discards(), close);
        let reading = (
            "Discard edits",
            "This tab has cell edits that have not been applied. Reading the rows again \
             discards them."
                .to_string(),
        );
        for then in [
            AfterEdits::Requery {
                filter: String::new(),
                sort: Vec::new(),
                limit: Some(2),
                offset: 2,
            },
            AfterEdits::Refresh,
            AfterEdits::Filter { before: None },
            AfterEdits::ViewSorting(false),
            AfterEdits::Sort(1),
        ] {
            assert_eq!(then.discards(), reading);
        }
        let running = (
            "Discard edits",
            "This tab has cell edits that have not been applied. Running the statement \
             discards them."
                .to_string(),
        );
        assert_eq!(AfterEdits::Run.discards(), running);
        assert_eq!(
            AfterEdits::Rerun {
                index: 0,
                sql: "select 1".into()
            }
            .discards(),
            running
        );
    }

    #[test]
    fn the_prompt_over_a_refused_row_says_whose_edits_go_and_what_discards_them() {
        let refused = |then: AfterEdits| then.discards_refused_row().1;
        assert_eq!(
            refused(AfterEdits::Close { deleting: None }),
            "The server refused a row of this tab, so its edits have not been applied. \
             Closing it discards that row's edits."
        );
        assert!(refused(AfterEdits::Refresh).contains("Reading the rows again discards"));
        assert!(
            refused(AfterEdits::Activate(Tab::Query(0)))
                .contains("Switching to another tab discards")
        );
        assert!(
            refused(AfterEdits::EditMode(EditMode::Draft))
                .contains("Switching the edit mode discards")
        );
    }

    #[test]
    fn depth_levels_are_ordered_and_default_to_today() {
        assert!(Depth::Relations < Depth::Routines);
        assert!(Depth::Routines < Depth::Sizes);
        assert_eq!(Depth::default(), Depth::Sizes);
        for depth in Depth::ALL {
            assert_eq!(Depth::from_slug(depth.slug()), Some(depth));
        }
        assert_eq!(Depth::from_slug("everything"), None);
    }
}
