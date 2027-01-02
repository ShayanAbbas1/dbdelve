//! Opening, saving, restoring and switching between connections.
//!
//! These were methods on `Workspace` in main.rs. Rust lets one inherent
//! impl live in as many modules as it has concerns; they moved out whole.

use super::*;
use gpui_component::menu::PopupMenuItem;
use gpui_component::tree::{TreeEvent, TreeState};

use crate::connection_form::{
    ConnectionTest, Reported, SecretField, duplicate_profile_name, keep_schema, name_is_automatic,
    wants_saved_proxy_password,
};
use crate::db::{
    ExternalConfig, Include, PasswordCommand, Plugin, Properties, TableFilter, Target,
    check_time_zone,
};
use crate::explorer::Shortcuts;
use crate::import::{self, Source};
use crate::palette::SchemaPick;
use crate::session::{
    Behaviour, Bound, BoundSession, Depth, EditMode, KeptCatalog, MAX_IDLE_TIMEOUT, MAX_KEEP_ALIVE,
    MIN_KEEP_ALIVE, STALE_ROWS, restored_shortcuts,
};
use crate::sidebar::OPEN_ROWS_CAP;
use crate::sql::{Destructive, Mode};
use crate::store::catalog::Cache as CatalogCache;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// How long [`Workspace::remember_profiles_soon`] waits after the last change.
const PROFILES_SETTLE: std::time::Duration = std::time::Duration::from_millis(500);

/// The rows on an object tab, and a diagram's tables and keys, were read from
/// what the server held then. Their statements are dbdelve's own, so they run
/// again the moment the tab is looked at -- a query tab holds SQL the user
/// wrote and is theirs to re-run.
fn mark_objects_stale(profile: &mut Profile) {
    for tab in &mut profile.session.objects {
        if let ObjectBody::Relation { stale, .. } | ObjectBody::Diagram { stale, .. } =
            &mut tab.body
        {
            *stale = true;
        }
    }
}

/// Drops what `profile`'s query tabs read from the target it is leaving, with
/// the prompts, the review and the New row form written from it: rows of the
/// old target, and an edit staged on them or a row added beside them, would
/// be applied to the new one. The tabs keep their SQL, which is the user's to
/// run wherever they like.
fn forget_what_was_read(profile: &mut Profile, window: &mut Window, cx: &mut Context<Workspace>) {
    for tab in &mut profile.session.queries {
        let _ = store::remove_grid(&profile.id, &store::query_grid_key(tab.id));
        for queued in 0..tab.stored(false).queued_results {
            let _ = store::remove_grid(&profile.id, &store::queued_grid_key(tab.id, queued));
        }
        tab.results = crate::result_grid::new_grid(window, cx);
        // A cancelled run stays `Running` until its result comes back and
        // `drop_stale_run` idles it, which keeps a second run off the tab
        // meanwhile.
        if !matches!(tab.query, QueryState::Running { .. }) {
            tab.query = QueryState::Idle;
        }
        tab.queue = None;
        // The slot just replaced is the one a loan would give back.
        tab.lent = None;
        tab.queued_results = 0;
        tab.last_query = None;
        tab.sent_from = None;
        tab.ran_from = None;
        tab.plan = None;
        tab.showing_plan = false;
        tab.showing_messages = false;
    }
    profile.session.clear_prompts();
    profile.session.apply_review = None;
    profile.session.insert_form = None;
    // A cell's too: its grid can keep rows of the old target until it is read
    // again, and saved then the text would be written to the new one.
    profile.session.text_editors.clear();
}

/// Which grid of `profile` holds cell edits nobody applied, said as the start
/// of a refusal. Of any profile, not only the one in front: the idle close asks
/// it of every one.
pub(super) fn unapplied_edits_of(profile: &Profile, cx: &App) -> Option<String> {
    let session = &profile.session;
    let unapplied = |results: &Entity<gpui_component::table::TableState<ResultGrid>>| {
        results.read(cx).delegate().has_pending()
    };
    if !session.grids().any(unapplied) {
        return None;
    }
    let edited = session
        .objects
        .iter()
        .find(|tab| session.results(Tab::Object(tab.id)).is_some_and(unapplied));
    Some(match edited {
        Some(tab) => crate::i18n::tf(
            "profiles.has_cell_edits_that_have_not_been",
            &[("tab_schema", &tab.schema), ("tab_name", &tab.name)],
        ),
        None => crate::i18n::t("profiles.a_query_tab_has_cell_edits_that").into(),
    })
}

/// What `profile` lists in the sidebar under `filter`: its Pinned group and
/// folders, its files and saved queries in `order`, then the catalog's schemas. Both trees draw
/// this, so a connection's rows are the same in either.
pub(super) fn explorer_content(
    profile: &Profile,
    filter: &str,
    order: explorer::FilesOrder,
) -> explorer::ExplorerTree {
    let catalog = match &profile.catalog {
        CatalogState::Loaded(catalog, _) => Some(catalog),
        _ => None,
    };
    let mut explorer = explorer::shortcuts(
        &profile.shortcuts,
        catalog,
        &profile.session.saved_queries,
        &profile.shortcut_database(),
        &profile.shown(),
        filter,
    );
    explorer.extend(explorer::files(
        &profile.listed_files(),
        &profile.session.saved_queries,
        filter,
        order,
    ));
    if let Some(catalog) = catalog {
        explorer.extend(build_explorer_tree(catalog, filter));
    }
    explorer
}

/// What another database of `profile`'s server has got to, under `filter`:
/// its schemas, without the connection's shortcuts and saved queries, which
/// belong to the connection.
pub(super) fn database_content(
    profile: &Profile,
    database: &str,
    filter: &str,
) -> crate::sidebar::Content {
    use crate::sidebar::Content;
    match profile.database_catalogs.get(database) {
        None => Content::Unloaded,
        Some(CatalogState::Loading) => Content::Loading,
        Some(CatalogState::Failed(message)) => Content::Failed(message.clone()),
        Some(CatalogState::Loaded(catalog, _)) => {
            Content::Loaded(build_explorer_tree(catalog, filter))
        }
    }
}

/// Whether `profile`'s catalog stays as it is across a database switch off
/// `left`, the database the session was on, onto the one its config names
/// now, which on such a target reconnects rather than reading it all again
/// over the new connection. Only a
/// catalog that lists every database as a schema does not depend on which
/// one the session is on, and even then only where no database list
/// narrows it (it always shows the session's own) and neither database is
/// one of the server's own (listed only while it is the session's). One
/// whose routines are still reading is read again whole: the new generation
/// turns their answer away.
fn keeps_catalog_across_switch(profile: &Profile, left: &str) -> bool {
    catalog_survives_switch(
        profile.config.target(),
        &profile.catalog,
        profile.shown().narrows_catalog(),
        left,
        profile.config.database_name().as_deref(),
    )
}

/// [`keeps_catalog_across_switch`] of a profile on `target` whose catalog is
/// `catalog`, `narrowed` by a database list or not, moving off `left` onto
/// `moved_to`.
fn catalog_survives_switch(
    target: Target,
    catalog: &CatalogState,
    narrowed: bool,
    left: &str,
    moved_to: Option<&str>,
) -> bool {
    let Some(moved_to) = moved_to else {
        return false;
    };
    let CatalogState::Loaded(catalog, routines) = catalog else {
        return false;
    };
    let system = |name| target.engine.is_system_database(name);
    target.catalog_lists_databases()
        && !matches!(routines, Routines::Loading)
        && !narrowed
        && !system(left)
        && !system(moved_to)
        && catalog.schemas.iter().any(|schema| schema.name == moved_to)
}

/// The mode a stored profile is loaded in. No mode at all is a profile written
/// before modes existed, and Read-write is what it has always been connecting
/// as. A slug this build cannot read was written by a build that has a mode
/// this one does not, and it fails closed to Read-only: whatever it named, it
/// was not a licence this build can vouch for, and the badge says Read-only
/// where the user can see it and raise it in one click. Either way the profile
/// loads -- the alternative was every connection in the file becoming
/// unreadable at once.
pub(super) fn stored_mode(stored: &store::StoredProfile) -> Mode {
    stored.mode.as_deref().map_or(Mode::default(), |slug| {
        Mode::from_slug(slug).unwrap_or(Mode::ReadOnly)
    })
}

/// Why a connection save that reconnects is refused.
fn transaction_blocks_save() -> &'static str {
    crate::i18n::t("profiles.transaction_blocks_save")
}

/// Why Select Database is refused.
fn transaction_blocks_switch() -> &'static str {
    crate::i18n::t("profiles.transaction_blocks_switch")
}

enum Removal {
    Profile(usize),
    Unavailable(usize),
}

impl Workspace {
    /// Whether nothing failed, which includes a save [`Self::save_profiles`]
    /// skipped on purpose; a failure is noted.
    pub(crate) fn remember_profiles(&mut self, cx: &mut Context<Self>) -> bool {
        match self.remember_profiles_or_fail(cx) {
            Ok(()) => true,
            Err(message) => {
                self.note(message, cx);
                false
            }
        }
    }

    /// [`Self::remember_profiles`] for a caller that must know the file holds
    /// what it saved before it goes on, and says the failure itself.
    pub(crate) fn remember_profiles_or_fail(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.remember_profiles_after(|_, _| Ok(()), cx)
    }

    /// [`Self::remember_profiles_or_fail`] for a change that is made against
    /// what the file holds now: `change` runs under the lock, once the file's
    /// choices are taken on and before the write, and its refusal leaves the
    /// file as it is. Only an explicit shortcut edit changes the saved map.
    pub(crate) fn remember_profiles_after<T>(
        &mut self,
        change: impl FnOnce(&mut Self, &mut HashMap<String, String>) -> Result<T, String>,
        cx: &mut Context<Self>,
    ) -> Result<T, String> {
        // One read of the file under the lock: the flags it holds are the ones
        // written, and the calls of every profile it hid are rejected, so no
        // hide is written without its sweep.
        let _held = store::lock_profiles()?;
        let mut choices = self.read_saved_choices()?;
        self.apply_visibility_changes(std::mem::take(&mut choices.hidden), cx);
        let result = change(self, &mut choices.keybindings)?;
        self.refresh_driver_setup();
        self.write_profiles(choices, cx)?;
        self.profiles_unsaved = false;
        Ok(result)
    }

    /// [`Self::remember_profiles`] once things have been still for a moment,
    /// for what changes with every event of a gesture (a diagram's wheel
    /// zoom and pan), too often to write each. A quit before then writes it.
    pub(crate) fn remember_profiles_soon(&mut self, cx: &mut Context<Self>) {
        self.profiles_unsaved = true;
        self.profiles_save = Some(cx.spawn(async move |workspace, cx| {
            cx.background_executor().timer(PROFILES_SETTLE).await;
            workspace
                .update(cx, |workspace, cx| {
                    if workspace.profiles_unsaved {
                        workspace.remember_profiles(cx);
                    }
                })
                .ok();
        }));
    }

    /// Writes `profiles.toml` from what this session holds, as
    /// [`Self::remember_profiles`] does, for a caller with nowhere to say
    /// that it failed.
    pub(crate) fn save_profiles(&mut self, cx: &App) -> Result<(), String> {
        // A quit has no call left to reject, since the bridge goes with the
        // window, but it must still not write a stale flag over another
        // window's choice.
        let _held = store::lock_profiles()?;
        let choices = self.read_saved_choices()?;
        self.write_profiles(choices, cx)
    }

    /// The write both saves end in, with the visibility flags as the caller
    /// last read them. This window's own pending choices, of visibility and of
    /// access, are let go only once the file holds them: a failed write
    /// leaves them for the next save to retry, so a hide is never lost to it.
    fn write_profiles(&mut self, choices: agent::SavedChoices, cx: &App) -> Result<(), String> {
        // The file we could not read at startup is still the user's, and what
        // this session holds is not what they have -- so it must not flatten
        // it. The notice said nothing would be saved.
        if self.store_unreadable {
            return Ok(());
        }
        if choices.ambiguous_board_owner {
            return Err(board_data::no_owner_message().into());
        }
        // A dashboard can stay open here after its owner is removed
        // elsewhere. Keep other connections and privacy changes writable.
        let removed = &choices.removed_board_owners;
        let profiles = self
            .profiles
            .iter()
            .filter(|profile| !removed.contains(&profile.id))
            .map(|profile| {
                let mut stored = profile.stored(cx);
                // A mode set in another window stands until this one sets its
                // own: see `AgentState::saved_modes`.
                if !self.agent.mode_choices.contains(&profile.id)
                    && let Some(saved) = self.agent.saved_modes.get(&profile.id)
                {
                    stored.mode = Some(saved.slug().to_string());
                }
                stored
            })
            .collect::<Vec<_>>();
        let active = self
            .profile()
            .filter(|profile| !removed.contains(&profile.id))
            .map(|profile| profile.id.clone());
        let mut projects = self.projects.clone();
        for project in &mut projects {
            project.connections.retain(|id| !removed.contains(id));
        }
        let agent_access = self.agent_access_to_save();
        let picked = fonts(cx);
        let fonts = store::StoredFonts {
            chrome: Some(picked.chrome.to_string()),
            editor: Some(picked.editor.to_string()),
            grid: Some(picked.grid.to_string()),
        };
        let settings = store::StoredSettings {
            // Mid-preview, the installed theme is only being tried on.
            theme: Some(
                self.theme_before_preview
                    .unwrap_or(*theme(cx))
                    .name
                    .to_string(),
            ),
            match_system_colors: self.matches_system_colors().then_some(true),
            match_system_appearance: Some(self.settings.match_system_appearance),
            light_theme: Some(self.settings.light_theme.clone()),
            dark_theme: Some(self.settings.dark_theme.clone()),
            chrome_font_size: Some(self.settings.chrome_font_size),
            editor_font_size: Some(self.settings.editor_font_size),
            grid_font_size: Some(self.settings.grid_font_size),
            preview_rows: Some(self.settings.row_limit.unwrap_or(0)),
            opacity: Some(self.settings.opacity),
            check_for_updates: Some(self.settings.check_for_updates),
            driver_setup_dismissed: self.settings.driver_setup_dismissed.then_some(true),
            color_titlebar: Some(self.settings.color_titlebar),
            client_sort: Some(self.settings.client_sort),
            qualify_completions: Some(self.settings.qualify_completions),
            alias_completions: Some(self.settings.alias_completions),
            run_unreadable: Some(self.settings.run_unreadable),
            verbose_logging: Some(self.settings.verbose_logging),
            welcomed: Some(self.settings.welcomed),
            view_mode: Some(self.settings.view_mode.slug().into()),
            listing_scope: Some(self.settings.listing_scope.slug().into()),
            sidebar_density: Some(self.settings.density.slug().into()),
            sidebar_show_host: Some(self.settings.show_host),
            sidebar_show_sizes: Some(self.settings.show_sizes),
            sidebar_show_counts: Some(self.settings.show_counts),
            use_animations: Some(self.settings.use_animations),
            grid_show_types: Some(self.settings.show_column_types),
            queries_move_dismissed: Some(self.settings.queries_move_dismissed)
                .filter(|dismissed| *dismissed),
            edit_mode: (self.settings.edit_mode != EditMode::default())
                .then(|| self.settings.edit_mode.slug().into()),
            map_tiles: Some(self.tiles.read(cx).consent())
                .filter(|consent| *consent != crate::map::tiles::MapTiles::default())
                .map(|consent| consent.slug().into()),
            files_order: (self.settings.files_order != explorer::FilesOrder::default())
                .then(|| self.settings.files_order.slug().into()),
            language: (self.settings.language != crate::i18n::Language::default())
                .then(|| self.settings.language.slug().into()),
            ai_features: Some(self.settings.ai_features).filter(|on| *on),
            agent_access,
            custom_keybindings: Some(choices.keybindings),
            theme_opacity: Some(self.settings.theme_opacity.clone()),
            csv_export: stored_csv_export(&self.settings.csv_export),
            agent_policy: self.settings.agent_policy.to_stored(),
        };
        let list = store::ProfileList {
            profiles,
            active,
            fonts: Some(fonts),
            settings: Some(settings),
            projects,
            unavailable: self.unavailable.clone(),
        };
        store::save_profiles(&list)?;
        self.profile_choices_saved();
        Ok(())
    }

    fn profile_choices_saved(&mut self) {
        self.agent.visibility_choices.clear();
        self.agent.access_choice = None;
        self.agent.ai_features_choice = None;
        self.agent.policy_choices.clear();
        // The read under the lock preceded this write. A confirmed upgrade
        // must also reach callers that need no further file read.
        for profile in &self.profiles {
            if self.agent.mode_choices.contains(&profile.id) {
                self.agent
                    .saved_modes
                    .insert(profile.id.clone(), profile.effective_mode());
            }
        }
        self.agent.mode_choices.clear();
        self.csv_export_choice = None;
    }

    pub(super) fn restore_profiles(
        &mut self,
        profiles: Vec<store::StoredProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The first tab on a file keeps it. Carry those paths across the
        // restore so later profiles need not revisit every earlier tab.
        let mut held = self
            .profiles
            .iter()
            .flat_map(|profile| &profile.session.queries)
            .filter_map(|tab| Some(tab.file.as_ref()?.path.clone()))
            .collect();
        let first = self.profiles.len();
        for stored in profiles {
            self.restore_profile(stored, &mut held, window, cx);
        }
        for index in first..self.profiles.len() {
            self.restore_data_files(index, cx);
        }
    }

    fn restore_profile(
        &mut self,
        stored: store::StoredProfile,
        held: &mut HashSet<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = stored_mode(&stored);
        // No mode at all is a profile written before dbdelve had TLS, and
        // `prefer` is exactly what it was connecting as. A mode this build
        // cannot read is the other case, and it fails closed: whatever was
        // asked for, it was not something weaker than the strictest rung.
        let (sslmode, unreadable_mode) = match stored.sslmode.as_deref() {
            None => (SslMode::default(), None),
            Some(stored) => match SslMode::parse(stored) {
                Ok(mode) => (mode, None),
                Err(message) => (SslMode::VerifyFull, Some(message)),
            },
        };
        let (config, unreadable_engine) = match restored_config(&stored, sslmode, &self.plugins) {
            Ok(restored) => restored,
            Err(_) => {
                let above = self.profiles.iter().map(|profile| profile.id.as_str());
                match store::UnavailableProfile::held_back(&stored, above) {
                    Ok(gone) => self.unavailable.push(gone),
                    // Dropping it would lose it on the next save, so nothing
                    // is saved this run instead.
                    Err(message) => {
                        self.store_unreadable = true;
                        self.note(
                            crate::i18n::tf(
                                "profiles.could_not_hold_back",
                                &[("stored_name", &stored.name), ("message", &message)],
                            ),
                            cx,
                        );
                    }
                }
                return;
            }
        };
        // Left out of the config rather than refused with the profile: the rest
        // of it is still the connection that was asked for.
        let refused = config
            .server()
            .and_then(|_| stored_session_settings(&stored, config.engine()).2)
            .map(|message| crate::i18n::tf("profiles.it_is_not_applied", &[("message", &message)]));
        let read_as_postgres = unreadable_engine.is_some();
        let stored_queries = stored_buffers(
            stored.open_queries,
            stored.next_query_id,
            stored.open_query.clone(),
        );
        // Snapshots whose tab is gone -- a renamed table strands its file
        // under the old name, and nothing else will ever remove it.
        // A buffer's queued results are live too, and the count is what says
        // how many: a tab that ran fewer statements the second time leaves the
        // rest behind, and they are orphans the moment it does.
        let live_grids = stored_queries
            .iter()
            .flat_map(|tab| {
                std::iter::once(store::query_grid_key(tab.id)).chain(
                    (0..tab.queued_results).map(|index| store::queued_grid_key(tab.id, index)),
                )
            })
            .chain(stored.open_objects.iter().map(|object| {
                store::object_grid_key_in(
                    object.database.as_deref(),
                    &object.schema,
                    &object.name,
                    &object.filter,
                )
            }))
            .collect();
        // The grid directory is the id's, so when an unavailable profile holds
        // the id too, its tabs' snapshots are in there as well, and none of
        // them can be told apart as stale.
        if !held_by_unavailable(&stored.id, &self.unavailable) {
            store::prune_grids(&stored.id, &live_grids);
        }
        let mut session = Session::new(
            stored.id.clone(),
            stored_queries,
            stored.next_query_id.unwrap_or(0),
            stored.open_objects,
            config.engine(),
            Sorting::new(self.settings.client_sort),
            self.settings.row_limit,
            window,
            cx,
        );
        reopen_boards(&mut session, stored.open_boards);
        // An unreadable sslmode only means anything to an engine that has one.
        let notice = unreadable_engine
            .map(|message| {
                crate::i18n::tf("profiles.reading_it_as_postgres", &[("message", &message)])
            })
            .or_else(|| {
                unreadable_mode
                    .filter(|_| config.server().is_some())
                    .map(|message| {
                        crate::i18n::tf(
                            "profiles.connecting_as_verify_full",
                            &[("message", &message)],
                        )
                    })
            });
        let notice = [notice, refused].into_iter().flatten().collect::<Vec<_>>();
        if !notice.is_empty() {
            session.notice = Some(notice.join(" "));
        }
        if let Some(message) = session.unbind_duplicates(held, cx) {
            session.notice.get_or_insert(message);
        }
        let id = stored.id.clone();
        let (recent_files, recent_added) = crate::session::restored_recent(
            stored.recent_files,
            stored.recent_added,
            &session.query_directory,
        );
        let takes_script = config.target().takes_startup_script();
        let keeps_alive = config.target().keeps_alive();
        let auto_reconnect = config.target().can_auto_reconnect() && stored.auto_reconnect;
        let closes_idle = !config.lives_with_its_connection();
        let hide = read_as_postgres || config.session_only_visibility();
        if hide && stored.agent_visible {
            self.agent.visibility_choices.insert(id.clone());
        }
        self.profiles.push(Profile {
            id: stored.id,
            board_owner_removed: false,
            name: stored.name,
            config,
            // A slug this build cannot read is decoration, so it drops to no
            // colour rather than refusing the profile it was written on.
            color: stored.color.as_deref().and_then(ConnectionColor::from_slug),
            mode,
            // A silenced kind this build cannot read is dropped, which only
            // means that kind still asks.
            // A file is a person's to edit: blanks are dropped and each list is
            // capped, as `open_rows` is.
            include: Include::from_stored(stored.include_databases, stored.include_schemas)
                .with_tables(
                    stored
                        .include_tables
                        .into_iter()
                        .map(|list| TableFilter {
                            database: list.database,
                            schema: list.schema,
                            tables: list.tables,
                        })
                        .collect(),
                ),
            // A slug this build cannot read costs this one field: every load.
            behaviour: Behaviour {
                auto_reconnect,
                depth: stored
                    .introspection_depth
                    .as_deref()
                    .and_then(Depth::from_slug)
                    .unwrap_or_default(),
                // An engine with no row has no way to show or change it, and
                // nothing would run it.
                startup_script: stored
                    .startup_script
                    .filter(|_| takes_script)
                    .unwrap_or_default(),
                // Off where the engine keeps no session to ping, under the
                // floor a hand-edited file could set a ping storm with, and
                // past the ceiling it would set a timer that never fires.
                keep_alive: stored.keep_alive_seconds.filter(|&seconds| {
                    keeps_alive && (MIN_KEEP_ALIVE..=MAX_KEEP_ALIVE).contains(&seconds)
                }),
                // Every engine can be left idle; a 0 is the form's way of
                // saying off, and a file can say it too. Past the ceiling the
                // deadline would never be reached, so that is off as well, as
                // it is for a database that would close with its connection.
                idle_timeout: stored
                    .idle_timeout_minutes
                    .filter(|minutes| closes_idle && (1..=MAX_IDLE_TIMEOUT).contains(minutes)),
            },
            keep_alive_task: None,
            last_activity: cx.background_executor().now(),
            idle_task: None,
            // Absent reads as hidden: the flag is a grant, and a file written
            // before it existed granted nothing. A profile read as Postgres
            // hides too: the grant was for the engine it named, not this one.
            // The id is this window's unsaved choice so the save `Workspace::new`
            // makes once every profile is in writes the hide, where
            // `adopt_saved_visibility` would read the file's grant back; a save
            // from here would write a partial list.
            agent_visible: stored.agent_visible && !hide,
            chat_files: stored.chat_files && !closes_idle,
            file_grants: if stored.agent_visible && !hide && !closes_idle {
                stored.file_grants
            } else {
                Vec::new()
            },
            attached_files: Vec::new(),
            confirmed: stored
                .confirmed
                .iter()
                .filter_map(|slug| Destructive::from_slug(slug))
                .collect(),
            confirmed_stale: stored.confirmed.iter().any(|slug| slug == STALE_ROWS),
            generation: 0,
            state: ProfileState::Idle,
            held: false,
            awaiting_write: false,
            holds: Arc::default(),
            in_transaction: false,
            autocommit_off: false,
            transaction_aborted: false,
            transaction_statements: Vec::new(),
            transaction_sends: Arc::default(),
            transaction_in_flight: None,
            connected_script: String::new(),
            listings: 0,
            auto_commit: true,
            session_changed: false,
            scope_revision: 0,
            unconfirmed_scope: None,
            catalog: CatalogState::Loading,
            catalog_include: Include::default(),
            catalog_write: Arc::default(),
            schema_refresh: None,
            reread_after_load: false,
            databases: Databases::default(),
            roles: RolesState::default(),
            roles_request: 0,
            bound: HashMap::new(),
            database_catalogs: HashMap::new(),
            database_catalogs_shown: HashMap::new(),
            schema_reads: HashMap::new(),
            kept_catalog: None,
            left_database: false,
            shortcuts: restored_shortcuts(&stored.folders, &stored.pins),
            folds: stored.folds,
            // A file is a person's to edit: no more is read than a profile
            // would write.
            open_rows: stored.open_rows.into_iter().take(OPEN_ROWS_CAP).collect(),
            selected_rows: stored
                .selected_rows
                .into_iter()
                .take(OPEN_ROWS_CAP)
                .collect(),
            recent_files,
            recent_added,
            missing_files: HashSet::new(),
            recent_generation: 0,
            session,
        });
        // The saved queries are listed before anything has connected.
        // Workspace::new builds the shared tree once the projects and the
        // active profile are known. Only this session's tree is ready now.
        self.rebuild_profile_tree(&id, false, None, cx);
    }

    // Eight, because a connection is eight things and a struct holding them for
    // two call sites would be a parameter list with extra steps.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_profile(
        &mut self,
        name: String,
        config: ConnectionConfig,
        color: Option<ConnectionColor>,
        mode: Mode,
        origin: Origin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let index = self.append_profile(name, config, color, mode, origin, window, cx);
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        index
    }

    /// The caller saves the profile and updates the connection tree.
    /// Chat commits its profile and file grants together under one lock.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn append_profile(
        &mut self,
        name: String,
        config: ConnectionConfig,
        color: Option<ConnectionColor>,
        mode: Mode,
        origin: Origin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        // An unavailable profile's id is taken too: reusing it would hand the
        // new profile its keychain entry and saved queries.
        let existing = self
            .profiles
            .iter()
            .map(|profile| profile.id.clone())
            .chain(self.unavailable.iter().map(|gone| gone.id.clone()))
            .collect::<Vec<_>>();
        let id = store::profile_id(&name, &existing);
        let session = Session::new(
            id.clone(),
            first_buffer(None),
            0,
            Vec::new(),
            config.engine(),
            Sorting::new(self.settings.client_sort),
            self.settings.row_limit,
            window,
            cx,
        );
        let workspace = config.databricks_workspace().map(str::to_owned);
        let password = password_to_persist(&config, origin).map(str::to_string);
        let passphrase = passphrase_to_persist(&config).map(str::to_string);
        let ssh_password = ssh_password_to_persist(&config).cloned();
        let proxy_password = proxy_password_to_persist(&config).map(str::to_string);
        self.profiles.push(Profile {
            id: id.clone(),
            board_owner_removed: false,
            name,
            config,
            color,
            mode,
            // Every way a profile is made starts unfiltered, for the same
            // reason it starts hidden: the lists are the owner's to write.
            // `save_form` applies the form's "List only this database" and
            // its behaviour once this returns.
            include: Include::default(),
            behaviour: Behaviour::default(),
            keep_alive_task: None,
            last_activity: cx.background_executor().now(),
            idle_task: None,
            // Every way a profile is made -- the form, a duplicate, an import --
            // starts hidden. Visibility and file sharing both require confirmation.
            agent_visible: false,
            chat_files: false,
            file_grants: Vec::new(),
            attached_files: Vec::new(),
            confirmed: Vec::new(),
            confirmed_stale: false,
            generation: 0,
            state: ProfileState::Idle,
            held: false,
            awaiting_write: false,
            holds: Arc::default(),
            in_transaction: false,
            autocommit_off: false,
            transaction_aborted: false,
            transaction_statements: Vec::new(),
            transaction_sends: Arc::default(),
            transaction_in_flight: None,
            connected_script: String::new(),
            listings: 0,
            auto_commit: true,
            session_changed: false,
            scope_revision: 0,
            unconfirmed_scope: None,
            catalog: CatalogState::Loading,
            catalog_include: Include::default(),
            catalog_write: Arc::default(),
            schema_refresh: None,
            reread_after_load: false,
            databases: Databases::default(),
            roles: RolesState::default(),
            roles_request: 0,
            bound: HashMap::new(),
            database_catalogs: HashMap::new(),
            database_catalogs_shown: HashMap::new(),
            schema_reads: HashMap::new(),
            kept_catalog: None,
            left_database: false,
            shortcuts: Shortcuts::default(),
            folds: BTreeMap::new(),
            open_rows: Vec::new(),
            selected_rows: Vec::new(),
            recent_files: Vec::new(),
            recent_added: Vec::new(),
            missing_files: HashSet::new(),
            recent_generation: 0,
            session,
        });
        let saves = [
            password.map(|password| store::set_password(&id, workspace.as_deref(), &password)),
            passphrase.map(|passphrase| store::set_ssh_passphrase(&id, &passphrase)),
            ssh_password.map(|ssh| store::set_ssh_password(&id, &ssh)),
            proxy_password.map(|password| store::set_proxy_password(&id, &password)),
        ];
        self.note_keychain_failures(&id, saves.into_iter().flatten().collect(), cx);
        self.profiles.len() - 1
    }

    /// The Keychain is read in the background, as `begin_connect` does. A failed
    /// read seeds no password rather than an error: the user just retypes it.
    pub(crate) fn duplicate_profile(
        &mut self,
        index: usize,
        return_palette: Option<Entity<Palette>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.get(index) else {
            return;
        };
        let id = profile.id.clone();
        let name = duplicate_profile_name(
            &profile.name,
            &self
                .profiles
                .iter()
                .map(|profile| profile.name.clone())
                .collect::<Vec<_>>(),
        );

        let tunnelled = profile.config.ssh().is_some();
        let proxied = profile.config.proxy().is_some();
        // A login the AWS SDK signs reads no password, so none is copied.
        // A duplicate can be pointed elsewhere. Never prefill a warehouse token.
        let passworded = !profile.config.signs_with_aws()
            && profile.config.target().fields() != Fields::Warehouse;
        let formless = self.form.is_none();
        let secrets_task = {
            let id = id.clone();
            spawn_blocking(cx.background_executor(), move || {
                [
                    passworded
                        .then(|| store::password(&id, None).ok().flatten())
                        .flatten(),
                    tunnelled
                        .then(|| store::ssh_passphrase(&id).ok().flatten())
                        .flatten(),
                    proxied
                        .then(|| store::proxy_password(&id).ok().flatten())
                        .flatten(),
                ]
            })
        };
        cx.spawn_in(window, async move |workspace, cx| {
            let secrets = secrets_task.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                // Removed while the Keychain answered --
                // nothing left to seed a form from.
                let Some(profile) = workspace.profiles.iter().find(|profile| profile.id == id)
                else {
                    return;
                };
                // A form opened while the Keychain answered holds what the
                // user typed since.
                if formless && workspace.form.is_some() {
                    workspace.help_notice(
                        crate::ui::Status::Idle,
                        crate::i18n::t("profiles.the_duplicate_was_not_opened_over_this").into(),
                        cx,
                    );
                    return;
                }
                let mut form = ConnectionForm::duplicating(profile, name, secrets, window, cx);
                form.return_palette =
                    return_palette.filter(|list| list.read(cx).can_resume(workspace));
                form.project = workspace.group_of(&id).map(str::to_string);
                workspace.form = Some(form);
                cx.notify();
            });
        })
        .detach();
    }

    /// Fills the open form from the URL in its URL field. Shared by the form's
    /// own field, pasted into or entered, and the welcome surface's, so a URL
    /// given to either lands the same way.
    pub(crate) fn fill_from_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        let url = form.url.read(cx).value();
        form.last_url = url.clone();
        let text = url.trim();
        let parsed = match super::welcome::recognise(text) {
            super::welcome::Recognised::File(Engine::DuckDb) => {
                Ok(ConnectionConfig::duckdb(text.to_string(), 0))
            }
            super::welcome::Recognised::File(_) => Ok(ConnectionConfig::Sqlite {
                path: text.to_string(),
                statement_timeout: 0,
            }),
            _ => ConnectionConfig::from_url(text),
        };
        let config = match parsed {
            Ok(config) => config,
            Err(error) => {
                form.error = Some(error);
                cx.notify();
                return;
            }
        };

        let name = default_profile_name(&config);
        let name_is_automatic =
            name_is_automatic(form.name.read(cx).value().as_ref(), &form.auto_name);
        if name_is_automatic {
            form.auto_name = name.clone();
        }

        // Switch credential slots before taking references to the fields.
        // A pasted server password must never replace a warehouse token.
        form.set_target(config.target());
        // Only the fields the URL's own engine has. Blanking the others would
        // throw away a half-typed connection to a different database, which the
        // user never asked to lose by pasting a URL.
        let filled = match &config {
            ConnectionConfig::SshFile { host, path, .. } => vec![
                (&form.name, name.clone()),
                (&form.file_host, host.clone()),
                (&form.remote_path, path.clone()),
            ],
            ConnectionConfig::Sqlite { .. }
            | ConnectionConfig::Turso { .. }
            | ConnectionConfig::DuckDb { .. } => vec![
                (&form.name, name.clone()),
                (&form.path, config.file().unwrap_or_default().to_owned()),
            ],
            ConnectionConfig::Postgres(crate::db::PostgresConfig { server, .. })
            | ConnectionConfig::MySql(server)
            | ConnectionConfig::MariaDb(server)
            | ConnectionConfig::SqlServer(server)
            | ConnectionConfig::Oracle(server)
            | ConnectionConfig::ClickHouse(server)
            | ConnectionConfig::Redis(server)
            | ConnectionConfig::MongoDb(crate::db::MongoConfig { server, .. }) => {
                let mut fields = vec![
                    (&form.name, name.clone()),
                    (&form.host, server.host.clone()),
                    (
                        &form.port,
                        server.port.map(|port| port.to_string()).unwrap_or_default(),
                    ),
                    (&form.database, server.database.clone()),
                    (&form.user, server.user.clone()),
                    (&form.password, server.password.clone()),
                    (
                        &form.root_certificate,
                        server.root_certificate.clone().unwrap_or_default(),
                    ),
                ];
                if config.target().takes_client_certificate() {
                    fields.extend([
                        (
                            &form.client_certificate,
                            server.client_certificate.clone().unwrap_or_default(),
                        ),
                        (
                            &form.client_key,
                            server.client_key.clone().unwrap_or_default(),
                        ),
                    ]);
                }
                fields
            }
            // `from_url` refuses the scheme, so no URL arrives as one.
            ConnectionConfig::Databricks(_)
            | ConnectionConfig::Snowflake(_)
            | ConnectionConfig::External(_) => Vec::new(),
        };
        let mongo = match &config {
            ConnectionConfig::MongoDb(mongo) => Some(mongo),
            _ => None,
        };
        let service = config.engine().takes_service().then(|| {
            let service = config.service().unwrap_or_default();
            (&form.service, service.to_string())
        });
        let filled = filled
            .into_iter()
            .chain(mongo.map(|mongo| (&form.options, mongo.options.clone())))
            // Blank in any URL, which is the point: the last cluster's
            // identity is not this one's.
            .chain(mongo.map(|mongo| (&form.aws_profile, mongo.aws_profile.clone())))
            .chain(mongo.map(|mongo| (&form.aws_region, mongo.aws_region.clone())))
            .chain(service);
        for (input, value) in filled {
            if input == &form.name && !name_is_automatic {
                continue;
            }
            let input = input.clone();
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }

        let sslmode = config.server().map(|server| server.sslmode);
        let has_server = config.server().is_some();
        let srv = mongo.is_some_and(|mongo| mongo.srv);
        if let Some(form) = &mut self.form {
            // Only a URL that replaced the Options they belong to.
            if mongo.is_some() {
                form.options_before_aws = None;
            }
            form.srv = srv;
            if has_server {
                form.auto_host = None;
            }
            if let Some(sslmode) = sslmode {
                // The URL's own mode, so pasting one that demands verification
                // cannot land in a form still set to `prefer`. Nor may the
                // picker later put back the mode it moved off before this:
                // whatever the engine, the URL's is the newer word.
                form.sslmode = sslmode;
                form.sslmode_before_aws = None;
                form.sslmode_picked = false;
            }
            form.error = None;
        }
        cx.notify();
    }

    /// An edit to the connection form's URL field. A URL that arrives whole
    /// fills the fields at once; one typed a character at a time waits for
    /// Enter, or every keystroke would fill them from half a URL.
    pub(crate) fn url_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        let now = form.url.read(cx).value();
        let before = std::mem::replace(&mut form.last_url, now.clone());
        if pasted_url(&before, &now) {
            self.fill_from_url(window, cx);
        }
        cx.notify();
    }

    /// A compact dropdown at the end of a row of the connection form: `pick`
    /// writes the choice into it.
    pub(crate) fn form_dropdown<T: Clone + PartialEq + 'static>(
        id: &'static str,
        selected: T,
        groups: Vec<Vec<T>>,
        label: impl Fn(&T) -> gpui::SharedString + 'static,
        marker: impl Fn(&T) -> Option<AnyElement> + 'static,
        pick: impl Fn(&mut ConnectionForm, T) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = popup_theme(cx);
        let trigger = ui::picker(id, label(&selected), t)
            .border_1()
            .border_color(t.border);
        Self::with_menu(
            trigger,
            selected,
            groups,
            label,
            marker,
            move |workspace, option, _, _| {
                if let Some(form) = &mut workspace.form {
                    pick(form, option);
                }
            },
            cx,
        )
    }

    /// The face of a field-shaped picker: its current choice and a chevron.
    fn field_trigger(
        id: impl Into<gpui::ElementId>,
        marker: Option<AnyElement>,
        label: gpui::SharedString,
        cx: &mut Context<Self>,
    ) -> gpui_component::button::Button {
        let t = *theme(cx);
        ui::control(id, Tone::Quiet, Control::Standard)
            .w_full()
            .px(px(layout::SPACE_SM))
            .border_1()
            .border_color(t.border)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .text_size(px(layout::chrome(layout::TEXT_MD)))
                    .text_color(t.text)
                    .children(marker)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(label),
                    )
                    .child(row_icon(t, icon::CHEVRON_DOWN)),
            )
    }

    /// A field-shaped button that opens a menu of `groups` of options, with a
    /// separator between groups: the pickers on the connection form and the
    /// import's project. `pick` makes the choice; `marker` is what is drawn
    /// before a label, if anything.
    pub(crate) fn dropdown<T: Clone + PartialEq + 'static>(
        id: impl Into<gpui::ElementId>,
        selected: T,
        groups: Vec<Vec<T>>,
        label: impl Fn(&T) -> gpui::SharedString + 'static,
        marker: impl Fn(&T) -> Option<AnyElement> + 'static,
        pick: impl Fn(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let trigger = Self::field_trigger(id, marker(&selected), label(&selected), cx);
        Self::with_menu(trigger, selected, groups, label, marker, pick, cx)
    }

    /// The menu of `groups` hung off `trigger`, whatever it is dressed as.
    pub(crate) fn with_menu<T: Clone + PartialEq + 'static>(
        trigger: gpui_component::button::Button,
        selected: T,
        groups: Vec<Vec<T>>,
        label: impl Fn(&T) -> gpui::SharedString + 'static,
        marker: impl Fn(&T) -> Option<AnyElement> + 'static,
        pick: impl Fn(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let workspace = cx.entity().downgrade();
        let label = Rc::new(label);
        let marker = Rc::new(marker);
        let pick = Rc::new(pick);
        trigger
            .dropdown_menu(move |menu, _, _| {
                groups.iter().enumerate().fold(
                    menu.scrollable(true).max_h(px(layout::MENU_MAX_HEIGHT)),
                    |menu, (index, group)| {
                        let menu = if index > 0 { menu.separator() } else { menu };
                        group.iter().fold(menu, |menu, option| {
                            let workspace = workspace.clone();
                            let (label, marker, pick) =
                                (label.clone(), marker.clone(), pick.clone());
                            let checked = *option == selected;
                            let shown = option.clone();
                            let option = option.clone();
                            menu.item(
                                PopupMenuItem::element(move |_, _| {
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(layout::SPACE_XS))
                                        .children(marker(&shown))
                                        .child(label(&shown))
                                })
                                .checked(checked)
                                .on_click(move |_, window, cx| {
                                    _ = workspace.update(cx, |workspace, cx| {
                                        pick(workspace, option.clone(), window, cx);
                                        cx.notify();
                                    });
                                }),
                            )
                        })
                    },
                )
            })
            .into_any_element()
    }

    /// The project is made when the form is saved, so "New project…" only
    /// swaps the list for a field to name it in.
    pub(crate) fn project_dropdown(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = popup_theme(cx);
        let form = self.form.as_ref().expect("drawn only on the form");
        if form.naming_project {
            return div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .child(div().w(px(layout::FORM_PROJECT_NAME_WIDTH)).child(
                    gpui_component::Sizable::small(Input::new(&form.project_name)),
                ))
                .child(
                    icon_button(
                        "choose-project",
                        icon::CLOSE,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip(crate::i18n::t("profiles.choose_an_existing_project"))
                    .on_click(cx.listener(|workspace, _, _, cx| {
                        if let Some(form) = &mut workspace.form {
                            form.naming_project = false;
                            // The field going takes the focus with it.
                            form.needs_focus = Some(form.name.clone());
                            cx.notify();
                        }
                    })),
                )
                .into_any_element();
        }
        let existing = std::iter::once(ProjectChoice::In(None))
            .chain(
                self.projects
                    .iter()
                    .map(|project| ProjectChoice::In(Some(project.name.clone()))),
            )
            .collect();
        Self::form_dropdown(
            "project",
            ProjectChoice::In(form.project.clone()),
            vec![existing, vec![ProjectChoice::New]],
            |choice| match choice {
                ProjectChoice::In(None) => crate::i18n::t("sidebar.no_project").into(),
                ProjectChoice::In(Some(name)) => name.clone().into(),
                ProjectChoice::New => crate::i18n::t("palette.new_project").into(),
            },
            move |choice| {
                let path = match choice {
                    ProjectChoice::In(None) => return None,
                    ProjectChoice::In(Some(_)) => icon::PROJECT,
                    ProjectChoice::New => icon::PLUS,
                };
                Some(row_icon(t, path).into_any_element())
            },
            |form, choice| match choice {
                ProjectChoice::In(project) => form.project = project,
                ProjectChoice::New => {
                    form.naming_project = true;
                    form.needs_focus = Some(form.project_name.clone());
                }
            },
            cx,
        )
    }

    pub(crate) fn connect(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.save_form(true, window, cx);
    }

    /// The form's Connect, or its Save when editing, from the keyboard.
    pub(crate) fn submit_connection(
        &mut self,
        _: &SubmitConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The engine and project pickers open over the form, inside its key
        // context, and do not take the chord themselves.
        if self.palette.is_some() {
            return;
        }
        self.save_form(true, window, cx);
    }

    /// `connect` is for a new profile: whether it comes to the front and
    /// opens, or is only added. An edit reconnects as `save_profile` decides.
    pub(crate) fn save_form(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.form else {
            return;
        };
        if form.creating_database.is_some()
            || (connect && form.editing.is_none() && self.missing_driver(form.target()).is_some())
        {
            return;
        }
        // Nothing is written in this session, so with no connection opened
        // either, a save would only look like one.
        if !connect && self.store_unreadable {
            if let Some(form) = &mut self.form {
                form.notice = None;
                form.error = Some(
                    crate::i18n::t("profiles.could_not_save_the_connection_because_writes").into(),
                );
            }
            cx.notify();
            return;
        }
        let color = form.color;
        let mode = form.mode;
        let shortcuts = form.shortcuts.clone();
        let folds = form.folds.clone();
        let editing = form.editing.clone();
        let removed = form.removed(cx);
        let typed = form
            .naming_project
            .then(|| form.project_name.read(cx).value().to_string());
        let project =
            projects::chosen_project(typed.as_deref(), form.project.as_deref(), &self.projects);
        let ((name, mut config), project) = match form
            .config(cx)
            .and_then(|profile| project.map(|project| (profile, project)))
        {
            Ok(saved) => saved,
            Err(error) => {
                if let Some(form) = &mut self.form {
                    form.error = Some(error);
                }
                cx.notify();
                return;
            }
        };
        let behaviour = match form.behaviour(cx) {
            Ok(behaviour) => behaviour,
            Err(error) => {
                if let Some(form) = &mut self.form {
                    form.error = Some(error);
                }
                cx.notify();
                return;
            }
        };
        let only_database = form.only_database(&config);
        // As Test connection and every connect will judge it: under the mode
        // the profile has, which for a new one is the form's.
        let (script_mode, script_confirmed) = editing
            .as_deref()
            .and_then(|id| self.profiles.iter().find(|profile| profile.id == id))
            .map_or((mode, Vec::new()), |profile| {
                (profile.effective_mode(), profile.confirmed.clone())
            });
        if let Err(error) = sql::startup_statements(
            config.engine(),
            script_mode,
            &script_confirmed,
            &behaviour.startup_script,
        ) {
            if let Some(form) = &mut self.form {
                form.error = Some(error);
            }
            cx.notify();
            return;
        }
        if let Some(editing) = editing.as_deref()
            && let Some(profile) = self.profiles.iter().find(|profile| profile.id == editing)
        {
            keep_schema(&mut config, &profile.config);
        }

        if let Some(running) = editing.as_deref().and_then(|id| {
            self.profiles
                .iter()
                .find(|profile| profile.id == id)
                .filter(|profile| profile.config.needs_reconnect(&config))
                .and_then(|_| self.running_import_into(id))
        }) {
            if let Some(form) = &mut self.form {
                form.error = Some(crate::i18n::tf(
                    "profiles.an_import_into_is_running_on_this",
                    &[("running", &running)],
                ));
            }
            cx.notify();
            return;
        }
        // The reconnect would drop the sessions, and the server would roll
        // back work the user chose neither to commit nor to discard.
        if editing.as_deref().is_some_and(|id| {
            self.profiles.iter().any(|profile| {
                profile.id == id
                    && profile.config.needs_reconnect(&config)
                    && profile.any_transaction_open()
            })
        }) {
            if let Some(form) = &mut self.form {
                form.error = Some(transaction_blocks_save().into());
            }
            cx.notify();
            return;
        }
        if let Some(id) = editing.as_ref()
            && self
                .profiles
                .iter()
                .any(|p| p.id == *id && p.config.retargets(&config))
            && self.hold_boards(boards::Exit::Retarget(id.clone()), cx)
        {
            return;
        }
        self.form = None;
        if let Some(project) = &project {
            self.project_named(project);
        }
        match editing {
            Some(id) => {
                // A save that reconnects starts its connect in `save_profile`,
                // which reads the script then: the new one, or the old one
                // would run on the new target before anything noticed.
                if let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id)
                    && profile.config.needs_reconnect(&config)
                {
                    profile.behaviour.startup_script = behaviour.startup_script.clone();
                }
                // Queued ahead of the reconnect `save_profile` may start, so
                // its Keychain read finds the removed secrets already gone.
                self.forget_secrets(&id, &removed, cx);
                self.save_profile(&id, name, config, color, window, cx);
                self.set_behaviour(&id, behaviour, cx);
                if self.group_of(&id) != project.as_deref()
                    && let Some(index) = self.profiles.iter().position(|profile| profile.id == id)
                {
                    self.move_to_project(index, project.as_deref(), cx);
                }
            }
            None => {
                // The welcome surface lists the new connection. In a session,
                // leave room for an error that arrived while the form was open.
                // A failure of the write itself must still replace the confirmation.
                if !connect
                    && self
                        .profile()
                        .is_some_and(|profile| profile.session.shown_notice().is_none())
                {
                    self.confirm(
                        crate::i18n::tf("profiles.saved_without_connecting", &[("name", &name)]),
                        cx,
                    );
                }
                let index =
                    self.create_profile(name, config, color, mode, Origin::Form, window, cx);
                // Before `activate`, which starts the first connect: that
                // connect has to read with the form's settings.
                let id = self.profiles[index].id.clone();
                self.set_behaviour(&id, behaviour, cx);
                if let Some(database) = only_database {
                    self.profiles[index].include.databases = vec![database];
                    self.remember_profiles(cx);
                }
                if shortcuts != Shortcuts::default() || !folds.is_empty() {
                    self.profiles[index].shortcuts = shortcuts;
                    self.profiles[index].folds = folds;
                    self.remember_profiles(cx);
                    let id = self.profiles[index].id.clone();
                    self.refresh_query_library(&id, cx);
                }
                if project.is_some() {
                    self.move_to_project(index, project.as_deref(), cx);
                }
                if connect {
                    self.activate(index, cx);
                } else {
                    self.refocus_front();
                }
            }
        }
    }

    pub(super) fn observe_ssm_cleanup(
        &mut self,
        attempt: &crate::db::ConnectAttempt,
        cx: &mut Context<Self>,
    ) {
        // Holds only the report's slot, never the attempt: setup that fails
        // before a Tunnel exists resolves it to None once the attempt goes.
        let result = attempt.observe_cleanup();
        let cleanup = self.cleanup.clone();
        // Delivery and retry ownership survive the originating window and form.
        // The report carries the original selection a retry needs.
        cx.spawn(async move |_, _| {
            if let Some(result) = result.await {
                cleanup.add(result);
            }
        })
        .detach();
    }

    /// The one writer of a profile's [`Behaviour`], which is not part of its
    /// connection: changing it re-reads over the session already open and
    /// never reconnects, so no tab closes. A profile with no session only
    /// stores the value, which its next connect reads.
    pub(crate) fn set_behaviour(&mut self, id: &str, behaviour: Behaviour, cx: &mut Context<Self>) {
        let Some(index) = self.profiles.iter().position(|profile| profile.id == id) else {
            return;
        };
        let profile = &mut self.profiles[index];
        if profile.behaviour == behaviour {
            return;
        }
        let depth_changed = profile.behaviour.depth != behaviour.depth;
        let script_changed = profile.behaviour.startup_script != behaviour.startup_script;
        let keep_alive_changed = profile.behaviour.keep_alive != behaviour.keep_alive;
        let idle_changed = profile.behaviour.idle_timeout != behaviour.idle_timeout;
        profile.behaviour = behaviour;
        self.remember_profiles(cx);
        if keep_alive_changed {
            // A new interval counts from now and a cleared one drops the timer;
            // neither touches the connection.
            self.arm_keep_alive(id, cx);
        }
        if idle_changed {
            // Counted from the last use, so a longer timeout is not cut short
            // by one that was shorter, and a cleared one drops the timer.
            self.arm_idle(id, cx);
        }
        let profile = &mut self.profiles[index];
        if profile.connection().is_none() {
            // Nothing live to disagree with the text: the next connect reads
            // it. A save that reconnects is in this arm too, and the connect
            // it started has its landing check the script (`begin_connect`).
            return;
        }
        if script_changed {
            // The sessions already open were given the statements the connect
            // ran, and are not changed under the user.
            profile.session.notice = Some(
                crate::i18n::t("profiles.the_startup_script_applies_from_the_next").to_string(),
            );
        }
        if !depth_changed {
            return;
        }
        self.queue_schema_refresh(index, true, cx);
    }

    // A read already in flight may predate a restore or a depth change.
    pub(super) fn queue_schema_refresh(
        &mut self,
        index: usize,
        announce: bool,
        cx: &mut Context<Self>,
    ) {
        let profile = &mut self.profiles[index];
        let under_way = profile.refreshing_schema()
            || matches!(
                profile.catalog,
                CatalogState::Loading | CatalogState::Loaded(_, Routines::Loading)
            );
        profile.reread_after_load = under_way;
        if !under_way {
            self.start_schema_refresh(index, announce, cx);
        }
    }

    /// Opens the form's connection and throws it away, so a profile can be
    /// checked before it is saved. The same open, keychain lookup and
    /// Read-only hold `begin_connect` does, or a pass here would not mean the
    /// connect will.
    pub(crate) fn test_connection(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        if form.creating_database.is_some() || self.driver_manager.missing(form.target()).is_some()
        {
            return;
        }
        let mut config = match form.config(cx) {
            Ok((_, config)) => config,
            Err(error) => {
                form.error = Some(error);
                form.test = None;
                cx.notify();
                return;
            }
        };
        let behaviour = match form.behaviour(cx) {
            Ok(behaviour) => behaviour,
            Err(error) => {
                form.error = Some(error);
                form.test = None;
                cx.notify();
                return;
            }
        };
        let editing = form.editing.clone();
        // A Test tries what a save would keep: a secret marked to be removed
        // is not filled in from the Keychain.
        let removed = form.removed(cx);
        let keeps = move |field| !removed.contains(&field);
        let (mode, confirmed) = editing
            .as_ref()
            .and_then(|id| self.profiles.iter().find(|profile| &profile.id == id))
            .map_or((form.mode, Vec::new()), |profile| {
                (profile.effective_mode(), profile.confirmed.clone())
            });
        let script = behaviour.startup_script;
        let speaks = config.engine();
        form.error = None;

        let attempt = crate::db::ConnectAttempt::default();
        config.set_connect_attempt(attempt.clone());
        let guard = attempt.guard();
        let cleanup = config.ssm().is_some().then(|| attempt.clone());
        let engine = config.target().label();
        let probe = spawn_blocking(cx.background_executor(), move || {
            let started = std::time::Instant::now();
            let tested = (|| {
                // A blank password on an existing profile means "keep the saved
                // one", which is what the connect would use.
                if let Some(id) = &editing
                    && keeps(SecretField::Password)
                    && config.password_command().is_none()
                    && !config.signs_with_aws()
                    && config.password().is_some_and(str::is_empty)
                    && let Some(password) = store::password(id, config.databricks_workspace())?
                    && let Some(slot) = config.password_mut()
                {
                    *slot = password;
                }
                if let Some(id) = &editing
                    && let Some(ssh) = config.ssh_mut()
                {
                    if ssh.passphrase.is_empty()
                        && keeps(SecretField::SshPassphrase)
                        && let Some(passphrase) = store::ssh_passphrase(id)?
                    {
                        ssh.passphrase = passphrase;
                    }
                    // Only for the login it was saved for: a form moved to
                    // another SSH host is never handed it, even by a Test.
                    if ssh.password.is_empty()
                        && keeps(SecretField::SshPassword)
                        && let Some(password) = store::ssh_password(id, ssh)?
                    {
                        ssh.password = password;
                    }
                }
                if let Some(id) = &editing
                    && keeps(SecretField::ProxyPassword)
                    && let Some(proxy) = config.proxy_mut()
                    && wants_saved_proxy_password(proxy)
                {
                    proxy.password = store::proxy_password(id)?;
                }
                let connection = Connection::open(config).map_err(|error| error.message)?;
                if mode == Mode::ReadOnly {
                    connection
                        .set_read_only(true)
                        .map_err(|error| error.message)?;
                }
                let connection = run_startup(connection, speaks, mode, &confirmed, &script)?;
                Ok::<_, String>(Reported::of(&connection))
            })();
            let elapsed = started.elapsed();
            match &tested {
                Ok(_) => tracing::info!(engine, ?elapsed, "connection test passed"),
                Err(message) => {
                    tracing::info!(engine, ?elapsed, "connection test failed");
                    tracing::debug!(
                        "connection test failed: {}",
                        crate::db::loggable_error(message)
                    );
                }
            }
            tested
        });
        let task = cx.spawn(async move |workspace, cx| {
            let result = probe.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(form) = &mut workspace.form else {
                    return;
                };
                let finished = match result {
                    Ok(reported) => ConnectionTest::Passed(reported),
                    Err(message) => ConnectionTest::Failed(message),
                };
                if let Some(ConnectionTest::Running(task, _guard)) = form.test.replace(finished) {
                    // This task: dropping it here would cancel it mid-run.
                    task.detach();
                }
                cx.notify();
            });
        });
        form.test = Some(ConnectionTest::Running(task, guard));
        if let Some(attempt) = cleanup {
            self.observe_ssm_cleanup(&attempt, cx);
        }
        cx.notify();
    }

    pub(crate) fn save_profile(
        &mut self,
        id: &str,
        name: String,
        config: ConnectionConfig,
        color: Option<ConnectionColor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Removed while the form sat open: there is nothing
        // left to save onto, and the id is the only handle the form kept.
        let Some(index) = self.profiles.iter().position(|profile| profile.id == id) else {
            cx.notify();
            return;
        };

        let workspace = config.databricks_workspace().map(str::to_owned);
        let password = password_to_persist(&config, Origin::Form).map(str::to_string);
        let passphrase = passphrase_to_persist(&config).map(str::to_string);
        let ssh_password = ssh_password_to_persist(&config).cloned();
        let proxy_password = proxy_password_to_persist(&config).map(str::to_string);
        let profile = &mut self.profiles[index];
        // An idle profile will not reconnect below. Retire any previous
        // Install and connect action before saving its new destination,
        // credentials or startup script under the same id and driver.
        if matches!(profile.state, ProfileState::Idle)
            && self
                .driver_manager
                .missing(profile.config.target())
                .is_some()
        {
            self.next_generation += 1;
            profile.generation = self.next_generation;
        }
        let target_changed = profile.config.needs_reconnect(&config);
        let former_workspace = profile.config.databricks_workspace().map(str::to_owned);
        let orphaned_proxy_password = drops_saved_proxy_password(&profile.config, &config);
        // One typed with the edit is saved over it instead.
        let orphaned_ssh_password =
            ssh_password.is_none() && drops_saved_ssh_password(&profile.config, &config);
        // A profile left idle, disconnected or never opened, opens on the
        // edited config whenever it is next picked.
        let retargeted = profile.config.retargets(&config);
        if retargeted {
            self.dashboard = None;
        }
        let reconnect = target_changed && !matches!(profile.state, ProfileState::Idle);
        // The visibility dialog's consent was given for the target it described.
        // A new engine makes its stated server-side facts stale; any other change
        // `needs_reconnect` sees points that consent at a server the owner did
        // not name. The whole of `needs_reconnect` counts, a timeout or TLS edit
        // included, and whether or not the profile is open: narrowing needs no
        // consent, and one definition of a changed target is all there is to
        // keep in step.
        // The hide is recorded whatever this window's flag says: a grant saved
        // by another window for the old target must not be taken on for the
        // new one by the save below.
        let engine_changed = profile.config.engine() != config.engine();
        let hide = engine_changed || target_changed;
        let was_visible = profile.agent_visible;
        // Edits staged against the rows the old config reached say nothing
        // about the new one's, where the same key can name another row; kept,
        // a Row view's next leave would send one there unread. A config that
        // reaches the same target another way (a password, a timeout, TLS)
        // keeps them.
        let grids: Vec<_> = match retargeted {
            true => profile
                .session
                .objects
                .iter()
                .filter_map(|tab| match &tab.body {
                    ObjectBody::Relation { results, .. } => Some(results.clone()),
                    _ => None,
                })
                .collect(),
            false => Vec::new(),
        };
        let syntax = config.engine().syntax();
        if profile.config.engine().syntax() != syntax {
            profile.session.set_syntax(syntax, window, cx);
        }
        // A filter on nothing but the own database means "only this one", so
        // it follows the profile to another; any other list is left as written.
        // Compared as the filter compares names, and only between names an entry
        // can list alone.
        if let (Some(old), Some(new)) = (profile.config.database_name(), config.database_name())
            && crate::db::lists_only_itself(&old)
            && crate::db::lists_only_itself(&new)
            && !crate::db::same_name(&old, &new)
            && let [entry] = profile.include.databases.as_slice()
            && crate::db::same_name(entry, &old)
        {
            profile.include.databases = vec![new];
        }
        profile.name = name.clone();
        profile.color = color;
        profile.config = config;
        // The tabs stay open on the new target, so a view in a mode it does
        // not offer is put in the one it does, as a new tab's is.
        let target = profile.config.target();
        for tab in &mut profile.session.objects {
            if let ObjectBody::Relation { edit_mode, .. } = &mut tab.body {
                *edit_mode = edit_mode.on(target);
            }
        }
        // Saved by `remember_profiles` below.
        if hide && self.withdraw_agent_visibility(id, cx) && was_visible {
            let notice = if engine_changed {
                crate::i18n::tf(
                    "profiles.is_hidden_from_agents_because_its_engine",
                    &[("name", &name)],
                )
            } else {
                crate::i18n::tf(
                    "profiles.is_hidden_from_agents_because_its_connection",
                    &[("name", &name)],
                )
            };
            self.note(notice, cx);
        }

        // Only what was typed. A blank field is not an instruction to forget the
        // stored password.
        let mut saves: Vec<_> = [
            password.map(|password| store::set_password(id, workspace.as_deref(), &password)),
            passphrase.map(|passphrase| store::set_ssh_passphrase(id, &passphrase)),
            ssh_password.map(|ssh| store::set_ssh_password(id, &ssh)),
            proxy_password.map(|password| store::set_proxy_password(id, &password)),
        ]
        .into_iter()
        .flatten()
        .collect();
        // After the write: a delete cannot be undone, and a profiles.toml that
        // failed to save, or was skipped as unreadable, still names the proxy
        // user or the tunnel the password was for.
        if self.remember_profiles(cx)
            && !self.store_unreadable
            && !held_by_unavailable(id, &self.unavailable)
        {
            // Switching between a warehouse and another engine changes the
            // Keychain service. Keep the old entry if another profile uses it.
            if former_workspace.is_some() != workspace.is_some()
                && !self.profiles.iter().any(|other| {
                    other.id == id
                        && other.config.databricks_workspace().is_some()
                            == former_workspace.is_some()
                })
            {
                saves.push(store::delete_password(id, former_workspace.as_deref()));
            }
            if orphaned_proxy_password {
                saves.push(store::delete_proxy_password(id));
            }
            // The item is keyed by profile id alone, which a hand-edited file
            // can give another profile that still tunnels.
            let shared =
                self.profiles.iter().enumerate().any(|(at, other)| {
                    at != index && other.id == id && other.config.ssh().is_some()
                });
            if orphaned_ssh_password && !shared {
                saves.push(store::delete_ssh_password(id));
            }
        }
        self.note_keychain_failures(id, saves, cx);
        // The name is the row's label.
        self.rebuild_connections(cx);

        let mut discarded = false;
        for results in grids {
            results.update(cx, |table, cx| {
                let grid = table.delegate_mut();
                if grid.has_pending() {
                    grid.discard_pending();
                    discarded = true;
                    table.refresh(cx);
                }
            });
        }
        if retargeted {
            // Before the reconnect: the cancel goes out over the old
            // connection, as `leave_database`'s does.
            if self.active == Some(index)
                && let Some(profile) = self.profiles.get(index)
            {
                let queries: Vec<u64> = profile.session.queries.iter().map(|tab| tab.id).collect();
                for id in queries {
                    self.stop_queue_on(Tab::Query(id), cx);
                    self.stop_run(Tab::Query(id), cx);
                }
            }
            if let Some(profile) = self.profiles.get_mut(index) {
                discarded |= profile.session.apply_review.is_some()
                    || profile.session.insert_form.is_some()
                    || profile.session.has_unsaved_text(None, cx)
                    || profile
                        .session
                        .queries
                        .iter()
                        .any(|tab| tab.results.read(cx).delegate().has_pending());
                forget_what_was_read(profile, window, cx);
            }
            // Removing a split pane may activate a different profile.
            self.drop_board_tabs(index, cx);
        }
        if discarded {
            self.note(
                crate::i18n::t("profiles.the_connection_now_reaches_a_different_target").into(),
                cx,
            );
        }

        if reconnect {
            self.reconnect(index, cx);
        }
        cx.notify();
    }

    /// Throw the profile's connection away and open a new one, whatever state
    /// the old one is in: a server that restarted leaves a `Connected` socket
    /// nothing answers on, and one that was down at connect leaves `Failed`
    /// with nothing that tries again.
    pub(crate) fn reconnect(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(id) = self.profiles.get(index).map(|profile| profile.id.clone()) else {
            return;
        };
        if let Some(running) = self.running_import_into(&id) {
            self.note(
                crate::i18n::tf(
                    "profiles.an_import_into_is_running_so_the",
                    &[("running", &running)],
                ),
                cx,
            );
            return;
        }
        self.cancel_diagram_reads(index, cx);
        let Some(profile) = self.profiles.get_mut(index) else {
            return;
        };
        mark_objects_stale(profile);
        self.begin_connect(index, cx);
    }

    pub(crate) fn refresh_connection(
        &mut self,
        _: &RefreshConnection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_notice();
        self.refresh_schema(cx);
    }

    /// Read what the server holds again, over the session already open: an
    /// open transaction, a `SET` and a temporary table all outlive this, as
    /// none of them would a new connection.
    ///
    /// What is on screen stays until the relations and routines can replace it
    /// at once, so the sidebar neither blanks nor loses the rows folded open.
    /// With no session to read over, this is a connect.
    pub(crate) fn refresh_schema(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.active {
            self.refresh_schema_of(index, cx);
        }
    }

    /// [`Self::refresh_schema`] for the profile at `index`, which is the front
    /// one except when a read that was under way when a filter or depth was
    /// saved comes
    /// back after the user moved on.
    pub(super) fn refresh_schema_of(&mut self, index: usize, cx: &mut Context<Self>) {
        self.start_schema_refresh(index, true, cx);
    }

    fn start_schema_refresh(&mut self, index: usize, announce: bool, cx: &mut Context<Self>) {
        let Some(id) = self.profiles.get(index).map(|profile| profile.id.clone()) else {
            return;
        };
        self.mark_activity(&id, cx);
        let Some(profile) = self.profiles.get_mut(index) else {
            return;
        };
        let Some(connection) = profile.connection() else {
            self.reconnect(index, cx);
            return;
        };
        // A catalog still loading is this answer, already on its way, and its
        // routines landing later would write over a refresh's.
        if profile.refreshing_schema()
            || matches!(
                profile.catalog,
                CatalogState::Loading | CatalogState::Loaded(_, Routines::Loading)
            )
        {
            return;
        }
        profile.schema_refresh = Some(profile.generation);
        let (id, generation) = (profile.id.clone(), profile.generation);
        let in_transaction = profile.in_transaction;
        let (shown, include) = (profile.shown(), profile.include.clone());
        let cache = catalog_cache(profile, &connection, &shown);
        let depth = profile.behaviour.depth;
        #[cfg(test)]
        if depth >= Depth::Routines {
            self.routine_reads += 1;
        }
        cx.notify();

        let refresh_task = spawn_blocking(cx.background_executor(), move || {
            // A failed read inside the user's transaction fails the transaction
            // on Postgres, so it never goes on that session: with no other to
            // be had, an in-memory database's among them, the refresh says so.
            let lost = |error| (error, connection.is_lost());
            let reader = match in_transaction {
                true => connection.apart().map_err(lost)?,
                false => connection.clone(),
            };
            let catalog = reader.catalog(&shown).map_err(lost)?;
            let routines = (depth >= Depth::Routines).then(|| reader.routines(&shown));
            Ok::<_, (DbError, bool)>((catalog, routines))
        });

        cx.spawn(async move |workspace, cx| {
            let result = refresh_task.await;
            workspace
                .update(cx, |workspace, cx| {
                    let Some(profile) = workspace.issued_to(&id, generation) else {
                        return;
                    };
                    profile.schema_refresh = None;
                    cx.notify();
                    let (mut catalog, routines) = match result {
                        Ok(refreshed) => refreshed,
                        // A session that is gone has no transaction left to
                        // keep, and a new one is the only way to get an answer.
                        Err((_, true)) => {
                            // The new session reads with the saved filter and depth.
                            profile.reread_after_load = false;
                            let index = workspace
                                .profiles
                                .iter()
                                .position(|profile| profile.id == id);
                            if let Some(index) = index {
                                workspace.reconnect(index, cx);
                            }
                            return;
                        }
                        // Anything else, a Postgres transaction that has failed
                        // among them, leaves the session and the sidebar as
                        // they were rather than trading them for an error.
                        Err((error, false)) => {
                            profile.session.metadata_error(error.message);
                            workspace.reread_if_saved(&id, cx);
                            return;
                        }
                    };
                    let routines = match routines {
                        Some(Ok(routines)) => {
                            catalog.merge(routines);
                            Routines::Loaded
                        }
                        Some(Err(error)) => {
                            profile.session.metadata_error(error.message);
                            Routines::Failed
                        }
                        // The depth's choice, not a failure: no notice.
                        None => Routines::Skipped,
                    };
                    // A restore may have finished while this read was running.
                    // Its notice takes precedence over both refresh confirmations.
                    let complete = announce
                        && !profile.reread_after_load
                        && matches!(routines, Routines::Loaded | Routines::Skipped);
                    // Worn until `load_sizes` answers, which a lock can hold up
                    // for as long as the transaction holding it stays open.
                    // What the catalog itself carries stays on top: on some
                    // engines these are its numbers and `load_sizes` has none.
                    // Below `Sizes` nothing reads them, so the old ones go.
                    if let CatalogState::Loaded(old, _) = &profile.catalog {
                        let fresh = catalog.sizes();
                        if depth == Depth::Sizes {
                            catalog.set_sizes(&old.sizes());
                        }
                        catalog.set_sizes(&fresh);
                    }
                    profile.catalog = CatalogState::Loaded(catalog, routines);
                    profile.catalog_include = include;
                    profile.session.structure_requests.clear();
                    mark_objects_stale(profile);
                    workspace.catalog_replaced(&id, generation, true, cache, None, cx);
                    workspace.reload_front_object(&id, cx);
                    workspace.load_sizes(&id, generation, cx);
                    workspace.reload_databases(&id, generation, cx);
                    if complete && workspace.profile().is_some_and(|front| front.id == id) {
                        workspace.confirm(crate::i18n::t("profiles.schema_refreshed").into(), cx);
                    }
                    workspace.reread_if_saved(&id, cx);
                })
                .ok();
        })
        .detach();
    }

    /// A refresh was requested while the read that just landed was under way.
    fn reread_if_saved(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(index) = self.profiles.iter().position(|profile| profile.id == id) else {
            return;
        };
        if std::mem::take(&mut self.profiles[index].reread_after_load) {
            self.start_schema_refresh(index, false, cx);
        }
    }

    /// Ask the server which databases it holds, then offer them in the palette.
    pub(crate) fn select_database(
        &mut self,
        _: &SelectDatabase,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_databases(true, window, cx);
    }

    /// Both pickers ask the connection for the same list, over a session of
    /// its own while a transaction is open (`metadata_reader`). The titlebar
    /// already has a picker open when the answer arrives.
    pub(crate) fn request_databases(
        &mut self,
        open_palette: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_notice();
        let Some(profile) = self.profile() else {
            return;
        };
        let target = profile.config.target();
        if !target.switches_database() {
            self.note(
                crate::i18n::tf(
                    "profiles.a_connection_has_no_other_database_to",
                    &[("target_label", &(target.label()))],
                ),
                cx,
            );
            return;
        }
        let Some(connection) = profile.connection() else {
            self.note(
                crate::i18n::t("session.the_connection_is_not_open").into(),
                cx,
            );
            return;
        };
        let (id, generation) = (profile.id.clone(), profile.generation);
        let in_transaction = profile.in_transaction;
        let shown = profile.shown();
        let asked = shown.clone();
        let Some(listing) = self.profile_mut().map(Profile::start_listing) else {
            return;
        };
        let fetch = spawn_blocking(cx.background_executor(), move || {
            metadata_reader(&connection, in_transaction)
                .and_then(|reader| reader.databases(target.engine, &shown))
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = fetch.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                // Overtaken by a listing started since, which a catalog or a
                // refresh landing starts as readily as a second press. Under
                // the same filter this answer is as good as that one's, and
                // the press still wants its palette; under another, it is
                // asked again, so the keypress is never lost.
                if !profile.latest_listing(listing) && profile.shown() != asked {
                    if workspace.profile().is_some_and(|profile| profile.id == id) {
                        workspace.request_databases(open_palette, window, cx);
                    }
                    return;
                }
                match result {
                    Ok(databases) => profile.databases = databases,
                    Err(error) => {
                        profile.session.notice = Some(error.message);
                        cx.notify();
                        return;
                    }
                }
                // The tree reads the same list for its database rows.
                workspace.rebuild_connections(cx);
                // Moved to another connection while the list was coming: the
                // palette would open over that one's databases. And
                // `open_palette` toggles, so one already up -- a second press,
                // another list -- is left as it is, as is the form.
                cx.notify();
                if open_palette
                    && workspace.profile().is_some_and(|profile| profile.id == id)
                    && workspace.palette.is_none()
                    && workspace.form.is_none()
                {
                    workspace.open_palette(PaletteMode::Database, window, cx);
                }
            });
        })
        .detach();
    }

    /// Move the profile in front onto another database on its server, leaving
    /// behind what it held of this one ([`Self::leave_database`]). Whether it
    /// is on it now, or on its way: a refusal is the notice it set.
    pub(crate) fn set_database(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.clear_notice();
        if let Some(running) = self
            .profile()
            .and_then(|profile| self.running_import_into(&profile.id))
        {
            self.note(
                crate::i18n::tf(
                    "profiles.an_import_into_is_running_so_the_2",
                    &[("running", &running)],
                ),
                cx,
            );
            return false;
        }
        if self
            .profile()
            .is_some_and(|p| p.session.native_job.is_some())
        {
            self.note(
                crate::i18n::t("profiles.wait_for_the_backup_or_restore_to").into(),
                cx,
            );
            return false;
        }
        // An export reads table after table on the connection a switch moves,
        // so the rows after it would come from the other database.
        if self
            .profile()
            .is_some_and(|profile| profile.session.exporting.is_some())
        {
            self.note(
                crate::i18n::t("profiles.an_export_is_running_so_the_database").to_string(),
                cx,
            );
            return false;
        }
        let Some(profile) = self.profile() else {
            return false;
        };
        let Some(configured) = profile.config.database() else {
            return false;
        };
        // As the profile would store it: Redis lists `db3` and stores `3`.
        let mut asked = profile.config.clone();
        asked.set_database(name.clone());
        let unmoved = asked.database() == Some(configured);
        if unmoved || already_on(configured, profile.databases.current.as_deref(), &name) {
            return true;
        }
        if let Some(edited) = self.unapplied_edits(cx) {
            self.note(
                crate::i18n::tf(
                    "profiles.so_the_database_was_not_switched",
                    &[("edited", &edited)],
                ),
                cx,
            );
            return false;
        }
        // Every one of them closes with what was read. Not part of
        // `unapplied_edits`: a disconnect asks that too, and keeps them.
        if self
            .profile()
            .is_some_and(|profile| profile.session.has_unsaved_text(None, cx))
        {
            self.note(
                crate::i18n::t("profiles.a_text_editor_holds_unsaved_text_so").into(),
                cx,
            );
            return false;
        }
        // A switch reconnects or drops the sessions open for other
        // databases, and the server rolls back what the transaction ran.
        if self.profile().is_some_and(Profile::any_transaction_open) {
            self.note(transaction_blocks_switch().into(), cx);
            return false;
        }

        self.dashboard = None;
        self.leave_database(window, cx);

        let Some(index) = self.active else {
            return false;
        };
        let Some(profile) = self.profile_mut() else {
            return false;
        };
        // The database a DuckDB file opens as is held as none picked, so the
        // profile still opens on it once the file is renamed.
        let opened = profile
            .connection()
            .and_then(|connection| connection.current_database().map(str::to_string));
        let left = (
            profile.config.database().unwrap_or_default().to_string(),
            profile.config.schema().map(str::to_string),
        );
        profile
            .config
            .set_database(match opened.as_deref() == Some(name.as_str()) {
                true => String::new(),
                false => name,
            });
        let in_session = profile.config.target().switches_database_in_session();
        // The new connection's connect puts it back rather than reading it all
        // again ([`keeps_catalog_across_switch`]).
        if !in_session && keeps_catalog_across_switch(profile, &left.0) {
            let kept = std::mem::replace(&mut profile.catalog, CatalogState::Loading);
            if let CatalogState::Loaded(catalog, routines) = kept {
                profile.kept_catalog = Some(KeptCatalog {
                    config: profile.config.clone(),
                    catalog,
                    routines,
                });
            }
        }
        // A grant was given for the database the dialog named, and the lane
        // follows the profile's config, so it ends here as an edited target's
        // does in `save_profile`.
        let id = profile.id.clone();
        let hidden = profile.agent_visible.then(|| profile.name.clone());
        self.withdraw_agent_visibility(&id, cx);
        if let Some(name) = hidden {
            self.note(
                crate::i18n::tf(
                    "profiles.is_hidden_from_agents_because_its_database",
                    &[("name", &name)],
                ),
                cx,
            );
        }
        self.remember_profiles(cx);
        match in_session {
            true => self.use_database(index, left, cx),
            false => self.reconnect(index, cx),
        }
        true
    }

    /// Which grid of the profile in front holds cell edits nobody applied,
    /// said as the start of a refusal.
    fn unapplied_edits(&self, cx: &App) -> Option<String> {
        unapplied_edits_of(self.profile()?, cx)
    }

    /// What closing a profile's connection changes in the profile itself, shared
    /// by [`Self::disconnect`] and the idle close: the sessions go, an open
    /// transaction with them, and every answer issued to the old generation
    /// lands on one that is no longer the profile's and is dropped. Tabs and
    /// buffers stay. Answers whether an open transaction was rolled back, which
    /// only a disconnect the user asked for can meet.
    ///
    /// An SSM session the connection held is cleaned up as it closes, and a
    /// cleanup the service did not confirm is said once it answers.
    pub(super) fn close_sessions(&mut self, index: usize) -> bool {
        self.next_generation += 1;
        let generation = self.next_generation;
        let Some(profile) = self.profiles.get_mut(index) else {
            return false;
        };
        let rolled_back = profile.in_transaction && profile.connection().is_some();
        tracing::info!(
            connection = crate::logging::connection_number(&profile.id),
            engine = profile.config.target().label(),
            was_connected = profile.connection().is_some(),
            rolled_back,
            "disconnected"
        );
        profile.generation = generation;
        // A read the old generation had under way lands nowhere now, and every
        // read of the new one takes the saved filter and depth as it starts.
        profile.reread_after_load = false;
        profile.drop_sessions();
        profile.keep_alive_task = None;
        profile.idle_task = None;
        profile.state = ProfileState::Idle;
        profile.in_transaction = false;
        profile.autocommit_off = false;
        profile.transaction_statements.clear();
        profile.transaction_in_flight = None;
        profile.session.auto_after_end = None;
        profile.session.manual_after_begin = None;
        profile.session.refresh_on_connect = None;
        profile.session_changed = false;
        profile.session.clear_prompts();
        mark_objects_stale(profile);
        rolled_back
    }

    /// Closes the connection in front and leads to the welcome surface. Its
    /// tabs and buffers stay for the next time it is picked, the rows on them
    /// stale; what goes is the session, and with it an open transaction.
    pub(crate) fn disconnect(
        &mut self,
        _: &Disconnect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_notice();
        let Some(id) = self.profile().map(|profile| profile.id.clone()) else {
            return;
        };
        if let Some(running) = self.running_import_into(&id) {
            self.note(
                crate::i18n::tf(
                    "profiles.an_import_into_is_running_so_the_3",
                    &[("running", &running)],
                ),
                cx,
            );
            return;
        }
        if let Some(edited) = self.unapplied_edits(cx) {
            self.note(
                crate::i18n::tf(
                    "profiles.so_the_connection_was_not_closed",
                    &[("edited", &edited)],
                ),
                cx,
            );
            return;
        }
        if self
            .profile()
            .is_some_and(|p| p.session.native_job.is_some())
        {
            self.note(
                crate::i18n::t("profiles.wait_for_the_backup_or_restore_to_2").into(),
                cx,
            );
            return;
        }
        // Home has no status bar to cancel it from, and the export holds a
        // connection of its own until it ends.
        if let Some(exporting) = self
            .profile()
            .and_then(|profile| profile.session.exporting.as_ref())
        {
            let file = exporting.file.clone();
            self.note(
                crate::i18n::tf(
                    "profiles.an_export_to_is_running_so_the",
                    &[("file", &file)],
                ),
                cx,
            );
            return;
        }
        if self.hold_boards(boards::Exit::Disconnect(id.clone()), cx) {
            return;
        }
        let persisted = self.persist_buffer(cx);
        // Not running, which was refused above: its column lookup answers by
        // file alone, and would land on whatever the profile next opens.
        self.abandon_import(&id, cx);
        // Files opened while the connect was on its way would otherwise run
        // on whichever connect lands next, over what their tabs hold by then.
        self.runs_on_connect.retain(|(waiting, ..)| *waiting != id);
        // Before the connection goes: the cancel goes out over it, and a run
        // left going holds a clone of it, its session and tunnel with it.
        let (queries, objects) = self
            .profile()
            .map(|profile| {
                let session = &profile.session;
                (
                    session.queries.iter().map(|tab| tab.id).collect::<Vec<_>>(),
                    session.objects.iter().map(|tab| tab.id).collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        for query in queries {
            self.stop_queue_on(Tab::Query(query), cx);
            self.stop_run(Tab::Query(query), cx);
        }
        for object in objects {
            self.stop_run(Tab::Object(object), cx);
            self.cancel_count(object, cx);
        }
        if let Some(index) = self.active {
            self.cancel_diagram_reads(index, cx);
        }
        let Some(index) = self.active else {
            return;
        };
        self.expire_ssh_visibility(index, cx);
        let rolled_back = self.close_sessions(index);
        let Some(profile) = self.profiles.get(index) else {
            return;
        };
        let name = profile.name.clone();
        let departing = profile.id.clone();
        let was_split = self.split.is_some();
        // A surviving split pane can become active directly, without
        // activate_profile clearing the departing connection's snapshots.
        self.dashboard = None;
        self.active = None;
        self.leave_connection(&departing, window, cx);
        self.drop_board_tabs(index, cx);
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        if was_split && self.view_mode() == crate::sidebar::ViewMode::Complex {
            self.select_pane_connection(cx);
        }
        self.refocus_front();
        if let Err(message) = persisted {
            self.note(message, cx);
        } else if rolled_back {
            self.note(
                crate::i18n::tf(
                    "profiles.disconnected_from_its_open_transaction_was_rolled",
                    &[("name", &name)],
                ),
                cx,
            );
        }
        cx.notify();
    }

    /// Close what the profile in front holds of the database it is leaving.
    ///
    /// Object tabs of the database left go, and their grid snapshots with
    /// them: both are keyed by schema and name within the database, so one
    /// left open would name a relation that may not exist here and a
    /// relation of the same name would read the old one's rows back. A tab of
    /// another database stays: it names a relation there, and its session
    /// opens again on its next read. Query
    /// tabs keep their SQL, which is the user's to run wherever they like, but
    /// drop their results and a New row form open on one: those rows belong
    /// to the database left behind, and an edit staged on them, or a row
    /// added beside them, would be applied to this one.
    fn leave_database(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let session = &profile.session;
        let active = session.active;
        // Only the tabs of the database being left: one of another database
        // names a relation of that database, which this switch does not touch.
        let mut closing = session
            .objects
            .iter()
            // Dashboards own snapshots. Their refresh source already checks
            // the original scope, and switching database revokes sharing.
            .filter(|tab| tab.database.is_none() && !matches!(tab.body, ObjectBody::Board(_)))
            .map(|tab| tab.id)
            .collect::<Vec<_>>();
        // The tab in front closes last, so the one it hands the front to is a
        // query tab that stays rather than a sibling about to close too.
        closing.sort_by_key(|id| Tab::Object(*id) == active);
        let queries = session.queries.iter().map(|tab| tab.id).collect::<Vec<_>>();
        let profile_id = profile.id.clone();
        // Not running, which a switch refuses and a connect cannot have: the
        // dialog names a table of the database being left.
        self.abandon_import(&profile_id, cx);
        // Its tables, and the keys read of them, are the database's being left.
        if let Some(profile) = self.profile_mut() {
            profile.session.schema_export = None;
        }
        // A Show Grants of one of its objects reads and writes through the
        // connection's own session, which the switch moves: left open, its
        // staged changes would run on the same-named object of the next.
        if (self.grants_view.as_ref()).is_some_and(|view| {
            view.profile == profile_id
                && (view.object.as_ref()).is_some_and(|object| object.database.is_none())
        }) {
            self.grants_view = None;
        }
        for id in closing {
            self.close_object(id, window, cx);
        }
        // Before the reconnect: the cancel goes out over the old connection.
        for id in queries {
            self.stop_queue_on(Tab::Query(id), cx);
            self.stop_run(Tab::Query(id), cx);
        }

        let Some(profile) = self.profile_mut() else {
            return;
        };
        let (left, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut profile.session.pending_objects)
            .into_iter()
            .partition(|object| object.database.is_none());
        profile.session.pending_objects = kept;
        for object in left {
            let key = store::object_grid_key(&object.schema, &object.name, &object.filter);
            let _ = store::remove_grid(&profile.id, &key);
        }
        forget_what_was_read(profile, window, cx);
        profile.databases = Databases::default();
        profile.roles = RolesState::default();
    }

    /// The connect's half of [`Self::leave_database`], for a profile whose
    /// picked database was gone when it opened.
    pub(crate) fn leave_database_left_behind(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profile_mut().filter(|profile| profile.left_database) else {
            return;
        };
        profile.left_database = false;
        // Said after what the connect says of the database.
        if profile.session.has_unsaved_text(None, cx) {
            let said = profile.session.notice.take().unwrap_or_default();
            let said = format!(
                "{said} {}",
                crate::i18n::t("profiles.the_unsaved_text_of_its_text_editors")
            );
            profile.session.notice = Some(said.trim_start().to_string());
        }
        self.leave_database(window, cx);
        self.remember_profiles(cx);
    }

    /// Move the open connection onto the database the profile at `index` now
    /// names, where that is a `USE` and not a new connection
    /// ([`Target::switches_database_in_session`]). The catalog is read again
    /// under a new generation, as a connect would; a `USE` that fails puts
    /// the profile back on `left`, the database and schema it was on.
    fn use_database(
        &mut self,
        index: usize,
        left: (String, Option<String>),
        cx: &mut Context<Self>,
    ) {
        let Some(connection) = self.profiles.get(index).and_then(Profile::connection) else {
            // Opening applies the pick.
            self.reconnect(index, cx);
            return;
        };
        self.next_generation += 1;
        let generation = self.next_generation;
        let Some(profile) = self.profiles.get_mut(index) else {
            return;
        };
        profile.generation = generation;
        // A read the old generation had under way lands nowhere now, and every
        // read of the new one takes the saved filter and depth as it starts.
        profile.reread_after_load = false;
        profile.drop_sessions();
        profile.catalog = CatalogState::Loading;
        profile.session.structure_requests.clear();
        // A transaction statement still out lands on the old generation and
        // is dropped, so nothing would ever clear what it marked, and every
        // other tab's transaction control would wait on it until a reconnect.
        profile.transaction_in_flight = None;
        let id = profile.id.clone();
        let revision = profile.invalidate_scope();
        connection.set_database(profile.config.database_name().as_deref());
        self.revoke_grants(Some(&id));
        let applying = connection.clone();
        let set = spawn_blocking(cx.background_executor(), move || applying.apply_schema());
        self.refresh_explorer(&id, cx);
        cx.notify();
        cx.spawn(async move |workspace, cx| {
            let result = set.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                if let Err(error) = result {
                    let (database, schema) = left;
                    profile.invalidate_scope();
                    profile.config.set_database(database);
                    profile.config.set_schema(schema);
                    connection.set_database(profile.config.database_name().as_deref());
                    connection.set_schema(profile.config.schema());
                    profile.session.notice = Some(error.message);
                    workspace.remember_profiles(cx);
                } else {
                    profile.confirm_scope(revision);
                }
                workspace.load_catalog(&id, generation, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Offer the schemas the catalog already holds, to pick the active one.
    pub(crate) fn select_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.offer_schemas(SchemaPick::Activate, window, cx);
    }

    /// The same list, to export one. Opened whether or not the engine picks an
    /// active schema, since MySQL has schemas to export and none to switch to.
    pub(crate) fn pick_schema_to_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.offer_schemas(SchemaPick::Export, window, cx);
    }

    fn offer_schemas(&mut self, pick: SchemaPick, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_notice();
        let Some(profile) = self.profile() else {
            return;
        };
        let target = profile.config.target();
        let offered = match pick {
            SchemaPick::Activate => target.picks_schema(),
            SchemaPick::Export => target.exports_schema().is_some(),
        };
        if !offered {
            return;
        }
        let unready = match (&profile.state, &profile.catalog) {
            (ProfileState::Connected(_), CatalogState::Loaded(..)) => None,
            (ProfileState::Connected(_), CatalogState::Loading) => {
                Some(crate::i18n::t("profiles.the_schemas_are_still_loading"))
            }
            (ProfileState::Connected(_), CatalogState::Failed(_)) => {
                Some(crate::i18n::t("profiles.the_catalog_did_not_load_so_there"))
            }
            _ => Some(crate::i18n::t("session.the_connection_is_not_open")),
        };
        match unready {
            Some(message) => self.note(message.into(), cx),
            None => self.open_palette(PaletteMode::Schema(pick), window, cx),
        }
    }

    /// Make `name` the profile's active schema, on the sessions it has open
    /// and the ones it opens later, without a reconnect: tabs, results and
    /// staged edits all stay. A statement running holds the session, so the
    /// `SET` waits for it rather than cancelling it. Whether it is the active
    /// schema now, or on its way: a refusal is the notice it set.
    pub(crate) fn set_schema(&mut self, name: String, cx: &mut Context<Self>) -> bool {
        self.clear_notice();
        let Some(profile) = self.profile() else {
            return false;
        };
        // Not `active_schema`: picking the one shown while none is stored
        // still pins it, whatever the role's own `search_path` says.
        if profile.config.schema() == Some(name.as_str()) {
            return true;
        }
        // A connect in flight was handed the config before this, and the
        // reconnect that would hand it the new one can be refused.
        if matches!(profile.state, ProfileState::Connecting { .. }) {
            self.note(
                crate::i18n::t("profiles.the_connection_is_still_opening_so_the").into(),
                cx,
            );
            return false;
        }
        // A `SET` inside the user's transaction is undone by their ROLLBACK,
        // which would leave the titlebar naming a schema the session left.
        // Snowflake's rides on each request instead, out of a ROLLBACK's reach.
        // The session checks again once a statement still running lets go.
        if profile.in_transaction
            && profile
                .config
                .engine()
                .schema_switch_waits_for_transaction()
        {
            self.note(
                crate::i18n::t("profiles.a_transaction_is_open_on_this_connection").into(),
                cx,
            );
            return false;
        }
        let Some(profile) = self.profile_mut() else {
            return false;
        };
        // The schema left behind was open only for being the active one, and
        // would otherwise close under the user.
        if let Some(leaving) = profile.active_schema().map(explorer::schema_row) {
            profile.folds.entry(leaving).or_insert(true);
        }
        let picked = explorer::schema_row(&name);
        profile.folds.insert(picked.clone(), true);
        let previous = profile.config.schema().map(str::to_string);
        profile.config.set_schema(Some(name.clone()));
        let (id, generation) = (profile.id.clone(), profile.generation);
        let connection = profile.connection();
        let revision = profile.invalidate_scope();
        self.revoke_grants(Some(&id));
        self.remember_profiles(cx);
        self.rebuild_explorer_opening(&id, true, Some(picked), cx);
        cx.notify();
        let Some(connection) = connection else {
            return true;
        };
        // Recorded here, in the order the switches were made, so that
        // whichever thread applies last applies the latest.
        connection.set_schema(Some(&name));
        let applying = connection.clone();
        let set = spawn_blocking(cx.background_executor(), move || applying.apply_schema());
        cx.spawn(async move |workspace, cx| {
            let result = set.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                let Err(error) = result else {
                    profile.confirm_scope(revision);
                    cx.notify();
                    return;
                };
                // A later switch already holds the config, and is its own to
                // report.
                if profile.config.schema() == Some(name.as_str()) {
                    profile.invalidate_scope();
                    profile.config.set_schema(previous.clone());
                    connection.set_schema(previous.as_deref());
                }
                profile.session.notice = Some(error.message);
                workspace.remember_profiles(cx);
                cx.notify();
            });
        })
        .detach();
        true
    }

    pub(crate) fn open_connection_form(
        &mut self,
        _: &NewConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.current_group().map(str::to_string);
        self.new_connection_in(project, window, cx);
    }

    /// Opens the form for a new connection that joins `project`.
    pub(crate) fn new_connection_in(
        &mut self,
        project: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut form = ConnectionForm::new(None, window, cx);
        form.project = project;
        self.form = Some(form);
        self.pending_project_deletion = None;
        cx.notify();
    }

    /// The saved secrets an edit marked to be removed, deleted from the
    /// Keychain. Asked for outright, so not held back by a failed write of
    /// `profiles.toml` as an orphan's delete is; only by a profile this build
    /// cannot read that may share the id.
    fn forget_secrets(&mut self, id: &str, removed: &[SecretField], cx: &mut Context<Self>) {
        if removed.is_empty() || held_by_unavailable(id, &self.unavailable) {
            return;
        }
        let workspace = self
            .profiles
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.config.databricks_workspace());
        let deletes = removed
            .iter()
            .map(|field| match field {
                SecretField::Password => store::delete_password(id, workspace),
                SecretField::SshPassphrase => store::delete_ssh_passphrase(id),
                SecretField::SshPassword => store::delete_ssh_password(id),
                SecretField::ProxyPassword => store::delete_proxy_password(id),
            })
            .collect();
        self.note_keychain_failures(id, deletes, cx);
    }

    /// Opens the form over a saved connection, in its own project.
    pub(crate) fn edit_profile(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.get(index) else {
            return;
        };
        let mut form = ConnectionForm::editing(profile, window, cx);
        form.project = self.group_of(&profile.id).map(str::to_string);
        let id = profile.id.clone();
        // The form this read is for, told apart from a later one opened on the
        // same profile.
        let opened = form.opened;
        let saved_task = saved_secrets(profile, cx);
        self.form = Some(form);
        cx.notify();
        cx.spawn_in(window, async move |workspace, cx| {
            let saved = saved_task.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                // Closed, or another form opened, while the Keychain answered.
                let Some(form) = workspace.form.as_mut().filter(|form| {
                    form.opened == opened && form.editing.as_deref() == Some(id.as_str())
                }) else {
                    return;
                };
                form.show_saved(saved, window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn import_from(
        &mut self,
        action: &ImportConnections,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.import_connections(action.source, window, cx);
    }

    /// The source is read in the background, since reading one can mean a
    /// Keychain prompt. Each connection comes in Read-only whatever the other
    /// client allowed: it is the one mode that cannot surprise anybody.
    pub(crate) fn import_connections(
        &mut self,
        source: Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.importing || self.pending_import.is_some() {
            return;
        }
        self.importing = true;
        self.note(
            crate::i18n::tf(
                "profiles.reading_connections",
                &[("source_label", &(source.label()))],
            ),
            cx,
        );
        let read = spawn_blocking(cx.background_executor(), move || source.read());
        cx.spawn_in(window, async move |workspace, cx| {
            let report = read.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                workspace.importing = false;
                let report = match report {
                    Ok(report) => report,
                    Err(message) => return workspace.note(message, cx),
                };
                let existing = workspace
                    .profiles
                    .iter()
                    .map(|profile| &profile.config)
                    .collect::<Vec<_>>();
                let fresh = import::fresh_count(&existing, &report.imported);
                // Nothing new to place, so nothing to ask: the summary says
                // what was skipped and why.
                if fresh == 0 {
                    return workspace.add_imported(source, report, None, window, cx);
                }
                // The question takes the reading line's place, as a summary
                // would.
                workspace.clear_notice();
                workspace.pending_import = Some(PendingImport {
                    source,
                    report,
                    fresh,
                    project: Some(crate::i18n::tf(
                        "profiles.imported_from",
                        &[("source_label", &(source.label()))],
                    )),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// The import's question answered: its connections go into the project
    /// picked, made if it is new.
    pub(crate) fn confirm_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_import.take() else {
            return;
        };
        self.add_imported(pending.source, pending.report, pending.project, window, cx);
    }

    /// Notes the summary line once the keychain has answered for every
    /// password, so it can name one that never reached it.
    fn add_imported(
        &mut self,
        source: Source,
        report: import::Report,
        project: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_none = self.profiles.is_empty();
        let mut ids = Vec::new();
        let mut added = import::Report {
            skipped: report.skipped,
            notes: report.notes,
            ..import::Report::default()
        };
        let mut saves = Vec::new();
        for mut imported in report.imported {
            if import::already_have(
                self.profiles.iter().map(|profile| &profile.config),
                &imported.config,
            ) {
                added.skipped.push(import::Skipped {
                    name: imported.name,
                    reason: crate::i18n::t("profiles.already_imported").into(),
                });
                continue;
            }
            let names = self
                .profiles
                .iter()
                .map(|profile| profile.name.clone())
                .collect::<Vec<_>>();
            if names.contains(&imported.name) {
                imported.name = duplicate_profile_name(&imported.name, &names);
            }
            // Saved here rather than by `create_profile`, whose failure note
            // the summary would overwrite: a password that didn't reach the
            // keychain is gone at the next launch, and has to be said.
            let mut config = imported.config.clone();
            let password = config
                .password_mut()
                .map(std::mem::take)
                .filter(|password| !password.is_empty());
            let proxy_password = config
                .proxy_mut()
                .and_then(|proxy| proxy.password.take())
                .filter(|password| !password.is_empty());
            let index = self.create_profile(
                imported.name.clone(),
                config,
                imported.color,
                Mode::ReadOnly,
                Origin::Form,
                window,
                cx,
            );
            if let Some(password) = password {
                let profile = &mut self.profiles[index];
                saves.push((
                    profile.name.clone(),
                    store::set_password(
                        &profile.id,
                        profile.config.databricks_workspace(),
                        &password,
                    ),
                ));
                if let Some(slot) = profile.config.password_mut() {
                    *slot = password;
                }
            }
            if let Some(password) = proxy_password {
                let profile = &mut self.profiles[index];
                saves.push((
                    profile.name.clone(),
                    store::set_proxy_password(&profile.id, &password),
                ));
                if let Some(proxy) = profile.config.proxy_mut() {
                    proxy.password = Some(password);
                }
            }
            added.imported.push(imported);
            ids.push(self.profiles[index].id.clone());
        }

        if let Some(project) = &project
            && !ids.is_empty()
        {
            // New profiles are in no project yet, so they join without
            // leaving one.
            self.project_named(project).connections.extend(ids);
            self.remember_profiles(cx);
            self.rebuild_connections(cx);
        }
        // A first launch has nothing in front yet. Otherwise the connection
        // in front stays there rather than a batch of new ones each
        // connecting in turn.
        if had_none && !added.imported.is_empty() {
            self.activate(0, cx);
        }
        // Until the summary is up, so another import's notes can't come
        // before it and be written over.
        self.importing = true;
        cx.spawn(async move |workspace, cx| {
            for (name, save) in saves {
                if let Err(message) = save.await {
                    let message = format!("{name}: {message}");
                    if !added.notes.contains(&message) {
                        added.notes.push(message);
                    }
                }
            }
            _ = workspace.update(cx, |workspace, cx| {
                workspace.importing = false;
                workspace.note_later(None, added.summary(source), cx);
            });
        })
        .detach();
    }

    /// Notes each of profile `id`'s `saves` that fails, once the keychain has
    /// answered, which a prompt can put off for minutes: by then another
    /// connection may be in front, so the note names this one, as it is
    /// named now, since by then it may be gone.
    fn note_keychain_failures(
        &mut self,
        id: &str,
        saves: Vec<store::Pending<()>>,
        cx: &mut Context<Self>,
    ) {
        if saves.is_empty() {
            return;
        }
        let id = id.to_string();
        let name = self
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| profile.name.clone())
            .unwrap_or_default();
        cx.spawn(async move |workspace, cx| {
            for save in saves {
                if let Err(message) = save.await {
                    _ = workspace.update(cx, |workspace, cx| {
                        workspace.note_later(Some(&id), format!("{name}: {message}"), cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn connect_active(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.profile().map(|profile| &profile.state),
            Some(ProfileState::Idle | ProfileState::Failed(_))
        ) && let Some(index) = self.active
        {
            self.begin_connect(index, cx);
        }
    }

    pub(super) fn recover_connection(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        let Some(index) = self.profiles.iter().position(|profile| {
            profile.id == id
                && profile.generation == generation
                && matches!(profile.state, ProfileState::Failed(_))
        }) else {
            return;
        };
        if self.idle_blocked(index, cx) {
            return;
        }
        self.cancel_diagram_reads(index, cx);
        mark_objects_stale(&mut self.profiles[index]);
        self.start_connection(index, true, cx);
    }

    pub(crate) fn begin_connect(&mut self, index: usize, cx: &mut Context<Self>) {
        self.start_connection(index, false, cx);
    }

    fn start_connection(&mut self, index: usize, recovering: bool, cx: &mut Context<Self>) {
        self.expire_ssh_visibility(index, cx);
        self.next_generation += 1;
        let generation = self.next_generation;
        let Some(profile) = self.profiles.get_mut(index) else {
            return;
        };
        profile.generation = generation;
        // A read the old generation had under way lands nowhere now, and every
        // read of the new one takes the saved filter and depth as it starts.
        profile.reread_after_load = false;
        profile.drop_sessions();
        profile.keep_alive_task = None;
        profile.idle_task = None;
        let attempt = crate::db::ConnectAttempt::default();
        profile.state = ProfileState::Connecting {
            _attempt: attempt.guard(),
        };
        profile.in_transaction = false;
        profile.autocommit_off = false;
        profile.transaction_statements.clear();
        profile.transaction_in_flight = None;
        profile.session.auto_after_end = None;
        profile.session.manual_after_begin = None;
        profile.session.refresh_on_connect = None;
        // The transaction it was holding died with the session, and silently
        // opening another on a connection the user has just watched drop is
        // the kind of surprise this feature exists to avoid.
        profile.auto_commit = true;
        profile.session_changed = false;
        profile.catalog = CatalogState::Loading;
        // A catalog a switch kept belongs to the connection that switch
        // opens; a later edit retargeting the profile supersedes it.
        if (profile.kept_catalog.as_ref()).is_some_and(|kept| kept.config != profile.config) {
            profile.kept_catalog = None;
        }
        // Every structure still out was asked on the old generation, and
        // `issued_to` drops its answer. A structure tab counts an entry here as
        // asked and waits on it, so one caught mid-load would sit on Loading
        // with nothing coming; forgetting them makes its next visit ask again,
        // as `stale` does for a relation tab's rows.
        profile.session.structure_requests.clear();
        // What the old connection listed: an edit may have moved the profile
        // onto another database, and `active_database` reads this first, so a
        // folder would go on naming the old one.
        profile.databases = Databases::default();
        profile.roles = RolesState::default();

        let id = profile.id.clone();
        // A saved profile stays editable while the user decides whether to
        // install. Do not touch the keychain or start a tunnel beforehand.
        if self
            .driver_manager
            .missing(profile.config.target())
            .is_some()
        {
            profile.state = ProfileState::Idle;
            profile.held = false;
            profile.catalog =
                CatalogState::Failed(crate::i18n::t("workspace.driver_required").into());
            self.refresh_explorer(&id, cx);
            cx.notify();
            return;
        }
        let mut config = profile.config.clone();
        config.set_connect_attempt(attempt.clone());
        let mode = profile.mode;
        let confirmed = profile.confirmed.clone();
        let script = profile.behaviour.startup_script.clone();
        let ran_script = script.clone();
        let engine_of = config.engine();
        if config.ssm().is_some() {
            self.observe_ssm_cleanup(&attempt, cx);
        }
        // The sidebar draws the tree whenever there are saved queries, so the
        // old catalog's rows have to leave it with the catalog.
        self.refresh_explorer(&id, cx);
        cx.notify();

        let number = crate::logging::connection_number(&id);
        let engine = config.target().label();
        tracing::info!(connection = number, engine, "connecting");
        tracing::debug!(
            connection = number,
            endpoint = config.endpoint(),
            database = config.database_name().unwrap_or_default(),
            "connecting"
        );
        let connection_task = spawn_blocking(cx.background_executor(), {
            let id = id.clone();
            move || {
                let started = std::time::Instant::now();
                let failed = |stage: &str, message: String| {
                    let elapsed = started.elapsed();
                    tracing::info!(
                        connection = number,
                        engine,
                        stage,
                        ?elapsed,
                        "connect failed"
                    );
                    tracing::debug!(
                        connection = number,
                        "connect failed: {}",
                        crate::db::loggable_error(&message)
                    );
                    message
                };
                let workspace = config.databricks_workspace().map(str::to_owned);
                // A file engine has nothing to authenticate to, so it never
                // reaches the Keychain — and never triggers its prompt. Nor does
                // a password command: a password saved before it is ignored,
                // not deleted.
                if config.password_command().is_none()
                    && !config.signs_with_aws()
                    && let Some(slot) = config.password_mut()
                    && slot.is_empty()
                {
                    match store::password(&id, workspace.as_deref()) {
                        Ok(Some(password)) => *slot = password,
                        // No keychain item is not a missing password: a blank
                        // one is valid, so this connects with what it has.
                        Ok(None) => {}
                        Err(message) => return Err(failed("keychain", message)),
                    }
                }
                // Only a profile with a tunnel reaches for them, and blank is
                // none, as it is for the password.
                if let Some(ssh) = config.ssh_mut() {
                    if ssh.passphrase.is_empty() {
                        match store::ssh_passphrase(&id) {
                            Ok(passphrase) => ssh.passphrase = passphrase.unwrap_or_default(),
                            Err(message) => return Err(failed("keychain", message)),
                        }
                    }
                    // Withheld from a login it was not saved for, whatever
                    // became of the delete an edit to the login queued.
                    if ssh.password.is_empty() {
                        match store::ssh_password(&id, ssh) {
                            Ok(password) => ssh.password = password.unwrap_or_default(),
                            Err(message) => return Err(failed("keychain", message)),
                        }
                    }
                }
                if let Some(proxy) = config.proxy_mut()
                    && wants_saved_proxy_password(proxy)
                {
                    match store::proxy_password(&id) {
                        Ok(password) => proxy.password = password,
                        Err(message) => return Err(failed("keychain", message)),
                    }
                }
                let connection =
                    Connection::open(config).map_err(|error| failed("open", error.message))?;
                // Only Read-only asks the server for anything here: the
                // servers already default to read-write, and a redundant
                // switch to it risks a pooler or proxy that rejects the
                // statement outright. A connect that fails to establish the
                // hold it promised is worse than one that never opened --
                // handing back a connection that looks Read-only but isn't is
                // the one outcome worse than failing to connect.
                if mode == Mode::ReadOnly {
                    connection.set_read_only(true).map_err(|error| {
                        failed(crate::i18n::t("profiles.read_only_hold"), error.message)
                    })?;
                }
                // The replays the driver makes on later sessions run before
                // `query_alongside`, `open_database` and `Routed::resolve` apply
                // the hold. That is safe because every replayed statement passed
                // the gate under the profile's current mode.
                let connection = run_startup(connection, engine_of, mode, &confirmed, &script)
                    .map_err(|message| {
                        failed(crate::i18n::t("profiles.startup_script"), message)
                    })?;
                connection.warm();
                attempt.finish().map_err(|error| error.to_string())?;
                let elapsed = started.elapsed();
                tracing::info!(connection = number, engine, ?elapsed, "connected");
                Ok(connection)
            }
        });

        cx.spawn(async move |workspace, cx| {
            let result = connection_task.await;
            workspace
                .update(cx, |workspace, cx| {
                    let Some(profile) = workspace.issued_to(&id, generation) else {
                        return;
                    };
                    // A mode picked while this was connecting found no
                    // connection to hold (`set_mode`), so this one is held as
                    // the mode it set out under was, and the gate runs what it
                    // cannot read in Read-only on the strength of that hold.
                    let held_otherwise =
                        (profile.mode == Mode::ReadOnly) != (mode == Mode::ReadOnly);
                    // The same for the startup script, in two ways. A mode
                    // lowered meanwhile may refuse a script that ran under the
                    // mode this set out under, and the drivers replay it on
                    // every later session. And a script saved meanwhile -- a
                    // save that edits it and reconnects starts this connect
                    // before the edit lands -- was not the one this ran.
                    let regate = profile.mode < mode && script_refused(profile, profile.mode);
                    let script_moved = profile.behaviour.startup_script != ran_script;
                    let refresh = profile.session.refresh_on_connect.take();
                    if ((held_otherwise || regate) && result.is_ok()) || script_moved {
                        if let Some(index) = workspace.profiles.iter().position(|p| p.id == id) {
                            workspace.start_connection(index, recovering, cx);
                            if !script_moved {
                                workspace.profiles[index].session.refresh_on_connect = refresh;
                            } else if refresh.is_some() {
                                workspace.profiles[index].session.notice = Some(
                                    crate::i18n::t("profiles.refresh_cancelled_because_the_startup_script_changed").into(),
                                );
                            }
                        }
                        return;
                    }
                    // A picked database or schema that is gone opens where
                    // nothing is picked, and the profile follows it there.
                    let unpicked = result.as_ref().ok().and_then(Connection::unpicked).cloned();
                    let refresh = refresh.filter(|_| result.is_ok() && unpicked.is_none());
                    if let Some(unpicked) = &unpicked {
                        match unpicked.database {
                            true => {
                                profile.config.set_database(String::new());
                                profile.left_database = true;
                            }
                            false => profile.config.set_schema(None),
                        }
                        profile.session.notice = Some(unpicked.message.clone());
                    }
                    let reported = result.as_ref().ok().and_then(Reported::of);
                    // A failed SET on the previous connection cannot gate the new one.
                    profile.holds = Arc::default();
                    profile.held = result.is_ok();
                    profile.connected_script = ran_script;
                    profile.state = match result {
                        Ok(connection) => ProfileState::Connected(Box::new(connection)),
                        Err(message) => ProfileState::Failed(message),
                    };
                    // Only onto the database it was kept for: one that was
                    // gone opened where nothing is picked.
                    let kept = profile.kept_catalog.take().filter(|_| {
                        unpicked.is_none() && matches!(profile.state, ProfileState::Connected(_))
                    });
                    let kept = match kept {
                        Some(KeptCatalog {
                            catalog, routines, ..
                        }) => {
                            profile.catalog = CatalogState::Loaded(catalog, routines);
                            true
                        }
                        None => false,
                    };
                    // A plugin's driver is the user's own, so what it reached
                    // is news; what a built-in reached is the profile.
                    if recovering
                        && matches!(profile.state, ProfileState::Connected(_))
                        && unpicked.is_none()
                    {
                        let sentence = crate::i18n::t("profiles.reconnected_session_state_was_reset_the_failed")
                            .to_string();
                        profile.session.notice = Some(sentence.clone());
                        workspace.clear_notice_later(id.clone(), generation, sentence, cx);
                    } else if let Some(reported) = reported
                        && profile.session.notice.is_none()
                    {
                        let sentence = reported.sentence();
                        profile.session.notice = Some(sentence.clone());
                        workspace.clear_notice_later(id.clone(), generation, sentence, cx);
                    }
                    if unpicked.is_some() {
                        workspace.remember_profiles(cx);
                    }
                    workspace.publish_confirmed_mode(&id, generation, cx);
                    workspace.mark_activity(&id, cx);
                    workspace.arm_keep_alive(&id, cx);
                    workspace.arm_idle(&id, cx);
                    match kept {
                        true => workspace.catalog_kept(&id, generation, cx),
                        false => workspace.load_catalog(&id, generation, cx),
                    }
                    workspace.load_import_columns(&id, cx);
                    // A failing preview must not start another recovery loop.
                    if !recovering {
                        workspace.reload_front_object(&id, cx);
                        workspace.run_waiting_files(&id, cx);
                    }
                    if let Some(refresh) = refresh {
                        workspace.resume_snapshot_refresh(&id, refresh, cx);
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    /// The tab in front is already being looked at, so a reconnect or a
    /// refresh has no later visit to re-run it on -- unless it names a relation
    /// of a database the connection is not on, and is about to close.
    fn reload_front_object(&mut self, id: &str, cx: &mut Context<Self>) {
        let active = self.profile().filter(|profile| {
            profile.id == id
                && profile
                    .connection_for(profile.session.active)
                    .is_available()
                && !profile.left_database
        });
        if let Some(Tab::Object(object)) = active.map(|profile| profile.session.active) {
            self.load_relation(object, cx);
        }
    }

    /// The catalog a database switch kept ([`keeps_catalog_across_switch`])
    /// brought up to the database the new connection is on: what reads it
    /// again, the sidebar's open schemas among them, and the database moved to
    /// if it was listed unread.
    fn catalog_kept(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        let database = profile.active_database();
        self.catalog_replaced(id, generation, false, None, None, cx);
        if let Some(database) = database {
            self.read_schema(id, &database, cx);
        }
    }

    pub(crate) fn load_catalog(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        if self.issued_to(id, generation).is_some() {
            self.mark_activity(id, cx);
        }
        #[cfg(test)]
        {
            self.catalog_reads += 1;
        }
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        // Reached with no connection only from a connect that failed, which
        // left the catalog on `Loading` and has nothing after it to clear that:
        // the sidebar would claim it was still loading objects for the rest of
        // the session, behind a status bar already saying the connection was
        // refused. The reason is the status bar's to carry -- repeating it here
        // paints the same sentence twice in the same red.
        let Some(connection) = profile.connection() else {
            profile.catalog = CatalogState::Failed(crate::i18n::t("profiles.not_connected").into());
            profile.reread_after_load = false;
            self.refresh_explorer(id, cx);
            self.catalog_landed(id, cx);
            return;
        };
        let (shown, include) = (profile.shown(), profile.include.clone());
        let cache = catalog_cache(profile, &connection, &shown);
        if let Some(cache) = cache.clone() {
            let cached = spawn_blocking(cx.background_executor(), move || cache.read());
            let (id, shown) = (id.to_string(), shown.clone());
            cx.spawn(async move |workspace, cx| {
                if let Some(catalog) = cached.await {
                    _ = workspace.update(cx, |workspace, cx| {
                        workspace.show_cached_catalog(&id, generation, &shown, catalog, cx);
                    });
                }
            })
            .detach();
        }

        // A clone owns the same session lock. Keep one independent login
        // through the routines and database list, then let it go. Sizes
        // already have a session of their own where they need one.
        let catalog_task = spawn_blocking(cx.background_executor(), move || {
            let reader = connection.initial_catalog_reader()?;
            let catalog = reader.catalog(&shown);
            Ok::<_, DbError>((reader, catalog))
        });

        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let result = catalog_task.await;
            workspace
                .update(cx, |workspace, cx| {
                    let Some(profile) = workspace.issued_to(&id, generation) else {
                        return;
                    };
                    let (reader, result) = match result {
                        Ok((reader, result)) => (Some(reader), result),
                        Err(error) => (None, Err(error)),
                    };
                    let keep = profile.showing_cached_catalog();
                    profile.schema_refresh = None;
                    let failed = result.is_err();
                    profile.catalog = match result {
                        Ok(catalog) => {
                            profile.catalog_include = include;
                            CatalogState::Loaded(catalog, Routines::Loading)
                        }
                        Err(error) => CatalogState::Failed(error.message),
                    };
                    workspace.catalog_replaced(&id, generation, keep, cache, reader.as_ref(), cx);
                    cx.notify();
                    if failed {
                        // No routines will land to consume a queued refresh. Take
                        // it once here, even if the next read also fails.
                        workspace.reread_if_saved(&id, cx);
                    } else if let Some(reader) = &reader {
                        workspace.load_routines(&id, generation, reader.clone(), cx);
                        workspace.load_sizes(&id, generation, cx);
                    }
                    if let Some(reader) = reader {
                        workspace.list_databases_using(&id, generation, Some(reader), cx);
                    }
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn show_cached_catalog(
        &mut self,
        id: &str,
        generation: u64,
        shown: &crate::db::Shown,
        catalog: Catalog,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        // Disk may finish last. Only a still-waiting connection can take
        // this answer, never a new filter or a completed server read.
        if !matches!(profile.state, ProfileState::Connected(_))
            || !matches!(profile.catalog, CatalogState::Loading)
            || profile.shown() != *shown
        {
            return;
        }
        profile.schema_refresh = Some(generation);
        profile.catalog_include = profile.include.clone();
        profile.catalog = CatalogState::Loaded(catalog, Routines::Loading);
        // Leave restored tabs and lazy reads to the live catalog.
        profile.session.completion_columns = completion::ColumnCaches::default();
        self.install_completions(id, cx);
        self.refresh_explorer(id, cx);
        self.catalog_landed(id, cx);
        cx.notify();
    }

    /// Ask the server which databases it holds, into `profile.databases`, for
    /// the connections tree to list beside the connection's own. Only where
    /// the tree is in complex mode and the shape lists other databases, once
    /// per connection and again on a refresh; Select Database asks for itself.
    ///
    /// A failure is said on the profile and leaves the tree as it was: the
    /// connection's own database is still all there to read.
    pub(crate) fn list_databases(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        self.list_databases_using(id, generation, None, cx);
    }

    fn list_databases_using(
        &mut self,
        id: &str,
        generation: u64,
        reader: Option<Connection>,
        cx: &mut Context<Self>,
    ) {
        if self.view_mode() != crate::sidebar::ViewMode::Complex {
            return;
        }
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        if !profile.config.target().levels().lists_other_databases() {
            return;
        }
        let separate = reader.as_ref().is_some_and(Connection::reads_catalog_apart);
        let Some(connection) = reader.or_else(|| profile.connection()) else {
            return;
        };
        let (engine, in_transaction) =
            (profile.config.engine(), profile.in_transaction && !separate);
        // A refresh lists them again, and inside the user's transaction a
        // failed read would fail it on Postgres, as `refresh_schema` says.
        let shown = profile.shown();
        let started = profile.start_listing();
        let listing = spawn_blocking(cx.background_executor(), move || {
            metadata_reader(&connection, in_transaction)
                .and_then(|reader| reader.databases(engine, &shown))
        });
        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let result = listing.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                // Overtaken by a listing started since, perhaps under another
                // filter: that one's answer is the one to show.
                if !profile.latest_listing(started) {
                    return;
                }
                match result {
                    Ok(databases) => profile.databases = databases,
                    Err(error) => profile.session.metadata_error(error.message),
                }
                workspace.rebuild_connections(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// A refresh read the profile's own catalog again: list the databases
    /// again, and read again every other database whose session is open, so
    /// what the tree shows of them is no older than what it shows of the
    /// connection's own.
    fn reload_databases(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        // A session a bound tab opened for a database the filter hides is the
        // tab's, and the tree reads nothing it does not draw: reading it would
        // spend a catalog read on rows the filter keeps off the screen.
        let shown = profile.shown();
        let open: Vec<String> = profile
            .bound
            .iter()
            .filter(|(database, session)| {
                matches!(session, BoundSession::Open(_)) && shown.shows_database(database)
            })
            .map(|(database, _)| database.clone())
            .collect();
        self.list_databases(id, generation, cx);
        for database in open {
            self.load_database_catalog(id, database, generation, cx);
        }
    }

    /// Read `database`, another database of `id`'s server, again over its open
    /// session. With none open it is a first read, which opens one.
    pub(crate) fn reload_database(&mut self, id: &str, database: String, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.iter().find(|found| found.id == id) else {
            return;
        };
        match profile.bound.get(&database) {
            Some(BoundSession::Open(_)) => {
                let generation = profile.generation;
                self.load_database_catalog(id, database, generation, cx);
            }
            // Already on its way: its answer is the fresh one.
            Some(BoundSession::Opening) => {}
            None => self.open_database(id, database, cx),
        }
    }

    /// Open a session for `database`, which is another database of the
    /// profile's server, from the live connection, and read its catalog over
    /// it. Does nothing when one is open or opening. The session is held to
    /// reads inside the open, before it is stored, when the profile is
    /// Read-only, so it never exists unheld; a mode that changed while it
    /// opened drops it and opens another under the new one.
    pub(crate) fn open_database(&mut self, id: &str, database: String, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return;
        };
        if profile.bound.contains_key(&database) {
            return;
        }
        let Some(connection) = profile.connection() else {
            return;
        };
        let (generation, mode) = (profile.generation, profile.mode);
        let releasing = profile.awaiting_write;
        profile
            .bound
            .insert(database.clone(), BoundSession::Opening);
        profile
            .database_catalogs
            .insert(database.clone(), CatalogState::Loading);
        #[cfg(test)]
        self.opened.push(database.clone());
        self.rebuild_connections(cx);

        let opening = spawn_blocking(cx.background_executor(), {
            let database = database.clone();
            move || {
                let session = connection.on_database(&database)?;
                // A session opened during a release can inherit the old
                // Read-only setting from the primary. Confirm its own mode
                // before registering it alongside the sessions being held.
                if mode == Mode::ReadOnly || releasing {
                    session.set_read_only(mode == Mode::ReadOnly)?;
                }
                Ok::<_, DbError>(session)
            }
        });
        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let result = opening.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                // A bound tab's run that opened this database meanwhile kept
                // its own session (`keep_session`), which the tree reads over
                // and runs go on using; this one is dropped.
                if !matches!(profile.bound.get(&database), Some(BoundSession::Opening)) {
                    return;
                }
                match result {
                    Ok(session) => {
                        // Held as the mode it set out under was. A mode
                        // picked meanwhile found no session to hold.
                        if (profile.mode == Mode::ReadOnly) != (mode == Mode::ReadOnly) {
                            profile.bound.remove(&database);
                            workspace.open_database(&id, database, cx);
                            return;
                        }
                        profile
                            .bound
                            .insert(database.clone(), BoundSession::Open(Bound::new(session)));
                        workspace.load_database_catalog(&id, database, generation, cx);
                    }
                    Err(error) => {
                        profile.bound.remove(&database);
                        profile
                            .database_catalogs
                            .insert(database, CatalogState::Failed(error.message));
                        workspace.rebuild_connections(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// What a read or run says when the connection a session was opened for
    /// has ended or been replaced before the session could be kept
    /// ([`Workspace::keep_session`]).
    pub(super) fn session_outlived() -> &'static str {
        crate::i18n::t("profiles.session_outlived")
    }

    /// A session a bound tab's run opened for itself, kept before the run
    /// sends anything on it, so the tree reads the database over it too and a
    /// Cancel on the run finds it. Returns the session the run goes on using:
    /// the one already open when another landed first, the later one being
    /// dropped, and this one on its own, registered nowhere, when the
    /// profile's mode crossed Read-only while it opened (`held` is whether it
    /// was held), which would store a session `sessions_to_hold` had never
    /// seen. A tree's open of the
    /// same database still under way is overtaken: its session is dropped
    /// when it lands (`open_database`). `None`, the session dropped, when the
    /// connection it was opened for has ended or been replaced meanwhile:
    /// nothing is sent for a connection that is gone.
    pub(crate) fn keep_session(
        &mut self,
        id: &str,
        generation: u64,
        database: String,
        held: bool,
        session: Connection,
        cx: &mut Context<Self>,
    ) -> Option<Arc<Bound>> {
        let session = Bound::new(session);
        let profile = self
            .issued_to(id, generation)
            .filter(|profile| profile.connection().is_some())?;
        if let Some(BoundSession::Open(open)) = profile.bound.get(&database) {
            return Some(open.clone());
        }
        if (profile.mode == Mode::ReadOnly) != held {
            return Some(session);
        }
        profile
            .bound
            .insert(database.clone(), BoundSession::Open(session.clone()));
        // The connection's own database is read over its own session, and
        // another is not asked for again once a session is registered. One the
        // filter hides keeps its session for the tab and is never read, since
        // the tree draws nothing of it.
        if profile.active_database().as_deref() != Some(database.as_str())
            && profile.shown().shows_database(&database)
        {
            profile
                .database_catalogs
                .entry(database.clone())
                .or_insert(CatalogState::Loading);
            self.load_database_catalog(id, database, generation, cx);
        }
        Some(session)
    }

    /// Read the catalog of `database` over its open session, then its
    /// routines and sizes, each landing into `profile.database_catalogs` as
    /// the profile's own do into `profile.catalog`. A session that has been
    /// dropped meanwhile takes its answer with it.
    pub(crate) fn load_database_catalog(
        &mut self,
        id: &str,
        database: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.issued_to(id, generation).is_some() {
            self.mark_activity(id, cx);
        }
        let Some(session) = self.session_for(id, &database, generation) else {
            return;
        };
        // The active schema is kept in the connection's own database only.
        let Some(shown) = self
            .issued_to(id, generation)
            .map(|profile| profile.shown().in_another_database(&database))
        else {
            return;
        };
        let asked = shown.clone();
        let task = spawn_blocking(cx.background_executor(), {
            let session = session.clone();
            move || {
                let result = session.metadata(|connection| connection.catalog(&shown));
                let lost = result.is_err() && session.connection.is_lost();
                (result, lost)
            }
        });
        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let (result, lost) = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                if !profile.is_registered(&database, &session) {
                    return;
                }
                // Asked under a filter saved over since: it would put back
                // what that one hides. Read again under this one, if it
                // still shows the database at all.
                let current = profile.shown().in_another_database(&database);
                if current != asked {
                    if current.shows_database(&database) {
                        workspace.load_database_catalog(&id, database, generation, cx);
                    }
                    return;
                }
                match result {
                    Ok(catalog) => {
                        // Tabs restored before this catalog was read wear
                        // whatever kind was stored.
                        for tab in &mut profile.session.objects {
                            if tab.database.as_deref() == Some(database.as_str())
                                && let Some(ObjectKind::Relation(kind)) = &mut tab.kind
                                && let Some(actual) =
                                    relation_kind(&catalog, &tab.schema, &tab.name)
                            {
                                *kind = actual;
                            }
                        }
                        profile.database_catalogs.insert(
                            database.clone(),
                            CatalogState::Loaded(catalog, Routines::Loading),
                        );
                        profile
                            .database_catalogs_shown
                            .insert(database.clone(), asked);
                        // As a reload of the connection's own does, and the
                        // open bars are handed the new cache.
                        profile.session.completion_columns.forget(&database);
                        workspace.install_completions(&id, cx);
                        workspace.rebuild_connections(cx);
                        workspace.load_database_routines(&id, &database, generation, cx);
                        workspace.load_database_sizes(&id, &database, generation, cx);
                    }
                    Err(error) => {
                        // Nothing sent on a lost session can succeed: the
                        // next expand opens another.
                        if lost {
                            profile.lose_session(&database, &session);
                        }
                        profile
                            .database_catalogs
                            .insert(database, CatalogState::Failed(error.message));
                        workspace.publish_confirmed_mode(&id, generation, cx);
                        workspace.rebuild_connections(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The open session for `database` of the profile `id`, if the profile
    /// is still on `generation`. What is read over it lands only while it is
    /// still the one registered (`Profile::is_registered`).
    fn session_for(&mut self, id: &str, database: &str, generation: u64) -> Option<Arc<Bound>> {
        let profile = self.issued_to(id, generation)?;
        match profile.bound.get(database)? {
            BoundSession::Open(session) => Some(session.clone()),
            BoundSession::Opening => None,
        }
    }

    fn load_database_routines(
        &mut self,
        id: &str,
        database: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session_for(id, database, generation) else {
            return;
        };
        // The profile's depth, as `load_routines` reads it: a skipped read
        // lands `Skipped` so nothing waits on `Loading`.
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        if profile.behaviour.depth < Depth::Routines {
            if let Some(CatalogState::Loaded(_, routines)) =
                profile.database_catalogs.get_mut(database)
            {
                *routines = Routines::Skipped;
            }
            self.rebuild_connections(cx);
            cx.notify();
            return;
        }
        // The active schema is kept in the connection's own database only.
        let shown = profile.shown().in_another_database(database);
        #[cfg(test)]
        {
            self.routine_reads += 1;
        }
        let asked = shown.clone();
        let task = spawn_blocking(cx.background_executor(), {
            let session = session.clone();
            move || session.metadata(|connection| connection.routines(&shown))
        });
        let (id, database) = (id.to_string(), database.to_string());
        cx.spawn(async move |workspace, cx| {
            let result = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                // Under a filter saved over since, a schema it hides would
                // come back through the merge; the catalog read again under
                // the new one reads its routines too.
                let Some(profile) = workspace
                    .issued_to(&id, generation)
                    .filter(|profile| profile.is_registered(&database, &session))
                    .filter(|profile| profile.shown().in_another_database(&database) == asked)
                else {
                    return;
                };
                // Only onto a catalog that loaded, as the profile's own.
                let Some(CatalogState::Loaded(catalog, routines)) =
                    profile.database_catalogs.get_mut(&database)
                else {
                    return;
                };
                match result {
                    Ok(loaded) => {
                        catalog.merge(loaded);
                        *routines = Routines::Loaded;
                    }
                    Err(error) => {
                        *routines = Routines::Failed;
                        profile.session.metadata_error(error.message);
                    }
                }
                workspace.rebuild_connections(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Show sizes was turned on: read the sizes that were skipped, for every
    /// connected profile whose catalog is in and every other database already
    /// loaded over a session of its own.
    pub(super) fn read_sizes_again(&mut self, cx: &mut Context<Self>) {
        let reads: Vec<(String, u64, Vec<String>)> = self
            .profiles
            .iter()
            .filter(|profile| {
                matches!(profile.state, ProfileState::Connected(_))
                    && matches!(profile.catalog, CatalogState::Loaded(..))
            })
            .map(|profile| {
                let loaded = profile
                    .database_catalogs
                    .iter()
                    .filter(|(name, catalog)| {
                        matches!(catalog, CatalogState::Loaded(..))
                            && matches!(profile.bound.get(*name), Some(BoundSession::Open(_)))
                    })
                    .map(|(name, _)| name.clone())
                    .collect();
                (profile.id.clone(), profile.generation, loaded)
            })
            .collect();
        for (id, generation, databases) in reads {
            self.load_sizes(&id, generation, cx);
            for database in databases {
                self.load_database_sizes(&id, &database, generation, cx);
            }
        }
    }

    /// Dropped without a word when it fails, as the profile's own are.
    fn load_database_sizes(
        &mut self,
        id: &str,
        database: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.show_sizes {
            return;
        }
        // Sizes load only when the profile's depth allows them too.
        if self
            .issued_to(id, generation)
            .is_none_or(|profile| profile.behaviour.depth < Depth::Sizes)
        {
            return;
        }
        let Some(session) = self.session_for(id, database, generation) else {
            return;
        };
        // The active schema is kept in the connection's own database only.
        let Some(shown) = self
            .issued_to(id, generation)
            .map(|profile| profile.shown().in_another_database(database))
        else {
            return;
        };
        #[cfg(test)]
        {
            self.size_reads += 1;
        }
        let task = spawn_blocking(cx.background_executor(), {
            let session = session.clone();
            move || session.metadata(|connection| connection.sizes(&shown))
        });
        let (id, database) = (id.to_string(), database.to_string());
        cx.spawn(async move |workspace, cx| {
            let Ok(sizes) = task.await else {
                return;
            };
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace
                    .issued_to(&id, generation)
                    .filter(|profile| profile.is_registered(&database, &session))
                else {
                    return;
                };
                let Some(CatalogState::Loaded(catalog, _)) =
                    profile.database_catalogs.get_mut(&database)
                else {
                    return;
                };
                catalog.set_sizes(&sizes);
                workspace.rebuild_connections(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Bring everything read from the catalog up to the one just put in place.
    /// `keep` holds on to what the user folded and selected in the sidebar.
    fn catalog_replaced(
        &mut self,
        id: &str,
        generation: u64,
        keep: bool,
        cache: Option<CatalogCache>,
        reader: Option<&Connection>,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        // Relations restore before the catalog arrives, wearing whatever kind
        // was on disk -- a default, for a profile an older build wrote. This is
        // the first moment there is anything to correct it from.
        // Only the tabs of this catalog's own database: another database's
        // are corrected when its catalog lands.
        if let CatalogState::Loaded(catalog, _) = &profile.catalog {
            for tab in &mut profile.session.objects {
                if tab.database.is_none()
                    && let Some(ObjectKind::Relation(kind)) = &mut tab.kind
                    && let Some(actual) = relation_kind(catalog, &tab.schema, &tab.name)
                {
                    *kind = actual;
                }
            }
        }
        // The relations are new, so what was known about any one's columns
        // describes a schema that may no longer exist. Here and not in
        // `install_completions`, which the routines and every new buffer also
        // reach without the relations having changed. A new cache and not a
        // cleared one, so a fetch still out writes into the one left behind:
        // a refresh keeps the generation that would otherwise turn it away.
        profile.session.completion_columns = completion::ColumnCaches::default();
        self.install_catalog(id, cache, cx);
        self.rebuild_explorer(id, keep, cx);
        self.catalog_landed(id, cx);
        self.read_open_schemas(id, reader, cx);
    }

    /// Fill the routines in behind the relations already on screen.
    ///
    /// A second request rather than a slower first one: the two are separate
    /// queries on every engine, and where the routines are the slow half the
    /// explorer would otherwise sit empty until they arrived.
    ///
    /// A failure here leaves the relations alone and is said once in the status
    /// bar. Replacing a working explorer with an error because the functions
    /// could not be listed would cost more than it reports.
    pub(crate) fn load_routines(
        &mut self,
        id: &str,
        generation: u64,
        connection: Connection,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        if profile.behaviour.depth < Depth::Routines {
            self.skip_routines(id, generation, cx);
            return;
        }
        let shown = profile.shown();
        #[cfg(test)]
        {
            self.routine_reads += 1;
        }
        let routines_task = spawn_blocking(cx.background_executor(), move || {
            connection.routines(&shown)
        });

        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let result = routines_task.await;
            workspace
                .update(cx, |workspace, cx| {
                    let Some(profile) = workspace.issued_to(&id, generation) else {
                        return;
                    };
                    // Only onto a catalog that loaded. One that failed, or
                    // that a reconnect has already replaced, is not this half's
                    // to complete.
                    let CatalogState::Loaded(catalog, routines) = &mut profile.catalog else {
                        return;
                    };
                    match result {
                        Ok(loaded) => {
                            catalog.merge(loaded);
                            *routines = Routines::Loaded;
                        }
                        // On this profile, not through `note`: that writes to
                        // whichever one is active, and the user may have moved on.
                        Err(error) => {
                            *routines = Routines::Failed;
                            profile.session.metadata_error(error.message);
                        }
                    }
                    workspace.install_completions(&id, cx);
                    workspace.refresh_explorer(&id, cx);
                    workspace.catalog_landed(&id, cx);
                    workspace.reread_if_saved(&id, cx);
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    /// The profile's depth chose not to read the routines: land them as
    /// `Skipped` and run what their landing runs, so nothing waits on
    /// `Routines::Loading` (a restored routine tab stays pending, as it does
    /// for a read that failed).
    fn skip_routines(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        // Only onto a catalog that loaded, as a read's landing is.
        let CatalogState::Loaded(_, routines) = &mut profile.catalog else {
            return;
        };
        *routines = Routines::Skipped;
        self.install_completions(id, cx);
        self.refresh_explorer(id, cx);
        self.catalog_landed(id, cx);
        self.reread_if_saved(id, cx);
        cx.notify();
    }

    /// Fill table sizes in behind the relations, alongside the routines and in
    /// whichever order the two land.
    ///
    /// A failure is dropped without a word: a size is a nicety, and one a role
    /// may simply lack the privilege for, so a notice would repeat on every
    /// connect about something the user never asked for.
    ///
    /// With Show sizes off nothing is asked: a role whose statistics read takes
    /// locks or opens every table is never sent it. Nor is it below the
    /// profile's `Sizes` depth: sizes load only when both allow it.
    ///
    /// A catalog that left schemas unread asks for the sizes of those it read
    /// alone, so a sizes read never opens every table on such a server.
    fn load_sizes(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        let only = self
            .issued_to(id, generation)
            .and_then(|profile| match &profile.catalog {
                CatalogState::Loaded(catalog, _) if !catalog.unread.is_empty() => {
                    Some(catalog.read_schemas())
                }
                _ => None,
            });
        self.load_sizes_of(id, generation, only, cx);
    }

    /// [`Self::load_sizes`] of the schemas `only` names, or of every one the
    /// filter shows.
    fn load_sizes_of(
        &mut self,
        id: &str,
        generation: u64,
        only: Option<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.show_sizes {
            return;
        }
        let Some((connection, shown)) = self
            .issued_to(id, generation)
            .filter(|profile| profile.behaviour.depth == Depth::Sizes)
            .and_then(|profile| Some((profile.connection()?, profile.shown())))
        else {
            return;
        };
        #[cfg(test)]
        {
            self.size_reads += 1;
        }
        let sizes_task = spawn_blocking(cx.background_executor(), move || match only {
            Some(schemas) => connection.sizes_of(&schemas),
            None => connection.sizes(&shown),
        });

        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let Ok(sizes) = sizes_task.await else {
                return;
            };
            workspace
                .update(cx, |workspace, cx| {
                    let Some(profile) = workspace.issued_to(&id, generation) else {
                        return;
                    };
                    let CatalogState::Loaded(catalog, _) = &mut profile.catalog else {
                        return;
                    };
                    catalog.set_sizes(&sizes);
                    workspace.rebuild_explorer(&id, true, cx);
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    /// Read the relations of `schema`, which the profile's own catalog lists
    /// unread ([`crate::db::Catalog::unread`]), now that its row was opened;
    /// then its sizes, behind them as at connect. Nothing for a schema that is
    /// read or being read. A failure is said in the schema's row, and opening
    /// the row again reads it again.
    pub(crate) fn read_schema(&mut self, id: &str, schema: &str, cx: &mut Context<Self>) {
        self.read_schema_using(id, schema, None, cx);
    }

    fn read_schema_using(
        &mut self,
        id: &str,
        schema: &str,
        reader: Option<&Connection>,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.iter_mut().find(|found| found.id == id) else {
            return;
        };
        let generation = profile.generation;
        if profile.schema_reads.get(schema) == Some(&generation) {
            return;
        }
        let Some(connection) = reader.cloned().or_else(|| profile.connection()) else {
            return;
        };
        let CatalogState::Loaded(catalog, _) = &mut profile.catalog else {
            return;
        };
        let Some(state) = catalog.unread.get_mut(schema) else {
            return;
        };
        // What a failed read said gives way to `Loading…` while it reads again.
        *state = None;
        profile.schema_reads.insert(schema.to_string(), generation);
        let shown = profile.shown();
        #[cfg(test)]
        self.relation_reads.push(schema.to_string());
        let task = spawn_blocking(cx.background_executor(), {
            let schema = schema.to_string();
            move || connection.schema_relations(&schema, &shown)
        });
        self.rebuild_explorer(id, true, cx);
        let (id, schema) = (id.to_string(), schema.to_string());
        cx.spawn(async move |workspace, cx| {
            let result = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                profile.schema_reads.remove(&schema);
                let CatalogState::Loaded(catalog, _) = &mut profile.catalog else {
                    return;
                };
                // A refresh since has read it, or listed it no more.
                let Some(state) = catalog.unread.get_mut(&schema) else {
                    return;
                };
                let read = match result {
                    Ok(read) => {
                        catalog.read_relations(&schema, read);
                        true
                    }
                    Err(error) => {
                        *state = Some(error.message);
                        false
                    }
                };
                workspace.install_completions(&id, cx);
                workspace.rebuild_explorer(&id, true, cx);
                workspace.catalog_landed(&id, cx);
                if read {
                    workspace.load_sizes_of(&id, generation, Some(vec![schema]), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Read every unread schema of `id`'s catalog whose row is open: one the
    /// user left open in either tree comes back open, and no `Expanded` is
    /// heard for a row that was built open.
    /// On startup use the same reader for these restored rows as for the
    /// initial catalog, even if they were left unread until expansion.
    fn read_open_schemas(&mut self, id: &str, reader: Option<&Connection>, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.iter().find(|found| found.id == id) else {
            return;
        };
        let CatalogState::Loaded(catalog, _) = &profile.catalog else {
            return;
        };
        let open: Vec<String> = catalog
            .unread
            .keys()
            .filter(|schema| {
                let row = explorer::schema_row(schema);
                profile.folds.get(&row) == Some(&true)
                    || profile
                        .open_rows
                        .contains(&crate::sidebar::scoped_row(id, None, &row))
            })
            .cloned()
            .collect();
        for schema in open {
            self.read_schema_using(id, &schema, reader, cx);
        }
    }

    /// Point this profile's editor at what its catalog now holds.
    ///
    /// The provider is replaced whole rather than kept and mutated: a catalog
    /// arrives as one value and is never patched, so a snapshot behind an `Rc`
    /// needs no interior mutability and cannot be half-updated. Anything but a
    /// loaded catalog leaves the editor with no provider at all, which is the
    /// difference between offering nothing and offering the last database's
    /// tables to a buffer written against this one.
    /// Fetch one relation's columns for the completion cache.
    ///
    /// Reuses `Connection::structure`, which the Structure tab already runs, so
    /// completion adds no SQL of its own to any engine. It asks for more than
    /// it needs -- indexes and constraints come back too -- and that is the
    /// trade: one extra pair of catalog queries per relation the session
    /// actually writes about, against three more engine-specific statements to
    /// maintain and keep in step with hard rule 4.
    ///
    /// False when there is no connection to ask, and nothing was asked.
    pub(crate) fn load_completion_columns(
        &mut self,
        schema: String,
        relation: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        // An object tab's filter bars complete from its own relation, which is
        // on the session of its database. A query tab's buffer completes from
        // the profile's own catalog, whichever session it runs on, so the
        // columns come from the same place the names do.
        let binding = match profile.session.active {
            active @ Tab::Object(_) => profile.binding_of(active),
            Tab::Query(_) => None,
        };
        let database = binding.as_ref().map(|binding| binding.database.as_str());
        let columns = profile.session.completion_columns.of(database);
        let routed = profile.route(binding);
        if !routed.is_available() {
            return false;
        }
        let id = profile.id.clone();
        let generation = profile.generation;

        // Who points back is a second query, asked only while the joins it
        // feeds are being suggested. A failure costs those suggestions and not
        // the columns.
        let references = self.settings.alias_completions;
        let task = self.run_routed(
            &id,
            generation,
            routed,
            {
                let (schema, relation) = (schema.clone(), relation.clone());
                move |connection| {
                    let mut structure = connection.structure(&schema, &relation)?;
                    if references {
                        structure.referenced_by = connection
                            .references(&schema, &relation)
                            .unwrap_or_default();
                    }
                    Ok::<_, DbError>(structure)
                }
            },
            cx,
        );
        cx.spawn(async move |workspace, cx| {
            let result = task.await;
            workspace
                .update(cx, |workspace, cx| {
                    // A reconnect clears the cache and starts a new generation,
                    // so a result from the old one describes a database this
                    // profile is no longer talking to.
                    if workspace.issued_to(&id, generation).is_none() {
                        return;
                    }
                    let key = (schema, relation);
                    let state = match result {
                        Ok(structure) => completion::ColumnState::Loaded((&structure).into()),
                        // The attempt count rides on the `Loading` the request
                        // wrote, so a relation that keeps failing runs out.
                        Err(_) => {
                            let attempts = match columns.borrow().get(&key) {
                                Some(completion::ColumnState::Loading(attempts)) => *attempts,
                                _ => 0,
                            };
                            completion::ColumnState::Failed(attempts.saturating_add(1))
                        }
                    };
                    columns.borrow_mut().insert(key, state);
                    cx.notify();
                })
                .ok();
        })
        .detach();
        true
    }

    pub(crate) fn install_completions(&mut self, id: &str, cx: &mut Context<Self>) {
        self.install_catalog(id, None, cx);
    }

    fn install_catalog(&mut self, id: &str, cache: Option<CatalogCache>, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return;
        };
        let engine = profile.config.engine();
        profile.session.completions = match &profile.catalog {
            CatalogState::Loaded(catalog, _) => {
                // The completion provider already needs an immutable copy.
                // Share it so a large catalog isn't copied twice on a frame.
                let catalog = Arc::new(catalog.clone());
                if let Some(cache) = cache {
                    let catalog = catalog.clone();
                    profile.catalog_write = Arc::default();
                    let current = Arc::downgrade(&profile.catalog_write);
                    let owner = board_data::Owner::new(id, &profile.config);
                    spawn_blocking(cx.background_executor(), move || {
                        cache.write(&catalog, &current, || owner.lock().ok())
                    })
                    .detach();
                }
                Some(Rc::new(SchemaCompletions::new(
                    engine,
                    catalog,
                    profile.session.completion_columns.of(None),
                    self.settings.qualify_completions,
                    self.settings.alias_completions,
                    cx.weak_entity(),
                )))
            }
            _ => None,
        };
        let session = &profile.session;
        let provider = session
            .completions
            .clone()
            .map(|provider| provider as Rc<dyn CompletionProvider>);

        // Ctrl-click on a relation's name answers from the same catalog, so
        // it comes and goes with completion.
        let links = provider.as_ref().map(|_| {
            let links = completion::RelationLinks::new(id.to_string(), cx.weak_entity());
            Rc::new(links) as Rc<dyn gpui_component::input::DefinitionProvider>
        });

        // Every buffer, not just the one in front: a tab switch must not be a
        // moment where completion quietly stops working.
        for tab in &session.queries {
            let show = provider
                .as_ref()
                .map(|_| completion::show_relation(id.to_string(), tab.id, cx.weak_entity()));
            tab.editor.update(cx, |editor, _| {
                let lsp = editor.lsp_mut();
                lsp.completion_provider = provider.clone();
                lsp.definition_provider = links.clone();
                lsp.show_document = show;
            });
        }
        // And every raw filter bar, which completes from the same catalog.
        for tab in &session.objects {
            let ObjectBody::Relation { filters, .. } = &tab.body else {
                continue;
            };
            let completions =
                session.filter_completions(engine, tab.database.as_deref(), &tab.schema, &tab.name);
            for row in filters.iter().filter(|row| row.raw) {
                row.value.update(cx, |editor, _| {
                    editor.lsp_mut().completion_provider = completions.clone();
                });
            }
        }
    }

    pub(crate) fn collapse_all_schemas(
        &mut self,
        _: &CollapseAllSchemas,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fold_all_schemas(false, window, cx);
    }

    pub(crate) fn expand_all_schemas(
        &mut self,
        _: &ExpandAllSchemas,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fold_all_schemas(true, window, cx);
    }

    /// Every schema of the connection in front opened or closed and kept so;
    /// Pinned, the folders and Queries stay as they are.
    fn fold_all_schemas(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profile_mut() else {
            return;
        };
        let CatalogState::Loaded(catalog, _) = &profile.catalog else {
            return;
        };
        let schemas = catalog.schemas.iter().map(|schema| schema.name.as_str());
        profile
            .folds
            .extend(schemas.map(|name| (explorer::schema_row(name), open)));
        // A filter opens every row it keeps, so under one nothing would close.
        // Opening needs no such clearing, and the user's filter stays.
        let filter = profile.session.explorer_filter.clone();
        if !open && !filter.read(cx).value().is_empty() {
            filter.update(cx, |input, cx| input.set_value("", window, cx));
        }
        let id = profile.id.clone();
        self.remember_profiles(cx);
        self.rebuild_explorer(&id, true, cx);
        cx.notify();
    }

    pub(crate) fn refresh_explorer(&mut self, id: &str, cx: &mut Context<Self>) {
        self.rebuild_explorer(id, false, cx);
    }

    /// The sidebar again after only the saved queries changed. The catalog's
    /// rows are the same rows under the same ids, so what the user folded,
    /// opened and selected among them is put back rather than reset.
    pub(crate) fn refresh_query_library(&mut self, id: &str, cx: &mut Context<Self>) {
        self.rebuild_explorer(id, true, cx);
    }

    /// A top-level row of the sidebar the user opened or closed, kept for the
    /// next launch. Not under a filter, which opens every row it keeps
    /// whatever the user left them as.
    // ponytail: only top-level rows are kept, so a category or partitioned
    // table folded inside a schema opens again on the next launch. Their ids
    // are name-based too; keeping them means dropping the root check here and
    // applying nested ids where `root_folds` applies these.
    pub(crate) fn remember_fold(
        &mut self,
        id: &str,
        tree: &Entity<TreeState>,
        event: &TreeEvent,
        cx: &mut Context<Self>,
    ) {
        let (row, open) = match event {
            TreeEvent::Expanded(row) => (row, true),
            TreeEvent::Collapsed(row) => (row, false),
        };
        let state = tree.read(cx);
        let root = state
            .index_of(row)
            .and_then(|ix| state.entry(ix))
            .is_some_and(|entry| entry.is_root());
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return;
        };
        if !root
            || !profile
                .session
                .explorer_filter
                .read(cx)
                .value()
                .trim()
                .is_empty()
        {
            return;
        }
        if profile.folds.insert(row.to_string(), open) != Some(open) {
            self.remember_profiles(cx);
        }
    }

    pub(super) fn refresh_explorer_labels(&mut self, cx: &mut Context<Self>) {
        // Each profile contributes to the combined tree. Rebuild it once.
        for index in 0..self.profiles.len() {
            let id = self.profiles[index].id.clone();
            self.rebuild_profile_tree(&id, true, None, cx);
        }
        self.rebuild_connections(cx);
    }

    fn rebuild_explorer(&mut self, id: &str, keep: bool, cx: &mut Context<Self>) {
        self.rebuild_explorer_opening(id, keep, None, cx);
    }

    /// `rebuild_explorer`, with the row `opening` open whatever was kept,
    /// even under a filter, which otherwise keeps how each row was left.
    fn rebuild_explorer_opening(
        &mut self,
        id: &str,
        keep: bool,
        opening: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // Once the window is live, catalog and query changes must reach
        // both trees together.
        if self.rebuild_profile_tree(id, keep, opening, cx) {
            self.rebuild_connections(cx);
        }
    }

    fn rebuild_profile_tree(
        &mut self,
        id: &str,
        keep: bool,
        opening: Option<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return false;
        };
        let filter = profile.session.explorer_filter.read(cx).value();
        let explorer = explorer_content(profile, &filter, self.settings.files_order);
        let front = profile.front_row();
        let tree = profile.session.explorer_tree.clone();
        let (mut folds, selected) = match keep {
            true => {
                let state = tree.read(cx);
                let selected = state.selected_item().map(|item| item.id.clone());
                (explorer::folds(explorer::roots(state)), selected)
            }
            false => (HashMap::new(), None),
        };
        // Over what was kept: every fold of a top-level row made without a
        // filter is in `profile.folds` already, and a change made to them
        // there, Collapse All Schemas's, has to show. A filter opens every row
        // it keeps, so that what matched shows.
        if filter.trim().is_empty() {
            folds.extend(explorer::root_folds(
                &explorer.items,
                &profile.folds,
                profile.explorer_opens_on().as_deref(),
            ));
        }
        folds.extend(opening.map(|row| (row, true)));
        let items = explorer::with_folds(explorer.items, &folds);

        let shortcuts = Arc::new(explorer.shortcuts);
        if let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) {
            profile.session.explorer_leaves = Arc::new(explorer.leaves);
            profile.session.explorer_highlights = Arc::new(explorer.highlights);
            profile.session.explorer_shortcuts = shortcuts.clone();
            profile.session.explorer_category_sizes = Arc::new(explorer.category_sizes);
        }
        tree.update(cx, |tree, cx| {
            tree.set_items(items, cx);
            // A row the user moved to stays over the tab in front: a rebuild
            // landing in the background must not send Enter elsewhere.
            let row = selected
                .and_then(|selected| tree.index_of(&selected))
                .or_else(|| super::tabs::front_index(tree, front.as_deref(), &shortcuts));
            tree.set_selected_index(row, cx);
        });
        true
    }

    pub(crate) fn activate(&mut self, index: usize, cx: &mut Context<Self>) {
        self.activate_connection(index, true, cx);
    }

    /// Opening a SQL draft must not resume a parked batch or run a restored tab.
    pub(super) fn focus_for_draft(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let Some(index) = self.profiles.iter().position(|profile| profile.id == id) else {
            return false;
        };
        // Manually edited profiles can share an ID. A menu identifies
        // its target by ID alone, so it cannot disambiguate those entries.
        if self.profiles[index + 1..]
            .iter()
            .any(|profile| profile.id == id)
        {
            self.note(
                crate::i18n::t("profiles.multiple_connections_share_this_id_give_each").into(),
                cx,
            );
            return false;
        }
        if self.profiles[index].connection().is_none() {
            self.note(
                crate::i18n::t("profiles.connect_before_opening_a_draft").into(),
                cx,
            );
            return false;
        }
        if self.active != Some(index) {
            self.activate_connection(index, false, cx);
        }
        self.active == Some(index)
    }

    pub(super) fn activate_connection(
        &mut self,
        index: usize,
        explicit: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if index >= self.profiles.len() {
            return false;
        }
        if self.active != Some(index) && self.split.is_some() {
            if self.pane_switch_blocked(cx) {
                return false;
            }
            self.show_connection(index);
        }
        let owner = self
            .profile()
            .filter(|_| self.board().is_some())
            .map(|profile| board_data::Owner::new(&profile.id, &profile.config));
        self.activate_profile(index, explicit, owner.as_ref(), cx);
        // An implicit switch must finish its guarded save before a new
        // query tab can replace the outgoing dashboard in the foreground.
        let saved = explicit || self.remember_after_switch(owner.as_ref(), cx);
        if self.split.is_some() {
            self.select_front_row(cx);
        }
        saved
    }

    // A board can outlive its saved connection. Recheck it under the
    // profile lock before a switch writes the whole list back.
    pub(super) fn remember_after_switch(
        &mut self,
        owner: Option<&board_data::Owner>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Err(error) = self.remember_profiles_after(
            |workspace, _| {
                if let Some(owner) = owner {
                    owner.check_saved()?;
                }
                // Picking a connection can also bring its stale board
                // back to the front without going through switch_view.
                if workspace.board().is_some()
                    && let Some(profile) = workspace.profile()
                    && owner.is_none_or(|old| old.id != profile.id)
                {
                    board_data::Owner::new(&profile.id, &profile.config).check_saved()?;
                }
                Ok(())
            },
            cx,
        ) {
            self.note(error, cx);
            return false;
        }
        true
    }

    /// Merely focusing another surface must never send a parked batch.
    pub(super) fn activate_profile(
        &mut self,
        index: usize,
        explicit: bool,
        owner: Option<&board_data::Owner>,
        cx: &mut Context<Self>,
    ) {
        if index >= self.profiles.len() {
            return;
        }
        let persisted = owner
            .map(board_data::Owner::lock)
            .transpose()
            .and_then(|_held| self.persist_buffer(cx));
        if let Err(message) = persisted {
            self.note(message, cx);
        }
        if self.active != Some(index) {
            self.dashboard = None;
        }
        self.active = Some(index);
        self.crumb_picker = None;
        self.form = None;
        // A pane switch saves once in switch_view, after restoring the
        // new tab and checking the outgoing board (even if just closed).
        if explicit {
            self.remember_after_switch(owner, cx);
        }
        // The connection in front decides the sidebar, the listing and the
        // group that starts open.
        self.rebuild_connections(cx);
        if let Some(profile) = self.profile_mut() {
            profile.session.editor_needs_focus = true;
            // The warning is stored on the profile that asked for the export,
            // possibly while another was in front, and this is the first time
            // the user can see it: clearing it would drop the export unasked.
            let warning = profile.session.pending_extension.take();
            profile.session.clear_prompts();
            profile.session.pending_extension = warning;
        }
        self.connect_active(cx);
        if explicit {
            self.resume_parked(cx);
        }
        // A connect that landed while this profile was behind another one ran
        // nothing on its tab in front, which may still be a restored snapshot
        // waiting for its first run.
        if explicit
            && let Some(Tab::Object(object)) = self.profile().map(|profile| profile.session.active)
        {
            self.load_relation(object, cx);
        }
        cx.notify();
    }

    pub(crate) fn cycle_profile(&mut self, step: isize, cx: &mut Context<Self>) {
        let members = self.current_group_members();
        if members.len() < 2 || self.form.is_some() {
            return;
        }
        let position = members
            .iter()
            .position(|index| Some(*index) == self.active)
            .unwrap_or(0) as isize;
        let next = (position + step).rem_euclid(members.len() as isize) as usize;
        self.activate(members[next], cx);
    }

    pub(crate) fn next_profile(&mut self, _: &NextProfile, _: &mut Window, cx: &mut Context<Self>) {
        self.cycle_profile(1, cx);
    }

    pub(crate) fn previous_profile(
        &mut self,
        _: &PreviousProfile,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_profile(-1, cx);
    }

    // Removal is also the next save for a pending hide or kill switch.
    // Fold in deferred view state here: a later timer or quit would otherwise
    // write this window’s entire stale profile list over the surviving owners.
    fn save_removal(&mut self, saved: &mut store::ProfileList, cx: &App) -> Result<(), String> {
        if self.profiles_unsaved
            || self.agent.access_choice.is_some()
            || self.agent.ai_features_choice.is_some()
            || !self.agent.policy_choices.is_empty()
            || !self.agent.visibility_choices.is_empty()
            || !self.agent.mode_choices.is_empty()
            || self.csv_export_choice.is_some()
        {
            self.merge_pending_choices(saved, cx);
        }
        store::save_profiles(saved)?;
        self.profile_choices_saved();
        self.profiles_unsaved = false;
        Ok(())
    }

    fn merge_pending_choices(&self, saved: &mut store::ProfileList, cx: &App) {
        let settings = saved.settings.get_or_insert_default();
        if let Some(access) = self.agent.access_choice {
            settings.agent_access = Some(access);
        }
        if let Some(enabled) = self.agent.ai_features_choice {
            settings.ai_features = enabled.then_some(true);
        }
        if !self.agent.policy_choices.is_empty() {
            settings.agent_policy = self.settings.agent_policy.to_stored();
        }
        if let Some(csv) = &self.csv_export_choice {
            settings.csv_export = stored_csv_export(csv);
        }
        if self.profiles_unsaved {
            settings.theme = Some(
                self.theme_before_preview
                    .unwrap_or(*theme(cx))
                    .name
                    .to_string(),
            );
        }
        let mut owners = HashMap::<String, usize>::new();
        for id in saved
            .profiles
            .iter()
            .map(|p| &p.id)
            .chain(saved.unavailable.iter().map(|p| &p.id))
        {
            *owners.entry(id.clone()).or_default() += 1;
        }
        for stored in &mut saved.profiles {
            if owners[&stored.id] != 1 {
                continue;
            }
            let Some(profile) = self.sole_profile(&stored.id) else {
                continue;
            };
            if stored_target(stored, &self.plugins)
                .is_none_or(|target| profile.config.retargets(&target))
            {
                continue;
            }
            if self.agent.visibility_choices.contains(&stored.id) {
                stored.agent_visible =
                    profile.agent_visible && !profile.config.session_only_visibility();
                stored.file_grants.clone_from(&profile.file_grants);
            }
            if self.agent.mode_choices.contains(&stored.id) {
                stored.mode = Some(profile.effective_mode().slug().into());
            }
            if !self.profiles_unsaved || stored.name != profile.name {
                continue;
            }
            let local = profile.stored(cx);
            stored.open_rows = local.open_rows;
            stored.selected_rows = local.selected_rows;
            stored.folds = local.folds;
            stored.recent_files = local.recent_files;
            stored.recent_added = local.recent_added;
            for tab in &mut stored.open_queries {
                if let Some(current) = local
                    .open_queries
                    .iter()
                    .find(|t| t.id == tab.id && t.path == tab.path)
                {
                    tab.saved_hash.clone_from(&current.saved_hash);
                    tab.data_file_hint.clone_from(&current.data_file_hint);
                    tab.data_file_stamp.clone_from(&current.data_file_stamp);
                    tab.kept_mine = current.kept_mine;
                    tab.asking = current.asking;
                }
            }
            for object in stored.open_objects.iter_mut().filter(|o| o.diagram) {
                if let Some(current) = local.open_objects.iter().find(|o| {
                    o.diagram && o.schema == object.schema && o.database == object.database
                }) {
                    object.diagram_view.clone_from(&current.diagram_view);
                }
            }
        }
    }

    // Work from the file under the lock: a window can outlive the owner
    // it shows, and a new connection can already be using the same id.
    // Hold the lock while deleting local files and queuing keychain cleanup.
    fn commit_removal(
        &mut self,
        id: &str,
        name: &str,
        removal: Removal,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let unreadable = || {
            crate::i18n::tf(
                "profiles.cannot_remove_while_profiles_toml_is_unreadable",
                &[("name", &name)],
            )
        };
        if self.store_unreadable {
            return Err(unreadable());
        }
        let _held = store::lock_profiles()?;
        self.adopt_saved_visibility(cx);
        let mut saved = store::peek_profiles(&self.plugins).ok_or_else(unreadable)?;
        let owners = saved.profiles.iter().filter(|p| p.id == id).count()
            + saved.unavailable.iter().filter(|p| p.id == id).count();
        let local = self.profiles.iter().filter(|p| p.id == id).count()
            + self.unavailable.iter().filter(|p| p.id == id).count();
        let forget = |projects: &mut Vec<store::StoredProject>| {
            for project in projects {
                project.connections.retain(|member| member != id);
            }
        };
        if owners == 0 {
            // A first save that failed, or already removed elsewhere. There
            // is no saved owner to authorize deleting anything for this id.
            self.save_removal(&mut saved, cx)?;
            if local == 1 {
                forget(&mut self.projects);
            }
            return Ok(removal_note(name, 0, None));
        }
        let changed = || {
            crate::i18n::tf(
                "profiles.cannot_remove_the_saved_connection_changed_reopen",
                &[("name", &name)],
            )
        };
        if owners != local {
            return Err(changed());
        }
        // Restore can hold a decoded profile back as unavailable, which
        // shifts the indexes of every supported profile after it. Only a
        // repeated id needs its original slot to distinguish the owners.
        let saved_profile = saved.profiles.iter().position(|p| p.id == id);
        let imported_key = match removal {
            Removal::Profile(index) => {
                let profile = &self.profiles[index];
                let at = if owners == 1 {
                    saved_profile.ok_or_else(changed)?
                } else {
                    index
                };
                let stored = saved.profiles.get(at).ok_or_else(changed)?;
                if stored.id != id
                    || stored.name != name
                    || stored_target(stored, &self.plugins)
                        .is_none_or(|target| profile.config.retargets(&target))
                {
                    return Err(changed());
                }
                if self.active == Some(index) && owners == 1 {
                    self.persist_buffer(cx)?;
                }
                let removed = saved.profiles.remove(at);
                if saved.active.as_deref() == Some(id) {
                    saved.active = active_after_removal(Some(at), at, saved.profiles.len())
                        .map(|at| saved.profiles[at].id.clone());
                }
                removed.ssh.and_then(|ssh| ssh.identity_file)
            }
            Removal::Unavailable(index) => {
                let profile = &self.unavailable[index];
                let at = if owners == 1 {
                    saved.unavailable.iter().position(|p| p.id == id)
                } else {
                    Some(index)
                };
                if let Some(at) = at {
                    if !saved
                        .unavailable
                        .get(at)
                        .is_some_and(|p| profile.same_entry(p))
                    {
                        return Err(changed());
                    }
                    saved.unavailable.remove(at);
                } else {
                    let at = saved_profile.ok_or_else(changed)?;
                    let held = store::UnavailableProfile::held_back(
                        &saved.profiles[at],
                        std::iter::empty(),
                    )?;
                    if !profile.same_entry(&held) {
                        return Err(changed());
                    }
                    saved.profiles.remove(at);
                }
                if owners == 1 && saved.active.as_deref() == Some(id) {
                    saved.active = None;
                }
                None
            }
        };
        if owners == 1 {
            forget(&mut saved.projects);
        }
        self.save_removal(&mut saved, cx)?;
        if let Removal::Profile(index) = removal {
            self.profiles[index].catalog_write = Arc::default();
        }
        if owners > 1 {
            return Ok(removal_note(name, 0, None));
        }
        forget(&mut self.projects);
        let queries = store::saved_queries(id).len();
        store::delete_secrets(id);
        let removed_queries = store::delete_queries(id);
        let _ = store::delete_grids(id);
        let _ = store::delete_diagrams(id);
        if let Some(key) = imported_key
            && let Ok(directory) = store::ssh_key_directory()
            && is_unshared_imported_key(
                &key,
                &directory,
                saved
                    .profiles
                    .iter()
                    .filter_map(|p| p.ssh.as_ref()?.identity_file.as_deref())
                    .chain(
                        saved
                            .unavailable
                            .iter()
                            .filter_map(store::UnavailableProfile::identity_file),
                    )
                    .chain(
                        self.profiles
                            .iter()
                            .filter(|p| p.id != id)
                            .filter_map(|p| identity_file(&p.config)),
                    )
                    .chain(
                        self.unavailable
                            .iter()
                            .filter_map(store::UnavailableProfile::identity_file),
                    ),
            )
        {
            let _ = std::fs::remove_file(key);
        }
        Ok(removal_note(name, queries, removed_queries.err()))
    }

    /// Asked about first, in the palette's confirmation (`Mode::Confirm`).
    pub(crate) fn remove_profile(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.get(index) else {
            return;
        };
        if profile.session.native_job.is_some() {
            self.note(
                crate::i18n::tf(
                    "profiles.wait_for_the_backup_or_restore_on",
                    &[("profile_name", &profile.name)],
                ),
                cx,
            );
            return;
        }
        let id = profile.id.clone();
        let name = profile.name.clone();
        if self.hold_boards(boards::Exit::Remove(id.clone()), cx) {
            return;
        }
        let next = active_after_removal(self.active, index, self.profiles.len() - 1);
        let note = match self.commit_removal(&id, &name, Removal::Profile(index), cx) {
            Ok(note) => note,
            Err(message) => return self.note(message, cx),
        };
        let stopped = self.abandon_import(&id, cx);

        self.dashboard = None;
        let removed = self.profiles.remove(index);
        // Removal does not pass through `set_agent_visible`, so it sweeps here
        // too: a call waiting on this profile has nothing left to be about.
        self.reject_calls_for(&removed.id, cx);
        self.active = next;
        // The file already has a surviving selection. A deferred save
        // after closing split panes would write this window's stale list
        // over connections the locked removal just preserved.
        self.leave_connection(&id, window, cx);
        self.refresh_driver_setup();
        self.rebuild_connections(cx);
        if self.profile().is_none() {
            self.refocus_front();
        }
        self.connect_active(cx);
        self.note(
            match stopped {
                Some(stopped) => format!("{note} {stopped}"),
                None => note,
            },
            cx,
        );
    }

    /// Removes a profile this build cannot open, asked about first like
    /// [`Self::remove_profile`].
    pub(crate) fn remove_unavailable(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(profile) = self.unavailable.get(at) else {
            return;
        };
        let (id, name) = (profile.id.clone(), profile.name.clone());
        let note = match self.commit_removal(&id, &name, Removal::Unavailable(at), cx) {
            Ok(note) => note,
            Err(message) => return self.note(message, cx),
        };
        self.unavailable.remove(at);
        if self.profile().is_none() {
            self.refocus_front();
        }
        self.note(note, cx);
    }
}

/// An entry in the connection form's project list.
#[derive(Clone, PartialEq)]
enum ProjectChoice {
    /// An existing project, or `None` for No project.
    In(Option<String>),
    New,
}

fn catalog_cache(
    profile: &Profile,
    connection: &Connection,
    shown: &crate::db::Shown,
) -> Option<CatalogCache> {
    if !connection.reads_catalog_apart() || profile.session_changed || profile.in_transaction {
        return None;
    }
    CatalogCache::new(
        &profile.id,
        &profile.config,
        shown,
        &profile.connected_script,
    )
}

/// The connection a read of a database's metadata goes on: its session, or,
/// while a tab's transaction is open on that session, one apart, as
/// `refresh_schema` reads beside the profile's own. A failed read inside the
/// transaction fails it on Postgres.
fn metadata_reader(session: &Connection, in_transaction: bool) -> Result<Connection, DbError> {
    match in_transaction {
        true => session.apart(),
        false => Ok(session.clone()),
    }
}

/// Whether the profile's startup script, which is not blank, is refused under
/// `mode`: the same gate a connect applies, asked without opening anything.
pub(super) fn script_refused(profile: &Profile, mode: Mode) -> bool {
    startup_refused(profile, &profile.behaviour.startup_script, mode)
}

/// [`script_refused`] for `script`, such as the one the live connection ran
/// at its connect ([`Profile::connected_script`]).
pub(super) fn startup_refused(profile: &Profile, script: &str, mode: Mode) -> bool {
    !script.trim().is_empty()
        && sql::startup_statements(profile.config.engine(), mode, &profile.confirmed, script)
            .is_err()
}

/// Gates the profile's startup script under `mode` and runs it on `connection`,
/// which is handed back with the statements kept for every session the driver
/// opens beside it. A blank script returns it untouched. The same call at a
/// connect and in Test connection, so a pass there is a promise about the
/// connect. The messages never quote the script.
fn run_startup(
    connection: Connection,
    engine: Engine,
    mode: Mode,
    confirmed: &[Destructive],
    script: &str,
) -> Result<Connection, String> {
    let statements = sql::startup_statements(engine, mode, confirmed, script)?;
    if statements.is_empty() {
        return Ok(connection);
    }
    connection.with_startup(statements).map_err(|error| {
        crate::i18n::tf(
            "profiles.the_startup_script_failed",
            &[("error_message", &error.message)],
        )
    })
}

/// The connection a stored profile describes and any notice it opens with, or,
/// for one on a plugin it cannot open, why. No engine at all is a profile
/// written before dbdelve had a second one, and Postgres is what it was. A
/// profile this build cannot open is held back by `decode_profiles` as an
/// `UnavailableProfile`, so the rest is reached only by a file the mixed
/// reader fell back on: a built-in engine it cannot read is read as Postgres
/// and says so, rather than connecting somewhere the user did not ask for
/// without mentioning it; a plugin profile is held back here instead, because
/// read as Postgres it would be saved as one.
/// What a stored profile connects to, read as a restore reads it, or `None`
/// when a restore could not read it at all, or read its engine only as the
/// Postgres stand-in it opens with a notice: that stand-in is not what the
/// file names, so no grant is matched against it.
/// Tabs for the dashboards left open, each holding only its name. Its rows
/// can run to many megabytes, so none is read until its tab is shown.
fn reopen_boards(session: &mut Session, boards: Vec<store::StoredBoard>) {
    for board in boards {
        let id = session.next_object_id;
        session.next_object_id += 1;
        if board.active {
            session.active = Tab::Object(id);
        }
        session.objects.push(ObjectTab {
            id,
            database: None,
            schema: String::new(),
            name: String::new(),
            kind: None,
            export_format: Default::default(),
            body: ObjectBody::Board(Box::new(boards::Studio::reopening(board.name))),
        });
    }
}

pub(super) fn stored_target(
    stored: &store::StoredProfile,
    plugins: &[&'static Plugin],
) -> Option<ConnectionConfig> {
    // As `restore_profile` reads it: absent is `prefer`, unreadable fails closed.
    let sslmode = match stored.sslmode.as_deref() {
        None => SslMode::default(),
        Some(slug) => SslMode::parse(slug).unwrap_or(SslMode::VerifyFull),
    };
    match restored_config(stored, sslmode, plugins) {
        Ok((config, None)) => Some(config),
        Ok((_, Some(_))) | Err(_) => None,
    }
}

fn restored_config(
    stored: &store::StoredProfile,
    sslmode: SslMode,
    plugins: &[&'static Plugin],
) -> Result<(ConnectionConfig, Option<String>), String> {
    let transports = usize::from(stored.ssh.is_some())
        + usize::from(stored.ssm.is_some())
        + usize::from(stored.proxy.is_some())
        + usize::from(stored.kubernetes.is_some())
        + usize::from(stored.cloud_sql.is_some())
        + usize::from(matches!(
            &stored.engine,
            Some(store::StoredEngine::SshFile { .. })
        ));
    if transports > 1 {
        return Err(crate::db::ONE_WAY_IN.into());
    }
    if let Some(store::StoredEngine::SshFile { ssh_file }) = &stored.engine {
        let config = ConnectionConfig::ssh_file(
            Engine::parse(ssh_file)?,
            stored.host.clone(),
            stored.path.clone().unwrap_or_default(),
            stored.statement_timeout.unwrap_or_default(),
        )?;
        return Ok((config, None));
    }
    // A plugin's connection string carries its own address, so a Cloud SQL
    // table beside it would be dropped and the plugin would connect directly.
    let cloud_sql_target = match stored.engine.as_deref() {
        None => true,
        Some(tag) if tag.starts_with(store::PLUGIN_TAG) => false,
        Some(tag) => {
            Engine::parse(tag).is_ok_and(|engine| Target::built_in(engine).takes_cloud_sql())
        }
    };
    if stored.cloud_sql.is_some() && !cloud_sql_target {
        return Err(crate::i18n::t("profiles.cloud_sql_needs_a_postgres_mysql_or").into());
    }
    if let Some(tag) = stored.engine.as_deref()
        && !tag.starts_with(store::PLUGIN_TAG)
        && let Ok(engine) = Engine::parse(tag)
    {
        let target = Target::built_in(engine);
        if stored.ssh.is_some() && target.takes_ssh_file() {
            return Err(crate::i18n::t("profiles.choose_ssh_under_location_to_open_a").into());
        }
        if stored.kubernetes.is_some() && !target.takes_k8s_tunnel() {
            return Err(crate::i18n::t(
                "profiles.kubernetes_port_forwarding_needs_a_supported_tcp",
            )
            .into());
        }
        if stored.proxy.is_some() && !target.takes_proxy() {
            return Err(crate::i18n::t("profiles.a_proxy_needs_a_supported_tcp_database").into());
        }
        if stored.ssm.is_some() && !target.takes_ssm_tunnel() {
            return Err(
                crate::i18n::t("profiles.ssm_needs_a_supported_tcp_database_connection").into(),
            );
        }
    }
    let Some(tag) = stored.engine.as_deref() else {
        return Ok((stored_config(stored, Engine::Postgres, sslmode), None));
    };
    if let Some(id) = tag.strip_prefix(store::PLUGIN_TAG) {
        let connection = stored.connection.as_deref();
        let (plugin, speaks) =
            store::through_plugin(id, stored.speaks.as_deref(), connection, plugins)?;
        return Ok((
            ConnectionConfig::External(ExternalConfig {
                options: if plugin.id == "odbc" {
                    let postgres = speaks == Engine::Postgres;
                    crate::db::OdbcOptions {
                        database: (postgres && !stored.database.is_empty())
                            .then(|| stored.database.clone()),
                        schema: stored.schema.clone().filter(|_| postgres),
                        password_command: stored
                            .password_command
                            .as_ref()
                            .filter(|command| !command.trim().is_empty())
                            .map(|command| PasswordCommand {
                                command: command.clone(),
                                expires: stored.password_expires.unwrap_or_default(),
                            }),
                        time_zone: stored.time_zone.clone().filter(|zone| {
                            (Target {
                                engine: speaks,
                                driver: crate::db::Driver::Plugin(plugin),
                            })
                            .takes_time_zone()
                                && crate::db::check_time_zone(zone).is_ok()
                        }),
                    }
                } else {
                    Default::default()
                },
                plugin,
                speaks,
                connection: connection.unwrap_or_default().to_string(),
                user: stored.user.clone(),
                // Never on disk. Read from the Keychain when connecting.
                password: String::new(),
                statement_timeout: stored.statement_timeout.unwrap_or_default(),
                ssm: stored.ssm.clone(),
                proxy: stored.proxy.clone(),
                kubernetes: stored.kubernetes.clone(),
                ssh: stored.ssh.clone(),
            }),
            None,
        ));
    }
    Ok(match Engine::parse(tag) {
        Ok(engine) if engine.has_built_in_driver() => {
            (stored_config(stored, engine, sslmode), None)
        }
        Ok(engine) => (
            stored_config(stored, Engine::Postgres, sslmode),
            Some(crate::db::no_driver_refusal(engine)),
        ),
        Err(message) => (
            stored_config(stored, Engine::Postgres, sslmode),
            Some(message),
        ),
    })
}

/// A stored profile's session time zone and driver properties as `engine` may
/// have them, and what was refused. A hand-edited value is checked here, never
/// trusted from disk: a zone that fails [`check_time_zone`] is dropped, and a
/// property list [`Properties::parse`] refuses is dropped whole. A zone on an
/// engine with no time-zone row is left unread without a word, as a startup
/// script is.
fn stored_session_settings(
    stored: &store::StoredProfile,
    engine: Engine,
) -> (Option<String>, Properties, Option<String>) {
    let mut refused = Vec::new();
    // The check trims, and a hand-edited file can carry whitespace the form
    // never would: keep the text that was checked, so it is the text sent.
    let time_zone = stored
        .time_zone
        .as_deref()
        .map(|zone| zone.trim().to_string())
        .filter(|_| Target::built_in(engine).takes_time_zone())
        .filter(|zone| match check_time_zone(zone) {
            Ok(()) => true,
            Err(message) => {
                refused.push(message);
                false
            }
        });
    let properties =
        Properties::parse(engine, &stored.driver_properties).unwrap_or_else(|message| {
            refused.push(message);
            Properties::default()
        });
    let refused = (!refused.is_empty()).then(|| refused.join(" "));
    (time_zone, properties, refused)
}

/// Each profile of a `profiles.toml` fixture as the window would restore it, by
/// id, for the tests that need one of every engine's config.
#[cfg(test)]
pub(crate) fn restored(text: &str) -> Vec<(String, ConnectionConfig)> {
    let store::ProfileList { profiles, .. } =
        store::decode_profiles(text, &[]).expect("the fixture loads");
    profiles
        .iter()
        .map(|stored| {
            let engine = Engine::parse(stored.engine.as_deref().unwrap_or("postgres"))
                .expect("a known engine");
            let sslmode = stored
                .sslmode
                .as_deref()
                .map_or(Ok(SslMode::default()), SslMode::parse)
                .expect("a known sslmode");
            (stored.id.clone(), stored_config(stored, engine, sslmode))
        })
        .collect()
}

/// The connection a stored profile on a built-in `engine` describes, with
/// `sslmode` as [`Workspace::restore_profile`] read it.
fn stored_config(
    stored: &store::StoredProfile,
    engine: Engine,
    sslmode: SslMode,
) -> ConnectionConfig {
    match engine {
        Engine::Sqlite => ConnectionConfig::Sqlite {
            path: stored.path.clone().unwrap_or_default(),
            statement_timeout: stored.statement_timeout.unwrap_or_default(),
        },
        Engine::Turso => ConnectionConfig::Turso {
            path: stored.path.clone().unwrap_or_default(),
            statement_timeout: stored.statement_timeout.unwrap_or_default(),
        },
        Engine::DuckDb => {
            let mut config = ConnectionConfig::duckdb(
                stored.path.clone().unwrap_or_default(),
                stored.statement_timeout.unwrap_or_default(),
            );
            config.set_database(stored.database.clone());
            config.set_schema(stored.schema.clone());
            config
        }
        Engine::Postgres
        | Engine::MySql
        | Engine::MariaDb
        | Engine::SqlServer
        | Engine::Oracle
        | Engine::ClickHouse
        | Engine::MongoDb
        | Engine::Redis => {
            let (time_zone, properties, _) = stored_session_settings(stored, engine);
            let client = |path: &Option<String>| {
                path.clone()
                    .filter(|_| Target::built_in(engine).takes_client_certificate())
            };
            let server = ServerConfig {
                host: stored.host.clone(),
                port: stored.port,
                database: stored.database.clone(),
                user: stored.user.clone(),
                // Never on disk. Read from the Keychain when connecting.
                password: String::new(),
                password_command: stored_password_command(stored, engine),
                sslmode,
                root_certificate: stored.root_certificate.clone(),
                client_certificate: client(&stored.client_certificate),
                client_key: client(&stored.client_key),
                statement_timeout: stored.statement_timeout.unwrap_or_default(),
                ssm: stored.ssm.clone(),
                proxy: stored.proxy.clone(),
                kubernetes: stored.kubernetes.clone(),
                cloud_sql: stored.cloud_sql.clone(),
                ssh: stored.ssh.clone(),
                schema: stored.schema.clone(),
                time_zone,
                properties,
                read_only: false,
            };
            match engine {
                Engine::MySql => ConnectionConfig::MySql(server),
                Engine::MariaDb => ConnectionConfig::MariaDb(server),
                Engine::SqlServer => ConnectionConfig::SqlServer(server),
                Engine::Oracle => ConnectionConfig::Oracle(server),
                Engine::ClickHouse => ConnectionConfig::ClickHouse(server),
                Engine::Redis => ConnectionConfig::Redis(server),
                Engine::MongoDb => ConnectionConfig::MongoDb(crate::db::MongoConfig {
                    server,
                    srv: stored.srv.unwrap_or_default(),
                    options: stored.options.clone().unwrap_or_default(),
                    login_database: stored.login_database.clone(),
                    aws_profile: stored.aws_profile.clone().unwrap_or_default(),
                    aws_region: stored.aws_region.clone().unwrap_or_default(),
                }),
                _ => ConnectionConfig::Postgres(crate::db::PostgresConfig {
                    server,
                    service: stored.service.clone(),
                }),
            }
        }
        // `restored_config` and `decode_profiles` hold such a profile back
        // before it reaches here.
        engine @ Engine::Generic => {
            unreachable!("{}", crate::db::no_driver_refusal(engine))
        }
        Engine::Databricks => ConnectionConfig::Databricks(crate::db::DatabricksConfig {
            host: stored.host.clone(),
            warehouse_id: stored.warehouse.clone().unwrap_or_default(),
            catalog: stored.database.clone(),
            token: String::new(),
            schema: stored.schema.clone(),
            statement_timeout: stored.statement_timeout.unwrap_or_default(),
        }),
        Engine::Snowflake => ConnectionConfig::Snowflake(SnowflakeConfig {
            account: stored.account.clone().unwrap_or_default(),
            // Blank on disk is the derived host, the same as absent.
            host: Some(stored.host.clone()).filter(|host| !host.is_empty()),
            user: stored.user.clone(),
            private_key: stored.private_key.clone().unwrap_or_default(),
            database: stored.database.clone(),
            warehouse: stored.warehouse.clone(),
            role: stored.role.clone(),
            statement_timeout: stored.statement_timeout.unwrap_or_default(),
            schema: stored.schema.clone(),
        }),
    }
}

/// A hand-edited file can give a command to an engine whose login never runs
/// one; dropped there, so the next save does not carry it on.
fn stored_password_command(
    stored: &store::StoredProfile,
    engine: Engine,
) -> Option<PasswordCommand> {
    let command = stored.password_command.as_ref()?;
    (Target::built_in(engine).takes_password_command() && !command.trim().is_empty()).then(|| {
        PasswordCommand {
            command: command.clone(),
            expires: stored.password_expires.unwrap_or_default(),
        }
    })
}

/// Whether picking `name` would leave the profile where it is. A blank
/// database is the login's default, which only the server can name, so that is
/// read off the list it sent; otherwise the configured name is the truth -- on
/// MySQL a `USE` moves the session, and with it the list's current one.
fn already_on(configured: &str, listed_current: Option<&str>, name: &str) -> bool {
    name == configured || (configured.is_empty() && listed_current == Some(name))
}

/// Removing an entry below the active one shifts the vector under the index,
/// so clamping to the new length alone silently activates the wrong profile.
/// Nothing in front stays that way, and so does removing the last profile.
pub(crate) fn active_after_removal(
    active: Option<usize>,
    removed: usize,
    remaining: usize,
) -> Option<usize> {
    let active = active?;
    let shifted = if removed < active { active - 1 } else { active };
    (remaining > 0).then(|| shifted.min(remaining - 1))
}

fn identity_file(config: &ConnectionConfig) -> Option<&str> {
    config.ssh()?.identity_file.as_deref()
}

/// A key the importer wrote goes with the last profile naming it; Duplicate
/// copies the path. Anything not directly inside `directory` is the user's own
/// file and never touched.
pub(crate) fn is_unshared_imported_key<'a>(
    key: &str,
    directory: &Path,
    others: impl IntoIterator<Item = &'a str>,
) -> bool {
    let key_path = Path::new(key);
    key_path.file_name().is_some()
        && key_path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .is_some_and(|parent| {
                directory
                    .canonicalize()
                    .is_ok_and(|directory| directory == parent)
            })
        && !others.into_iter().any(|other| other == key)
}

/// Why a profile cannot be opened: a plugin it names that is not installed, or
/// what that plugin cannot carry, or an engine only a newer build has.
pub(crate) fn unavailable_reason(
    gone: &store::UnavailableProfile,
    plugins: &[&'static Plugin],
) -> String {
    let newer = || {
        crate::i18n::tf(
            "profiles.made_by_a_newer_dbdelve_engine",
            &[("gone_engine", &gone.engine)],
        )
    };
    match gone.engine.strip_prefix(store::PLUGIN_TAG) {
        Some(id) if !id.is_empty() => store::through_plugin(
            id,
            gone.speaks.as_deref(),
            gone.connection.as_deref(),
            plugins,
        )
        .err()
        .unwrap_or_else(newer),
        Some(_) => newer(),
        None => match Engine::parse(&gone.engine) {
            Ok(engine) => crate::db::no_driver_refusal(engine),
            Err(_) => newer(),
        },
    }
}

/// Whether a profile this build cannot read holds `id`. Ids are not unique in
/// a hand-edited file, and the keychain entry, saved queries, grid snapshots
/// and project membership are filed by id, so they are that profile's too.
/// Which secrets the Keychain holds for `profile`, read in the background, in
/// `SecretField::ALL`'s order. Only whether each is there leaves the read:
/// the values are dropped on its thread, so an edit form can say a secret is
/// saved without ever holding it. Only the ones the profile has a field for
/// are asked after, and the SSH password only for the login it was saved
/// for. One not asked after, or that fails to read, is None, unknown, which
/// leaves its field as an edit always had it: blank, keeping whatever is
/// saved.
fn saved_secrets(profile: &Profile, cx: &App) -> gpui::Task<[Option<bool>; 4]> {
    let id = profile.id.clone();
    let config = &profile.config;
    let workspace = config.databricks_workspace().map(str::to_owned);
    let password = config.password().is_some()
        && config.password_command().is_none()
        && !config.signs_with_aws();
    let ssh = config.ssh().cloned();
    let proxied = config.proxy().is_some();
    spawn_blocking(cx.background_executor(), move || {
        let held = |asked: bool, read: &dyn Fn() -> Result<Option<String>, String>| {
            asked
                .then(|| read().ok().map(|secret| secret.is_some()))
                .flatten()
        };
        [
            held(password, &|| store::password(&id, workspace.as_deref())),
            held(ssh.is_some(), &|| store::ssh_passphrase(&id)),
            ssh.as_ref()
                .and_then(|ssh| held(true, &|| store::ssh_password(&id, ssh))),
            held(proxied, &|| store::proxy_password(&id)),
        ]
    })
}

fn held_by_unavailable(id: &str, unavailable: &[store::UnavailableProfile]) -> bool {
    unavailable.iter().any(|gone| gone.id == id)
}

/// Report a directory that outlived its profile. The name determines
/// the ID, so recreating a connection can bring old files back into view.
pub(crate) fn removal_note(name: &str, queries: usize, problem: Option<String>) -> String {
    if let Some(problem) = problem {
        return crate::i18n::tf(
            "profiles.removed_but_some_saved_queries_or_dashboard",
            &[("name", &name), ("problem", &problem)],
        );
    }

    match queries {
        0 => crate::i18n::tf("profiles.removed", &[("name", &name)]),
        1 => crate::i18n::tf("profiles.removed_and_its_saved_query", &[("name", &name)]),
        _ => crate::i18n::tf(
            "profiles.removed_and_its_saved_queries",
            &[("name", &name), ("queries", &queries)],
        ),
    }
}

/// The one empty buffer, in front, that a connection with no session of its
/// own opens on: somewhere to start writing.
fn first_buffer(name: Option<String>) -> Vec<store::StoredQueryTab> {
    vec![store::StoredQueryTab {
        id: 0,
        name,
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
    }]
}

/// The buffers a stored profile reopens with. One written before a buffer was
/// a tab carries one, whose name is in the legacy scalar and whose text
/// `read_scratch` migrates, blank or not. One from a build that has tabs says
/// how many it had, and none is none: its user closed them all.
fn stored_buffers(
    open_queries: Vec<store::StoredQueryTab>,
    next_query_id: Option<u64>,
    open_query: Option<String>,
) -> Vec<store::StoredQueryTab> {
    match open_queries.is_empty() && next_query_id.is_none() {
        true => first_buffer(open_query),
        false => open_queries,
    }
}

/// Whether an edit to the URL field brought a URL in whole -- pasted rather
/// than typed -- that names an engine the fields can be filled for. Read off
/// what the edit inserted rather than the length, so a paste over a selection
/// counts and deleting part of a URL does not.
pub(crate) fn pasted_url(before: &str, after: &str) -> bool {
    let before: Vec<char> = before.chars().collect();
    let after_chars: Vec<char> = after.chars().collect();
    let prefix = before
        .iter()
        .zip(&after_chars)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after_chars[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let inserted = after_chars.len() - prefix - suffix;
    let fills = match super::welcome::recognise(after) {
        super::welcome::Recognised::Url(engine) => {
            !matches!(engine.fields(), Fields::Account | Fields::Warehouse)
        }
        super::welcome::Recognised::File(_) => true,
        _ => false,
    };
    inserted > 1 && fills
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restored(text: &str) -> Vec<(String, ConnectionConfig)> {
        super::restored(text)
    }

    fn restored_configs(text: &str) -> String {
        restored(text)
            .into_iter()
            .map(|(id, config)| format!("{id} {config:#?}\n"))
            .collect()
    }

    #[test]
    fn restoring_a_temporary_duckdb_path_cannot_trigger_a_reconnect_when_renaming() {
        for path in ["", "path = \"\"", "path = \" :memory: \""] {
            let configs = restored(&format!(
                "[[profiles]]\nid = \"temp\"\nname = \"Scratch\"\nhost = \"\"\n\
                database = \"other\"\nschema = \"sales\"\nuser = \"\"\nengine = \"duckdb\"\n{path}\n"
            ));
            let original = &configs[0].1;
            let mut edited = ConnectionConfig::duckdb(crate::db::DUCKDB_IN_MEMORY.into(), 0);
            keep_schema(&mut edited, original);
            assert!(!original.needs_reconnect(&edited));
            assert_eq!(edited.database_name().as_deref(), Some("other"));
            assert_eq!(edited.schema(), Some("sales"));
        }
    }

    #[test]
    fn the_tunnel_is_read_where_each_built_in_engine_keeps_it() {
        let configs = restored(include_str!("../testdata/every-engine.toml"));
        for (id, config) in &configs {
            let server = config.server().and_then(|server| server.ssh.as_ref());
            assert_eq!(config.ssh(), server, "{id}");
        }
        assert!(configs.iter().any(|(_, config)| config.ssh().is_some()));
        assert!(configs.iter().any(|(_, config)| config.proxy().is_some()));
        let sqlite = configs
            .iter()
            .find(|(_, config)| config.engine() == Engine::Sqlite)
            .expect("the fixture has a SQLite profile");
        assert_eq!(sqlite.1.ssh(), None);
    }

    #[test]
    fn remote_profiles_cannot_fall_back_to_local_or_use_a_second_transport() {
        let mut stored = store::decode_profiles(
            r#"[[profiles]]
id = 'remote'
name = 'Remote file'
engine = { ssh_file = 'sqlite' }
host = 'vps'
path = '/srv/app.db'
database = ''
user = ''
"#,
            &[],
        )
        .unwrap()
        .profiles
        .remove(0);
        assert!(matches!(
            stored_target(&stored, &[]),
            Some(ConnectionConfig::SshFile { .. })
        ));
        stored.ssh = Some(crate::db::SshTunnel::default());
        assert!(stored_target(&stored, &[]).is_none());
        stored.engine = Some("sqlite".into());
        assert!(stored_target(&stored, &[]).is_none());
        stored.ssh = None;
        stored.engine = Some(store::StoredEngine::SshFile {
            ssh_file: "sqlite".into(),
        });
        stored.host.clear();
        assert!(stored_target(&stored, &[]).is_none());
    }

    #[test]
    fn ssm_restore_preserves_settings_and_refuses_ambiguous_routes() {
        let text = r#"[[profiles]]
id = 'ssm'
name = 'Private database'
engine = 'postgres'
host = 'private.example.test'
port = 5432
database = 'app'
user = 'reader'
[profiles.ssm]
target = 'i-0123456789abcdef0'
profile = 'production'
region = 'ap-northeast-1'
"#;
        let mut stored = store::decode_profiles(text, &[])
            .unwrap()
            .profiles
            .remove(0);
        let (config, _) = restored_config(&stored, SslMode::VerifyFull, &[]).unwrap();
        assert_eq!(config.ssm(), stored.ssm.as_ref());
        assert_eq!(config.server().unwrap().host, "private.example.test");
        assert_eq!(config.server().unwrap().sslmode, SslMode::VerifyFull);
        stored.ssh = Some(crate::db::SshTunnel::default());
        assert!(restored_config(&stored, SslMode::VerifyFull, &[]).is_err());
        stored.ssh = None;
        stored.engine = Some("sqlite".into());
        assert!(restored_config(&stored, SslMode::VerifyFull, &[]).is_err());
    }

    #[test]
    fn a_client_certificate_is_restored_only_where_the_target_sends_one() {
        let text = r#"[[profiles]]
id = 'cert'
name = 'Certified'
host = 'db.internal'
port = 5432
database = 'app'
user = 'reader'
client_certificate = '/c.pem'
client_key = '/k.pem'
"#;
        let mut stored = store::decode_profiles(text, &[])
            .unwrap()
            .profiles
            .remove(0);
        let client = |stored: &store::StoredProfile| {
            let (config, _) = restored_config(stored, SslMode::Require, &[]).unwrap();
            let server = config.server().unwrap().clone();
            (server.client_certificate, server.client_key)
        };
        assert_eq!(
            client(&stored),
            (Some("/c.pem".into()), Some("/k.pem".into()))
        );
        stored.engine = Some("mysql".into());
        assert_eq!(client(&stored), (None, None));
    }

    #[test]
    fn proxy_restore_preserves_the_proxy_and_refuses_ambiguous_routes() {
        let text = r#"[[profiles]]
id = 'proxied'
name = 'Behind a proxy'
engine = { proxy = { engine = 'mysql' } }
host = 'db.internal'
port = 3306
database = 'app'
user = 'reader'
[profiles.proxy]
kind = 'http'
host = 'proxy.example.test'
port = 3128
user = 'relay'
"#;
        let mut stored = store::decode_profiles(text, &[])
            .unwrap()
            .profiles
            .remove(0);
        let (config, _) = restored_config(&stored, SslMode::Prefer, &[]).unwrap();
        assert_eq!(config.engine(), Engine::MySql);
        assert_eq!(config.proxy(), stored.proxy.as_ref());
        assert_eq!(config.server().unwrap().host, "db.internal");
        let odbc = store::tests::odbc_plugin();
        let mut external = stored.clone();
        external.engine = Some("plugin:odbc".into());
        external.speaks = Some("generic".into());
        external.connection = Some("DRIVER={IBM DB2 ODBC DRIVER};HOSTNAME=db;PORT=50000".into());
        let (config, _) = restored_config(&external, SslMode::Prefer, &[odbc]).unwrap();
        assert!(matches!(config, ConnectionConfig::External(_)));
        assert_eq!(config.proxy(), stored.proxy.as_ref());
        stored.ssh = Some(crate::db::SshTunnel::default());
        assert!(restored_config(&stored, SslMode::Prefer, &[]).is_err());
        stored.ssh = None;
        stored.ssm = Some(crate::db::SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            ..Default::default()
        });
        assert!(restored_config(&stored, SslMode::Prefer, &[]).is_err());
        stored.ssm = None;
        for engine in ["sqlite", "duckdb", "snowflake"] {
            stored.engine = Some(engine.into());
            assert!(
                restored_config(&stored, SslMode::Prefer, &[]).is_err(),
                "{engine}"
            );
        }
    }

    #[test]
    fn ssm_restore_refuses_mongodb_but_preserves_its_ssh_support() {
        let mut stored = store::decode_profiles(
            r#"[[profiles]]
id = 'mongo'
name = 'MongoDB'
engine = 'mongodb'
host = 'private.example.test'
port = 27017
database = 'app'
user = 'reader'
[profiles.ssm]
target = 'i-0123456789abcdef0'
"#,
            &[],
        )
        .unwrap()
        .profiles
        .remove(0);
        assert!(restored_config(&stored, SslMode::Prefer, &[]).is_err());
        stored.ssm = None;
        let (direct, _) = restored_config(&stored, SslMode::Prefer, &[]).unwrap();
        assert_eq!(direct.engine(), Engine::MongoDb);
        stored.ssh = Some(crate::db::SshTunnel::default());
        let (ssh, _) = restored_config(&stored, SslMode::Prefer, &[]).unwrap();
        assert_eq!(ssh.engine(), Engine::MongoDb);
        assert_eq!(ssh.ssh(), stored.ssh.as_ref());
    }

    #[test]
    fn a_mongodb_profile_keeps_its_aws_profile_and_region_and_no_credentials() {
        let text = "[[profiles]]\nid = 'atlas'\nname = 'Atlas'\nengine = 'mongodb'\n\
                    host = 'cluster.example.net'\ndatabase = ''\nuser = ''\nsrv = true\n\
                    options = 'authMechanism=MONGODB-AWS&authSource=%24external'\n";
        let restore = |text: &str| {
            let stored = store::decode_profiles(text, &[]).unwrap();
            let config = restored_config(&stored.profiles[0], SslMode::Prefer, &[])
                .unwrap()
                .0;
            let ConnectionConfig::MongoDb(mongo) = config else {
                panic!("not MongoDB");
            };
            (mongo, store::encode_profiles(&stored).unwrap())
        };
        // Written before either key existed: the AWS SDK's own choice of each.
        let (before, saved) = restore(text);
        assert_eq!(
            (before.aws_profile.as_str(), before.aws_region.as_str()),
            ("", "")
        );
        assert!(!saved.contains("aws_"), "{saved}");

        let (mongo, saved) = restore(&format!(
            "{text}aws_profile = 'company-sso/DeveloperAccess'\naws_region = 'eu-west-3'\n"
        ));
        assert_eq!(mongo.aws_profile, "company-sso/DeveloperAccess");
        assert_eq!(mongo.aws_region, "eu-west-3");
        let aws: Vec<&str> = saved.lines().filter(|line| line.contains("aws")).collect();
        assert_eq!(
            aws,
            [
                "aws_profile = \"company-sso/DeveloperAccess\"",
                "aws_region = \"eu-west-3\""
            ],
            "names only: no key, secret or token is ever written"
        );
    }

    #[test]
    fn cloud_sql_restore_keeps_the_tunnel_and_refuses_engines_it_does_not_run() {
        let text = r#"[[profiles]]
id = 'csql'
name = 'Orders'
engine = { cloud_sql = { engine = 'postgres' } }
host = 'localhost'
port = 5432
database = 'app'
user = 'reader'
[profiles.cloud_sql]
instance = 'my-proj:europe-west6:db-1'
ip = 'private'
"#;
        let mut stored = store::decode_profiles(text, &[])
            .unwrap()
            .profiles
            .remove(0);
        let (config, _) = restored_config(&stored, SslMode::Disable, &[]).unwrap();
        assert_eq!(config.engine(), Engine::Postgres);
        assert_eq!(config.cloud_sql(), stored.cloud_sql.as_ref());

        for engine in ["mysql", "sqlserver"] {
            stored.engine = Some(engine.into());
            assert!(
                restored_config(&stored, SslMode::Disable, &[]).is_ok(),
                "{engine}"
            );
        }
        for engine in [
            "mariadb",
            "redis",
            "mongodb",
            "clickhouse",
            "sqlite",
            "plugin:odbc",
        ] {
            stored.engine = Some(engine.into());
            assert!(
                restored_config(&stored, SslMode::Disable, &[]).is_err(),
                "{engine}"
            );
        }
        let mut external = stored.clone();
        external.engine = Some("plugin:odbc".into());
        external.speaks = Some("generic".into());
        external.connection = Some("DRIVER={IBM DB2 ODBC DRIVER};HOSTNAME=db;PORT=50000".into());
        let error = restored_config(&external, SslMode::Disable, &[store::tests::odbc_plugin()])
            .unwrap_err();
        assert!(error.contains("Cloud SQL needs"), "{error}");

        stored.engine = Some("postgres".into());
        stored.kubernetes = Some(crate::db::k8s::test_tunnel());
        let error = restored_config(&stored, SslMode::Disable, &[]).unwrap_err();
        assert!(error.contains("not more than one"), "{error}");
    }

    #[test]
    fn kubernetes_restore_preserves_settings_and_refuses_ambiguous_or_unsupported() {
        let text = r#"[[profiles]]
id = 'k8s'
name = 'Cluster DB'
engine = { kubernetes = { engine = 'postgres' } }
host = 'localhost'
port = 5432
database = 'app'
user = 'reader'
[profiles.kubernetes]
context = 'prod'
namespace = 'db'
resource_kind = 'service'
resource = 'pg-rw'
remote_port = 5432
"#;
        let mut stored = store::decode_profiles(text, &[])
            .unwrap()
            .profiles
            .remove(0);
        let (config, _) = restored_config(&stored, SslMode::Prefer, &[]).unwrap();
        assert_eq!(config.engine(), Engine::Postgres);
        assert_eq!(config.kubernetes(), stored.kubernetes.as_ref());

        let odbc = store::tests::odbc_plugin();
        let mut external = stored.clone();
        external.engine = Some("plugin:odbc".into());
        external.speaks = Some("generic".into());
        external.connection =
            Some("DRIVER={IBM DB2 ODBC DRIVER};HOSTNAME=localhost;PORT=50000".into());
        let (config, _) = restored_config(&external, SslMode::Prefer, &[odbc]).unwrap();
        assert!(matches!(config, ConnectionConfig::External(_)));
        assert_eq!(config.kubernetes(), stored.kubernetes.as_ref());

        stored.ssh = Some(crate::db::SshTunnel::default());
        assert!(restored_config(&stored, SslMode::Prefer, &[]).is_err());
        stored.ssh = None;
        stored.ssm = Some(crate::db::SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            ..Default::default()
        });
        assert!(restored_config(&stored, SslMode::Prefer, &[]).is_err());
        stored.ssm = None;
        stored.proxy = Some(crate::db::proxy::Proxy {
            host: "proxy.example.test".into(),
            port: 1080,
            ..Default::default()
        });
        assert!(restored_config(&stored, SslMode::Prefer, &[]).is_err());
        stored.proxy = None;

        for engine in ["mongodb", "sqlite", "duckdb", "snowflake"] {
            stored.engine = Some(engine.into());
            assert!(
                restored_config(&stored, SslMode::Prefer, &[]).is_err(),
                "{engine}"
            );
        }
    }

    #[test]
    fn every_engines_profile_restores_the_connection_it_did() {
        assert_eq!(
            restored_configs(include_str!("../testdata/every-engine.toml")),
            include_str!("../testdata/every-engine.configs.txt")
        );
    }

    #[test]
    fn a_stored_time_zone_and_driver_properties_reach_the_config() {
        use crate::db::Properties;

        let profile = |engine: &str, extra: &str| {
            format!(
                "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\n\
                 user = 'u'\nengine = '{engine}'\n{extra}"
            )
        };
        let both = "time_zone = 'Europe/Paris'\n\
            driver_properties = [['connect_timeout', '5'], ['application_name', 'billing']]\n";
        let restored_server = |text: &str| {
            let configs = restored(text);
            configs[0].1.server().expect("a server engine").clone()
        };

        let postgres = restored_server(&profile("postgres", both));
        assert_eq!(postgres.time_zone.as_deref(), Some("Europe/Paris"));
        assert_eq!(
            postgres.properties,
            Properties {
                application_name: Some("billing".into()),
                connect_timeout: Some(5),
            }
        );
        assert_eq!(
            postgres.properties.stored(),
            vec![
                ("application_name".to_string(), "billing".to_string()),
                ("connect_timeout".to_string(), "5".to_string()),
            ],
            "the list's order, not the file's"
        );

        let sql_server = restored_server(&profile("sqlserver", both));
        assert_eq!(
            sql_server.time_zone, None,
            "SQL Server has no time-zone row"
        );
        assert_eq!(
            sql_server.properties,
            Properties::default(),
            "connect_timeout is not on its list, so the whole list is refused"
        );

        let bare = restored_server(&profile("postgres", ""));
        assert_eq!(bare.time_zone, None);
        assert_eq!(bare.properties, Properties::default());
    }

    #[test]
    fn a_stored_time_zone_reaches_the_config_without_its_surrounding_whitespace() {
        let zone_of = |zone: &str| {
            let text = format!(
                "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\n\
                 user = 'u'\nengine = 'postgres'\ntime_zone = \"{zone}\"\n"
            );
            let configs = restored(&text);
            configs[0]
                .1
                .server()
                .expect("a server engine")
                .time_zone
                .clone()
        };
        assert_eq!(
            zone_of(" Europe/Paris\\n"),
            Some("Europe/Paris".to_string())
        );
        assert_eq!(
            zone_of(" \\t "),
            None,
            "a zone that is only whitespace is blank"
        );
    }

    #[test]
    fn a_hand_edited_zone_or_property_that_fails_its_check_is_not_restored() {
        use crate::db::Properties;

        let restored_server = |extra: &str| {
            let text = format!(
                "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\n\
                 user = 'u'\nengine = 'postgres'\n{extra}"
            );
            restored(&text)[0]
                .1
                .server()
                .expect("a server engine")
                .clone()
        };

        let zone = restored_server("time_zone = \"Europe/Paris'; RESET ALL\"\n");
        assert_eq!(zone.time_zone, None);
        let options = restored_server("driver_properties = [['options', '-c x=1']]\n");
        assert_eq!(options.properties, Properties::default());

        let kept = restored_server(
            "time_zone = 'Europe/Paris'\ndriver_properties = [['application_name', 'billing']]\n",
        );
        assert_eq!(kept.time_zone.as_deref(), Some("Europe/Paris"));
        assert_eq!(kept.properties.application_name.as_deref(), Some("billing"));

        let (_, _, refusal) = stored_session_settings(
            &store::decode_profiles(
                "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\nuser = 'u'\ntime_zone = \"x'y\"\n\
                 driver_properties = [['options', 'z']]\n",
                &[],
            )
            .expect("loads")
            .profiles[0],
            Engine::Postgres,
        );
        let refusal = refusal.expect("both refusals are reported");
        assert!(
            refusal.contains("x'y") && refusal.contains("`options`"),
            "{refusal}"
        );
    }

    #[test]
    fn only_a_postgres_profile_restores_the_service_it_names() {
        let profile = |engine: &str| {
            format!(
                "[[profiles]]\nid = 'a'\nname = 'A'\nhost = 'h'\ndatabase = 'd'\n\
                 user = 'u'\nengine = '{engine}'\nservice = 'harness'\n"
            )
        };
        assert!(restored_configs(&profile("postgres")).contains("harness"));
        assert!(!restored_configs(&profile("mysql")).contains("harness"));
    }

    /// A supported `pg` and, hand-edited to the same id, one on a plugin.
    const SHARED_ID: &str = "[[profiles]]\nid = 'pg'\nname = 'Postgres'\nhost = 'h'\n\
        database = 'd'\nuser = 'u'\nengine = 'postgres'\n\n\
        [[profiles]]\nid = 'pg'\nname = 'ODBC'\nengine = 'plugin:odbc'\n";

    #[test]
    fn an_unavailable_profile_says_what_it_is_missing() {
        let odbc = store::tests::odbc_plugin();
        let reason = |engine: &str, extra: &str, plugins: &[&'static Plugin]| {
            let file = format!("[[profiles]]\nid = 'a'\nname = 'A'\nengine = '{engine}'\n{extra}");
            let list = store::decode_profiles(&file, plugins).expect("held back, not failed");
            assert!(list.profiles.is_empty(), "{file}");
            unavailable_reason(&list.unavailable[0], plugins)
        };
        let generic = "speaks = 'generic'";
        assert_eq!(reason("plugin:odbc", generic, &[]), "Needs the odbc plugin");
        assert_eq!(
            reason("plugin:odbc", "speaks = 'clickhouse'", &[odbc]),
            format!(
                "{}'s SQL cannot be spoken through a plugin driver",
                Engine::ClickHouse.label()
            )
        );
        assert_eq!(
            reason("plugin:odbc", "speaks = 'nope'", &[odbc]),
            "Made by a newer DBDelve (dialect `nope`)"
        );
        assert_eq!(reason("plugin:odbc", "", &[odbc]), "Names no SQL dialect");
        assert_eq!(
            reason("plugin:odbc", generic, &[odbc]),
            "Names no connection string"
        );
        assert_eq!(
            reason(
                "plugin:odbc",
                &format!("{generic}\nconnection = 'DRIVER=x;PWD=y'"),
                &[odbc]
            ),
            "The connection string holds a password or another secret, which would be stored in \
             plain text. Put the password in the Password field, which is kept in the Keychain."
        );
        assert_eq!(
            reason("zz-unknown", "", &[odbc]),
            "Made by a newer DBDelve (engine `zz-unknown`)"
        );
        // No id to name: not a plugin anyone could install.
        assert_eq!(
            reason("plugin:", generic, &[odbc]),
            "Made by a newer DBDelve (engine `plugin:`)"
        );
        assert_eq!(
            reason("generic", "", &[odbc]),
            crate::db::no_driver_refusal(Engine::Generic)
        );
    }

    /// A file the mixed reader falls back on decodes every profile, so the
    /// restore is what holds a plugin profile back, rather than reading it as
    /// Postgres and saving it as one.
    #[test]
    fn the_restore_holds_back_a_plugin_profile_it_cannot_open() {
        let odbc = store::tests::odbc_plugin();
        let stored: store::StoredProfile = toml::from_str(
            "id = 'o'\nname = 'O'\nhost = ''\ndatabase = ''\nuser = 'a@b.example'\n\
             engine = 'plugin:odbc'\nspeaks = 'postgres'\nconnection = 'DSN=x'\n",
        )
        .unwrap();
        let (config, notice) = restored_config(&stored, SslMode::default(), &[odbc]).unwrap();
        assert_eq!(notice, None);
        assert!(matches!(config, ConnectionConfig::External(_)));
        assert_eq!(
            restored_config(&stored, SslMode::default(), &[]).unwrap_err(),
            "Needs the odbc plugin"
        );
        let gone = store::UnavailableProfile::held_back(&stored, ["x", "o"].into_iter()).unwrap();
        assert_eq!(
            (gone.id.as_str(), gone.engine.as_str()),
            ("o", "plugin:odbc")
        );
        assert_eq!(gone.speaks.as_deref(), Some("postgres"));
    }

    #[test]
    fn a_restore_prunes_no_grids_while_an_unavailable_profile_holds_the_id() {
        let list = store::decode_profiles(SHARED_ID, &[]).expect("a mixed file loads");
        assert_eq!((list.profiles.len(), list.unavailable.len()), (1, 1));
        assert!(held_by_unavailable(&list.profiles[0].id, &list.unavailable));
        // A file with no unavailable profile prunes every profile's grids, as before.
        let alone =
            store::decode_profiles(include_str!("../testdata/every-engine.toml"), &[]).unwrap();
        assert!(alone.unavailable.is_empty());
        assert!(
            alone
                .profiles
                .iter()
                .all(|stored| !held_by_unavailable(&stored.id, &alone.unavailable))
        );
    }

    #[test]
    fn removing_a_profile_keeps_what_an_unavailable_one_under_its_id_still_owns() {
        let list = store::decode_profiles(SHARED_ID, &[]).expect("a mixed file loads");
        assert!(held_by_unavailable("pg", &list.unavailable));
        // Only the id decides: another id's keychain entry, queries, grids and
        // project membership go with it as before.
        assert!(!held_by_unavailable("odbc", &list.unavailable));
        assert!(!held_by_unavailable("pg", &[]));
    }

    #[test]
    fn a_duckdb_profiles_picked_database_and_schema_survive_a_restart() {
        let mut picked = ConnectionConfig::duckdb("/data/dev.duckdb".into(), 30);
        picked.set_database("other".into());
        picked.set_schema(Some("analytics".into()));
        let file = |fields: &str| -> store::StoredProfile {
            toml::from_str(&format!(
                "id = 'dev'\nname = 'Dev'\nhost = ''\nuser = ''\nengine = 'duckdb'\n\
                 path = '/data/dev.duckdb'\n{fields}"
            ))
            .expect("a profile")
        };
        // The two fields `Profile::stored` writes from the config.
        let stored = file(&format!(
            "statement_timeout = 30\ndatabase = '{}'\nschema = '{}'",
            picked.database().unwrap(),
            picked.schema().unwrap()
        ));
        assert_eq!(
            stored_config(&stored, Engine::DuckDb, SslMode::default()),
            picked
        );
        // Written before either could be picked: the file's own database.
        assert_eq!(
            stored_config(&file("database = ''"), Engine::DuckDb, SslMode::default()),
            ConnectionConfig::duckdb("/data/dev.duckdb".into(), 0)
        );
    }

    #[test]
    fn a_stored_engine_read_only_as_a_stand_in_has_no_target() {
        let file = |engine: &str| -> store::StoredProfile {
            toml::from_str(&format!(
                "id = 'dev'\nname = 'Dev'\nhost = 'db.internal'\nuser = 'ada'\n\
                 database = 'orders'\nengine = '{engine}'\n"
            ))
            .expect("a profile")
        };
        assert!(stored_target(&file("postgres"), &[]).is_some());
        // Read as Postgres with a notice: not the target the file names.
        assert_eq!(stored_target(&file("no-such-engine"), &[]), None);
    }

    #[test]
    fn a_password_command_restores_only_where_the_login_runs_one() {
        let file = |fields: &str| -> store::StoredProfile {
            toml::from_str(&format!(
                "id = 'dev'\nname = 'Dev'\nhost = 'db.internal'\nuser = 'ada'\n\
                 database = 'orders'\n{fields}"
            ))
            .expect("a profile")
        };
        let restored = |fields: &str, engine| {
            stored_config(&file(fields), engine, SslMode::default())
                .server()
                .and_then(|server| server.password_command.clone())
        };
        let command = "password_command = 'printf %s token'";
        assert_eq!(
            restored(
                &format!("{command}\npassword_expires = 900"),
                Engine::Postgres
            ),
            Some(PasswordCommand {
                command: "printf %s token".into(),
                expires: 900,
            })
        );
        // No expiry is every login.
        assert_eq!(
            restored(command, Engine::Redis).map(|command| command.expires),
            Some(0)
        );
        // MongoDB's driver redials with what it parsed at connect.
        assert_eq!(restored(command, Engine::MongoDb), None);
        assert_eq!(restored("password_command = '  '", Engine::Postgres), None);
    }

    #[test]
    fn only_a_recognised_url_arriving_whole_fills_the_form() {
        let url = "postgresql://ada@db.internal:5432/orders";
        assert!(pasted_url("", url));
        // Pasted over another URL, or over a selection in one.
        assert!(pasted_url("mysql://root@localhost/shop", url));
        assert!(pasted_url("postgresql://ada@/orders", url));
        assert!(pasted_url("", "~/data/app.sqlite"));
        // Typed a character at a time, it waits for Enter.
        assert!(!pasted_url("postgresql://ada@db.internal:5432/order", url));
        // Cutting part of one away is not a URL arriving.
        assert!(!pasted_url(url, "postgresql://ada@db.internal:5432"));
        // Not a URL, or one with no fields here to fill.
        assert!(!pasted_url("", "hello world"));
        assert!(!pasted_url("", "nope://db/app"));
        assert!(!pasted_url("", "snowflake://acme-prod"));
    }

    #[test]
    fn a_database_switch_is_a_no_op_only_onto_the_configured_one() {
        assert!(already_on("prod", Some("prod"), "prod"));
        // A `USE` moved the session, but the profile is still configured for
        // `prod`, so `scratch` is a real switch and `prod` is not.
        assert!(!already_on("prod", Some("scratch"), "scratch"));
        assert!(already_on("prod", Some("scratch"), "prod"));
        // Blank is wherever the login landed, which the listing names.
        assert!(already_on("", Some("master"), "master"));
        assert!(!already_on("", Some("master"), "tempdb"));
    }

    /// A switch on a catalog that lists every database keeps it, so one on a
    /// server with thousands of tables does not read them all again.
    #[test]
    fn a_switch_keeps_a_catalog_that_lists_every_database_and_rereads_the_rest() {
        let schema = |name: &str| crate::db::Schema {
            name: name.into(),
            relations: Vec::new(),
            routines: Vec::new(),
            sequences: Vec::new(),
        };
        let listed = |routines| {
            CatalogState::Loaded(
                Catalog {
                    schemas: vec![schema("app"), schema("other"), schema("mysql")],
                    ..Catalog::default()
                },
                routines,
            )
        };
        let mysql = Target::built_in(Engine::MySql);
        let loaded = listed(Routines::Loaded);
        assert!(catalog_survives_switch(
            mysql,
            &loaded,
            false,
            "app",
            Some("other")
        ));
        assert!(catalog_survives_switch(
            Target::built_in(Engine::MariaDb),
            &listed(Routines::Skipped),
            false,
            "app",
            Some("other"),
        ));
        // The routines' answer would land on the old generation.
        assert!(!catalog_survives_switch(
            mysql,
            &listed(Routines::Loading),
            false,
            "app",
            Some("other")
        ));
        // A database list keeps the session's own whatever it says.
        assert!(!catalog_survives_switch(
            mysql,
            &loaded,
            true,
            "app",
            Some("other")
        ));
        // The server's own is listed only while the session is on it.
        assert!(!catalog_survives_switch(
            mysql,
            &loaded,
            false,
            "app",
            Some("mysql")
        ));
        assert!(!catalog_survives_switch(
            mysql,
            &loaded,
            false,
            "mysql",
            Some("app")
        ));
        // One the catalog does not list, or none named.
        assert!(!catalog_survives_switch(
            mysql,
            &loaded,
            false,
            "app",
            Some("new")
        ));
        assert!(!catalog_survives_switch(mysql, &loaded, false, "app", None));
        assert!(!catalog_survives_switch(
            mysql,
            &CatalogState::Loading,
            false,
            "app",
            Some("other")
        ));
        // A catalog of one database is another database's after the move.
        assert!(!catalog_survives_switch(
            Target::built_in(Engine::Postgres),
            &loaded,
            false,
            "app",
            Some("other"),
        ));
    }

    #[test]
    fn a_connection_with_nothing_to_restore_opens_on_one_empty_buffer() {
        let blank = store::StoredQueryTab {
            id: 0,
            name: None,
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
        // A connection just made.
        assert_eq!(first_buffer(None), std::slice::from_ref(&blank));
        // One from before buffers were tabs, blank or holding a saved query.
        assert_eq!(
            stored_buffers(Vec::new(), None, None),
            std::slice::from_ref(&blank)
        );
        assert_eq!(
            stored_buffers(Vec::new(), None, Some("daily".into())),
            [store::StoredQueryTab {
                name: Some("daily".into()),
                ..blank.clone()
            }]
        );
        // Every tab closed is a choice the next launch keeps.
        assert_eq!(stored_buffers(Vec::new(), Some(3), None), []);
        let open = vec![store::StoredQueryTab {
            id: 2,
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
        }];
        assert_eq!(stored_buffers(open.clone(), Some(3), None), open);
    }

    #[test]
    fn removing_a_profile_keeps_the_same_one_active() {
        assert_eq!(active_after_removal(Some(2), 0, 3), Some(1));
        assert_eq!(active_after_removal(Some(2), 2, 3), Some(2));
        assert_eq!(active_after_removal(Some(2), 3, 3), Some(2));
        // The active profile was last, so there is nothing at its index now.
        assert_eq!(active_after_removal(Some(2), 2, 2), Some(1));
        assert_eq!(active_after_removal(Some(0), 0, 0), None);
        // A removal from the welcome surface leaves it in front.
        assert_eq!(active_after_removal(None, 0, 2), None);
    }

    #[test]
    fn only_an_imported_key_no_other_profile_names_is_deleted() {
        let root =
            std::env::temp_dir().join(format!("dbdelve-profiles-key-test-{}", std::process::id()));
        let directory = root.join("ssh-keys");
        std::fs::create_dir_all(&directory).unwrap();
        let key = directory.join("tableplus-a");
        let key = key.to_str().unwrap();
        let outside = root.join("id_ed25519");
        let escaping = format!("{}/../id_ed25519", directory.display());
        let dotted = format!("{}/..", directory.display());

        let verdicts = [
            is_unshared_imported_key(key, &directory, ["/elsewhere/key"]),
            is_unshared_imported_key(key, &directory, [key]),
            is_unshared_imported_key(outside.to_str().unwrap(), &directory, []),
            is_unshared_imported_key(&escaping, &directory, []),
            is_unshared_imported_key(&dotted, &directory, []),
            is_unshared_imported_key("~/.ssh/id_ed25519", &directory, []),
        ];
        _ = std::fs::remove_dir_all(&root);
        assert_eq!(verdicts, [true, false, false, false, false, false]);
    }

    #[test]
    fn a_removal_says_what_went_with_the_profile() {
        assert_eq!(removal_note("Prod", 0, None), "Removed Prod.");
        assert_eq!(
            removal_note("Prod", 1, None),
            "Removed Prod and its saved query."
        );
        assert_eq!(
            removal_note("Prod", 7, None),
            "Removed Prod and its 7 saved queries."
        );
        // The count is not mentioned when the files are still there to count.
        assert_eq!(
            removal_note("Prod", 7, Some("permission denied".into())),
            "Removed Prod, but some saved queries or dashboard snapshots may remain on disk (permission denied)"
        );
    }
}
