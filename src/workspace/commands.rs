//! The command palette and the settings panel it can open.
//!
//! These were methods on `Workspace` in main.rs. Rust lets one inherent
//! impl live in as many modules as it has concerns; they moved out whole.

use super::*;
use crate::actions::{
    About, CheckForUpdates, CopyDiagnostics, FocusSidebar, HidePane, OpenLogsFolder, SplitDown,
    SplitLeft, SplitRight, SplitUp, ToggleResults, ToggleResultsFocus, ToggleSplit,
};
use crate::channel::{self, Channel};
use crate::keybindings;
use crate::palette::{K8sChoice, K8sPicker};
use crate::ui::Status;

pub(super) fn checking_text() -> &'static str {
    crate::i18n::t("about.checking_for_updates")
}

/// Where a check's "Checking" line went up: a connection's status bar, by
/// its id, the connection form opened at that instant, or the welcome
/// surface.
pub(super) enum Posted {
    Profile(String),
    Form(std::time::Instant),
    Welcome,
}

/// A found update as the status bar says it, in the pill's words for the
/// state it is in.
fn found_note(update: &update::Update) -> String {
    match update.state {
        update::State::Running(_) => installing_note(&update.release.version),
        _ => format!("{}.", update_label(update)),
    }
}

impl Workspace {
    /// Help > Open Logs Folder: the diagnostic log and `panic.log`, in the
    /// system's file manager.
    pub(crate) fn open_logs_folder(
        &mut self,
        _: &OpenLogsFolder,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = crate::logging::directory() else {
            self.help_notice(
                Status::Failed,
                crate::i18n::t("commands.there_is_no_logs_folder_the_home").into(),
                cx,
            );
            return;
        };
        // Made first: a log that never opened left no folder, and the file
        // manager opens nothing for one that is not there.
        match std::fs::create_dir_all(&directory) {
            Ok(()) => cx.open_with_system(&directory),
            Err(error) => self.help_notice(
                Status::Failed,
                crate::i18n::tf(
                    "commands.could_not_open",
                    &[("directory", &(directory.display())), ("error", &error)],
                ),
                cx,
            ),
        }
    }

    /// Help > Copy Diagnostics: what a bug report needs, as a block to paste
    /// into the issue.
    pub(crate) fn copy_diagnostics(
        &mut self,
        _: &CopyDiagnostics,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        views::copy_to_clipboard(
            ClipboardItem::new_string(crate::logging::diagnostics(&self.plugins)),
            cx,
        );
        self.help_notice(
            Status::Idle,
            crate::i18n::t("commands.diagnostics_copied_remove_anything_sensitive_before_posting")
                .into(),
            cx,
        );
    }

    /// Help > Check for Updates: the launch check's question, asked now and
    /// answered whatever it finds, the Check for updates setting aside. A
    /// second ask while one is out is the same question, so it waits on that.
    pub(crate) fn check_now(
        &mut self,
        _: &CheckForUpdates,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.manual_check.is_some() {
            return;
        }
        let posted = match &mut self.about {
            Some(about) => {
                about.answer = None;
                cx.notify();
                None
            }
            None => Some(self.post_checking(cx)),
        };
        self.manual_check = Some(cx.spawn(async move |workspace, cx| {
            let check = spawn_blocking(cx.background_executor(), update::newer_release).await;
            _ = workspace.update(cx, |workspace, cx| {
                workspace.manual_check = None;
                let name = Channel::current().display_name();
                let answer = match check {
                    update::Check::Newer(found) => {
                        workspace.offer_update(found, cx);
                        None
                    }
                    update::Check::UpToDate => Some((
                        Status::Connected,
                        crate::i18n::tf(
                            "commands.is_up_to_date",
                            &[("name", &name), ("channel_version", &(channel::VERSION))],
                        ),
                    )),
                    update::Check::Failed => Some((
                        Status::Failed,
                        crate::i18n::t("commands.could_not_check_for_updates_check_your")
                            .to_string(),
                    )),
                };
                workspace.answer_check(answer, posted, cx);
            });
        }));
    }

    /// The "Checking" line, with no timer on it: a check can take longer than
    /// a confirmation's few seconds, and while it runs another is refused, so
    /// the line stays until the answer takes it down.
    pub(super) fn post_checking(&mut self, cx: &mut Context<Self>) -> Posted {
        if let Some(form) = &mut self.form {
            form.notice = Some((Status::Idle, checking_text().into()));
            cx.notify();
            return Posted::Form(form.opened);
        }
        self.note(checking_text().into(), cx);
        match self.profile() {
            Some(profile) => Posted::Profile(profile.id.clone()),
            None => Posted::Welcome,
        }
    }

    /// Where a check's answer goes: the About dialog, when it is the one that
    /// asked or is up by the time the answer is in, else the status bar. None
    /// is a found update, which the dialog reads off `update` as it changes.
    pub(super) fn answer_check(
        &mut self,
        answer: Option<(Status, String)>,
        posted: Option<Posted>,
        cx: &mut Context<Self>,
    ) {
        if let Some(posted) = posted {
            self.take_down_checking(posted);
        }
        if let Some(about) = &mut self.about {
            about.answer = answer;
            cx.notify();
            return;
        }
        let answer = answer.or_else(|| Some((Status::Idle, found_note(self.update.as_ref()?))));
        if let Some((status, message)) = answer {
            self.help_notice(status, message, cx);
        }
    }

    /// The "Checking" line, where it went up rather than what is in front
    /// now: no timer takes it down, and an answer that goes to the About
    /// dialog or another connection would leave it there.
    fn take_down_checking(&mut self, posted: Posted) {
        let checking = |notice: Option<&str>| notice == Some(checking_text());
        match posted {
            // By id alone: a reconnect moves the generation but keeps the
            // status bar's notice.
            Posted::Profile(id) => {
                if let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id)
                    && checking(profile.session.notice.as_deref())
                {
                    profile.session.notice = None;
                }
            }
            Posted::Form(opened) => {
                if let Some(form) = &mut self.form
                    && form.opened == opened
                    && checking(form.notice.as_ref().map(|(_, notice)| notice.as_str()))
                {
                    form.notice = None;
                }
            }
            Posted::Welcome => {
                if checking(self.welcome_notice.as_deref()) {
                    self.welcome_notice = None;
                }
            }
        }
    }

    /// The Help commands answer from the connection form too, as does work
    /// that finishes behind it, which hides the status bar `note` writes to,
    /// so there the answer goes in the form's footer for a few seconds instead.
    pub(super) fn help_notice(&mut self, status: Status, message: String, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            if status == Status::Failed {
                self.note(message, cx);
            } else {
                self.confirm(message, cx);
            }
            return;
        };
        form.notice = Some((status, message.clone()));
        let opened = form.opened;
        cx.notify();
        cx.spawn(async move |workspace, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            let _ = workspace.update(cx, |workspace, cx| {
                // Only this form's, and only while no later notice replaced it.
                if let Some(form) = &mut workspace.form
                    && form.opened == opened
                    && form
                        .notice
                        .as_ref()
                        .is_some_and(|(_, notice)| *notice == message)
                {
                    form.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn fuzzy_open(
        &mut self,
        _: &FuzzyOpen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_palette(PaletteMode::Search(Scope::Objects), window, cx);
    }

    pub(crate) fn go_to_column(
        &mut self,
        _: &GoToColumn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_results(cx) {
            return;
        }
        self.open_palette(PaletteMode::Columns, window, cx);
    }

    /// Scroll the grid in front to a column and put the ring on it.
    pub(crate) fn reveal_column(
        &mut self,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(results) = self
            .profile()
            .and_then(|profile| profile.session.active_results().cloned())
        else {
            return;
        };
        // A grid that is not drawn cannot hold the keyboard: the window would
        // be left focused on nothing, with no path for the chord back.
        if let Some(session) = self.profile_mut().map(|profile| &mut profile.session) {
            session.reveal_results(session.active);
            if let Some(views) = session.result_views_mut(session.active) {
                views.shown = crate::session::ResultView::Table;
            }
        }
        let focused = results.update(cx, |table, cx| {
            crate::result_grid::reveal_column(table, col, window, cx)
        });
        // The ring moved without a table event, which is what would have
        // staged the input it closed; left recorded, a later move would stage
        // that text over an edit of the same cell made in between.
        self.flush_left_row(&results, cx);
        // The grid holds the keyboard now. Closing the palette asked for the
        // tab's own focus back, which in a query tab is the editor, and the
        // next render would hand it there, leaving the arrow keys typing.
        if focused && let Some(profile) = self.profile_mut() {
            profile.session.editor_needs_focus = false;
        }
    }

    /// Change how the grid in front lays out its columns, then have the table
    /// rebuild its own copy of them.
    fn relay_columns(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut crate::result_grid::ResultGrid),
    ) {
        let Some(results) = self
            .profile()
            .and_then(|profile| profile.session.active_results().cloned())
        else {
            return;
        };
        results.update(cx, |table, cx| {
            change(table.delegate_mut());
            crate::result_grid::relaid(table, cx);
            cx.notify();
        });
        cx.notify();
    }

    /// The column under the ring, which the cell menu acts on.
    fn active_column(&self, cx: &App) -> Option<usize> {
        let results = self.profile()?.session.active_results()?;
        results.read(cx).delegate().active().map(|(_, col)| col)
    }

    pub(crate) fn hide_column(&mut self, _: &HideColumn, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(col) = self.active_column(cx) {
            self.relay_columns(cx, |grid| grid.hide_column(col));
        }
    }

    pub(crate) fn toggle_pin_column(
        &mut self,
        _: &TogglePinColumn,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(col) = self.active_column(cx) {
            self.relay_columns(cx, |grid| grid.toggle_pinned(col));
        }
    }

    pub(crate) fn show_all_columns(
        &mut self,
        _: &ShowAllColumns,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.relay_columns(cx, |grid| grid.show_all_columns());
    }

    /// A click on the active cell's header, sort refusals and all.
    pub(crate) fn sort_active_column(
        &mut self,
        _: &SortActiveColumn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(column) = self.active_column(cx) {
            self.sort_column(&SortColumn { column }, window, cx);
        }
    }

    pub(crate) fn reveal_column_named(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(col) = self
            .profile()
            .and_then(|profile| profile.session.active_results())
            .and_then(|results| results.read(cx).delegate().column_named(name))
        else {
            self.note(
                crate::i18n::tf(
                    "commands.the_rows_on_screen_have_no_column",
                    &[("name", &name)],
                ),
                cx,
            );
            return;
        };
        self.reveal_column(col, window, cx);
    }

    pub(crate) fn command_palette(
        &mut self,
        _: &CommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_palette(PaletteMode::Search(Scope::Commands), window, cx);
    }

    pub(crate) fn search_everything(
        &mut self,
        _: &SearchEverything,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_palette(PaletteMode::Search(Scope::All), window, cx);
    }

    /// Over a palette already up, the stroke does what [`Palette::stroke`]
    /// says.
    pub(crate) fn open_palette(
        &mut self,
        mode: PaletteMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.crumb_picker = None;
        // With no connection in front, the palette opens only on what the
        // welcome surface can use, and on the connections to pick from or,
        // those this build cannot open, to remove.
        let (profiles, unavailable) = (!self.profiles.is_empty(), !self.unavailable.is_empty());
        let mode = if self.profile().is_none() {
            crate::palette::without_a_connection(mode, profiles, unavailable).unwrap_or(mode)
        } else {
            mode
        };
        // The palette draws over the import's question, and would let the
        // project it picked be renamed or deleted under it. Its own rows for
        // these are left out meanwhile (`palette::waits_for_import`); this
        // stops the keystrokes and menus that open them directly.
        if mode.blocked_by_import() && self.pending_import.is_some() {
            return;
        }
        let stroke = self
            .palette
            .as_ref()
            .map(|palette| palette.read(cx).stroke(mode));
        if let Some(Stroke::Rescope(scope)) = stroke
            && let Some(palette) = self.palette.clone()
        {
            palette.update(cx, |palette, cx| palette.set_scope(scope, window, cx));
            return;
        }
        // Swapping straight to another list skips `close_palette`, and a
        // theme being previewed must not outlive the list that previews it.
        self.end_theme_preview(window, cx);
        let picks_theme = matches!(mode, PaletteMode::Theme(_) | PaletteMode::ImportTheme(..));
        let before_any_connection =
            crate::palette::without_a_connection(mode, profiles, unavailable).is_some();
        if stroke == Some(Stroke::Close) || (self.profile().is_none() && !before_any_connection) {
            self.close_palette(window, cx);
            return;
        }
        if let PaletteMode::ImportTheme(source, side) = mode
            && !source.is_ready()
        {
            self.close_palette(window, cx);
            self.open_import_list_once_found(source, side, window, cx);
            return;
        }

        // A theme list opens on the theme it has picked, so the preview it
        // starts with is no change at all -- unless it is the list for the
        // side the system is not on, which opens on that side's theme.
        if picks_theme {
            self.theme_before_preview = Some(*theme(cx));
        }
        // On the picker rather than at startup, which most launches never
        // need, and ahead of the import rows it lists.
        if matches!(mode, PaletteMode::Theme(_)) {
            theme::user::prewarm();
        }
        let first = match mode {
            PaletteMode::Theme(side) => {
                let picked = crate::palette::picked_theme(self, side, cx);
                // Match system colors leads the list.
                if self.matches_system_colors() {
                    Some(0)
                } else {
                    crate::palette::listed_themes(side)
                        .position(|candidate| candidate.name == picked)
                        .map(|index| index + 1)
                }
            }
            PaletteMode::ImportTheme(source, side) => {
                let picked = crate::palette::picked_theme(self, side, cx);
                crate::palette::listed_imports(source, side)
                    .position(|(_, candidate)| candidate.name == picked)
            }
            PaletteMode::Schema(pick) => self
                .profile()
                .and_then(|profile| crate::palette::active_schema_row(profile, pick)),
            PaletteMode::MoveToProject(index) => self.profiles.get(index).and_then(|profile| {
                crate::palette::current_project_row(index, &profile.id, &self.projects)
            }),
            PaletteMode::NestProject(at) => crate::palette::current_parent_row(at, &self.projects),
            PaletteMode::Database => self.profile().and_then(|profile| {
                let databases = &profile.databases;
                databases
                    .names
                    .iter()
                    .position(|name| Some(name) == databases.current.as_ref())
            }),
            PaletteMode::Engine => crate::palette::active_engine_row(self),
            PaletteMode::K8s(picker) => crate::palette::active_k8s_row(self, picker, cx),
            PaletteMode::RowLimit => self
                .profile()
                .and_then(crate::palette::active_row_limit_row),
            PaletteMode::ImportProject => crate::palette::picked_import_row(self),
            _ => None,
        };
        // A list put up in place of one opened from the panel, or by a row
        // confirmed there, was opened from the panel too. The theme list's
        // import rows open their list as the theme list closes, while the
        // panel's search waits to be focused.
        let from_settings = self.settings_search_needs_focus
            || self.settings_focus.contains_focused(window, cx)
            || self.palette_from_settings;
        self.palette_from_settings = self.settings_open && from_settings;
        // The palette takes the keyboard, and a capture left listening behind
        // it would take the first key typed after it closes.
        self.cancel_rebind(cx);
        if let Some(current) = self.current_group().map(str::to_string) {
            self.collapsed_projects
                .retain(|folded| *folded != current && !projects::within(&current, folded));
        }
        let handle = cx.weak_entity();
        let palette = cx.new(|cx| Palette::new(mode, self, handle, window, cx));
        if let Some(first) = first {
            palette.update(cx, |palette, cx| palette.select_item(first, window, cx));
        }
        cx.subscribe_in(&palette, window, Self::on_palette_event)
            .detach();
        self.palette = Some(palette);
        self.refresh_system_color_watch(window, cx);
        cx.notify();
    }

    /// A palette opened before this profile's catalog arrived lists its
    /// objects once they do.
    pub(crate) fn catalog_landed(&mut self, id: &str, cx: &mut Context<Self>) {
        let (Some(palette), Some(profile)) = (self.palette.clone(), self.profile()) else {
            return;
        };
        if profile.id == id {
            palette.update(cx, |palette, cx| palette.catalog_changed(profile, cx));
        }
    }

    /// Waiting for a source's scan off the UI thread, with no list up meanwhile
    /// and so no preview left on screen. The note saying so comes down from
    /// wherever `note` put it, if nothing has said anything since.
    fn open_import_list_once_found(
        &mut self,
        source: theme::user::Source,
        side: Option<theme::Appearance>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let finding = crate::i18n::tf(
            "commands.finding_themes",
            &[("source_name", &(source.name()))],
        );
        self.note(finding.clone(), cx);
        let found = spawn_blocking(cx.background_executor(), move || source.found());
        cx.spawn_in(window, async move |workspace, cx| {
            found.await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                let notice = match workspace.profile_mut() {
                    Some(profile) => &mut profile.session.notice,
                    None => match &mut workspace.form {
                        Some(form) => &mut form.error,
                        None => &mut workspace.welcome_notice,
                    },
                };
                if notice.as_deref() == Some(finding.as_str()) {
                    *notice = None;
                }
                // Something else opened while the scan ran is left alone.
                if workspace.palette.is_none() {
                    let system = theme::Appearance::of_system(window.appearance());
                    let side = workspace.settings.list_side(side, system);
                    workspace.open_palette(PaletteMode::ImportTheme(source, side), window, cx);
                }
            });
        })
        .detach();
    }

    /// The palette is dismissed before its command runs, always. A command can
    /// open a tab, a form or a modal, and none of them can come up underneath
    /// an overlay that is still holding the keyboard.
    pub(crate) fn on_palette_event(
        &mut self,
        palette: &Entity<Palette>,
        event: &PaletteEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let PaletteEvent::Confirm {
            command: Command::ToggleProject(at),
            ..
        } = event
        {
            self.toggle_project(*at, cx);
            let collapsed = self.collapsed_projects.clone();
            palette.update(cx, |palette, cx| palette.set_collapsed(collapsed, cx));
            return;
        }
        let searching = matches!(palette.read(cx).mode(), PaletteMode::Search(_));
        let (command, scope) = match event {
            PaletteEvent::Back => {
                self.back_from_picker(window, cx);
                return;
            }
            PaletteEvent::Dismiss => {
                self.close_palette(window, cx);
                return;
            }
            PaletteEvent::Act { command, scope } => (command.clone(), *scope),
            PaletteEvent::Confirm {
                command,
                scope,
                label,
            } => {
                if searching && palette::remembered(*scope, command) {
                    let recent = (*scope, label.clone());
                    self.palette_recents.retain(|kept| *kept != recent);
                    self.palette_recents.insert(0, recent);
                    self.palette_recents.truncate(palette::RECENTS_KEPT);
                }
                (command.clone(), *scope)
            }
        };
        let from_settings = self.palette_from_settings;
        self.take_palette(true, window, cx);
        // The palette leaves out these rows while an import asks, but this
        // one may have opened before the import began asking.
        if self.pending_import.is_some() && palette::waits_for_import(scope, &command) {
            self.note(
                crate::i18n::t("palette.choose_where_the_imported_connections_go_first").into(),
                cx,
            );
            return;
        }
        // A workspace command must reveal its target. Theme and font pickers
        // stay over Settings and hand focus back to its search.
        if from_settings
            && searching
            && !matches!(
                command,
                Command::OpenSettings | Command::SelectTheme | Command::PickFont(_)
            )
        {
            self.drop_settings(window, cx);
            // Focus commands run before dialog_layer draws again. Only an
            // agent approval can sit beneath Settings, and it still owns focus.
            if self.dialog_in_front.get() == Some("settings") && self.front_approval_id().is_none()
            {
                self.dialog_in_front.set(None);
            }
        }
        self.palette_from_settings = from_settings && self.settings_open;
        let from_search = searching && self.form.is_none();
        if let Command::DuplicateConnection(index) = command {
            // The form is created only after the background Keychain read.
            self.duplicate_profile(index, from_search.then(|| palette.clone()), window, cx);
        } else {
            self.run_command(command, window, cx);
        }
        if from_search && let Some(form) = &mut self.form {
            // Keep the search, selection and scroll only for the lifetime of this form.
            form.return_palette = Some(palette.clone());
        }
        // Kept only for a list the command put up in the palette's place.
        if let Some(child) = &self.palette {
            child.update(cx, |child, cx| child.opened_from(palette.clone(), cx));
        } else {
            self.palette_from_settings = false;
        }
    }

    /// Restore a suspended palette if the workspace state it was built against
    /// still matches, refreshing its catalog objects if they landed meanwhile.
    pub(super) fn resume_palette(
        &mut self,
        palette: Entity<Palette>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !palette.read(cx).can_resume(self) {
            return false;
        }
        if let Some(profile) = self.profile() {
            palette.update(cx, |palette, cx| palette.catalog_changed(profile, cx));
        }
        self.palette = Some(palette);
        true
    }

    pub(super) fn back_from_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(parent) = self
            .palette
            .as_ref()
            .and_then(|child| child.read(cx).parent.clone())
        else {
            return false;
        };
        if !self.resume_palette(parent.clone(), cx) {
            return self.close_palette(window, cx);
        }
        self.end_theme_preview(window, cx);
        if matches!(
            parent.read(cx).mode(),
            PaletteMode::Theme(_) | PaletteMode::ImportTheme(..)
        ) {
            let base = *theme(cx);
            self.theme_before_preview = Some(base);
            let system = self.system_colors_preview(base);
            parent.update(cx, |palette, cx| {
                palette.set_theme_previews(base, system, window, cx)
            });
        }
        self.refresh_system_color_watch(window, cx);
        cx.notify();
        true
    }

    /// Take the palette down and hand the keyboard back.
    ///
    /// Handing it back is the whole job. The palette's search field is what had
    /// focus, and it goes with the palette — leaving the window focused on
    /// nothing, with no dispatch path, and every binding dead until something
    /// is clicked. Including the one that would reopen the palette.
    ///
    /// Every way out routes through here for that reason: `escape`, the same
    /// stroke again, a click outside, and confirming a row.
    pub(crate) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.take_palette(false, window, cx)
    }

    /// A palette opened from the settings panel hands the keyboard back to
    /// its search when it is dismissed, and when a setting is picked from it.
    /// Any other row confirmed there puts focus where its command wants it --
    /// a table opened, a new query tab -- and the panel taking it back would
    /// leave that dead.
    fn take_palette(
        &mut self,
        confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(palette) = self.palette.take() else {
            return false;
        };
        // Once the confirmed row has run, which may be what keeps the watch.
        cx.defer_in(window, |workspace, window, cx| {
            workspace.refresh_system_color_watch(window, cx);
        });
        let mode = palette.read(cx).mode();
        let picks_setting = matches!(
            mode,
            PaletteMode::Theme(_)
                | PaletteMode::ImportTheme(..)
                | PaletteMode::NameTheme(_)
                | PaletteMode::LinkPalette
                | PaletteMode::Language
                | PaletteMode::Font(_)
        );
        self.end_theme_preview(window, cx);
        let to_settings = std::mem::take(&mut self.palette_from_settings)
            && self.settings_open
            && (picks_setting || !confirmed);
        if let Some(form) = self.form.as_mut() {
            form.needs_focus = Some(match mode {
                PaletteMode::K8s(K8sPicker::Context) => form.k8s_context.clone(),
                PaletteMode::K8s(K8sPicker::Namespace) => form.k8s_namespace.clone(),
                PaletteMode::K8s(K8sPicker::Resource) => {
                    if confirmed {
                        form.k8s_port.clone()
                    } else {
                        form.k8s_resource.clone()
                    }
                }
                _ => form.lead_field(),
            });
        } else if to_settings {
            self.settings_search_needs_focus = true;
        } else {
            self.refocus_front();
        }
        cx.notify();
        true
    }

    /// `cmd+,` and the titlebar's gear: open settings, or put them away.
    pub(crate) fn open_settings(
        &mut self,
        _: &OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.close_settings(window, cx) {
            self.show_settings(window, cx);
        }
    }

    pub(crate) fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            // Seeded on the way in rather than at startup: the opacity is
            // restored from disk well after the workspace is built, and this
            // is the only moment the field is about to be looked at.
            let percent = opacity_percent(theme::theme(cx).opacity).to_string();
            self.opacity_input
                .update(cx, |input, cx| input.set_value(percent, window, cx));
            self.settings_open = true;
        } else {
            self.settings_search_needs_focus = true;
        }
        cx.notify();
    }

    pub(crate) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.settings_open {
            return false;
        }
        self.drop_settings(window, cx);
        cx.notify();
        true
    }

    /// Takes the panel down without handing the keyboard anywhere, for a
    /// caller putting something else in front that takes it.
    pub(crate) fn drop_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Backing out of the panel is not a way to set the opacity: the field
        // leaves the tree on the next frame, which blurs it, and a blur
        // commits. Put the live value back first so that commit is a no-op --
        // otherwise escaping out of a half-typed `5` on the way to `50` leaves
        // the window at 5 percent's clamp.
        let percent = opacity_percent(theme::theme(cx).opacity).to_string();
        self.opacity_input
            .update(cx, |input, cx| input.set_value(percent, window, cx));
        self.shortcut_cursor = None;
        self.shortcut_error = None;
        self.settings_open = false;
        self.settings_search_needs_focus = false;
        self.rebinding = None;
        if matches!(self.custom_limit, Some((LimitTarget::Default, _))) {
            self.custom_limit = None;
        }
        self.clear_settings_search(window, cx);
    }

    pub(crate) fn set_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_tab = tab;
        self.rebinding = None;
        self.clear_settings_search(window, cx);
        self.shortcut_cursor = None;
        self.shortcut_error = None;
        self.settings_list.reset(0);
        cx.notify();
    }

    /// Empties the settings search, saying whether there was anything in it.
    pub(crate) fn clear_settings_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let typed = !self.settings_search.read(cx).value().is_empty();
        if typed {
            // `set_value` does not report a change, so the matches go by hand.
            self.settings_search
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.settings_matches = None;
            self.shortcut_cursor = None;
            self.shortcut_error = None;
            self.settings_list.reset(0);
            cx.notify();
        }
        typed
    }

    /// Filters the rows once per keystroke, never per frame. A capture in
    /// progress is called off: its row may be about to be filtered away.
    pub(crate) fn search_settings(&mut self, cx: &mut Context<Self>) {
        self.refilter_settings(cx);
        self.rebinding = None;
        self.shortcut_cursor = None;
        self.shortcut_error = None;
        self.settings_list.reset(0);
        cx.notify();
    }

    /// Run again whenever a chord changes: the search matches the chords bound
    /// today, not the ones bound when it was typed.
    fn refilter_settings(&mut self, cx: &mut Context<Self>) {
        let typed = self.settings_search.read(cx).value();
        self.settings_matches = (!typed.trim().is_empty())
            .then(|| filter_settings(&typed, &self.settings.custom_keybindings));
    }

    /// Put a row into "press a key" mode. Only one at a time -- starting a
    /// new capture always replaces whatever was mid-capture before it. The
    /// keystroke itself arrives at the interceptor `Workspace::new` installs,
    /// not here.
    ///
    /// The panel takes focus: a click on Edit leaves it wherever it was, and
    /// the interceptor reads focus outside the panel as a click elsewhere.
    pub(crate) fn start_rebind(
        &mut self,
        id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.shortcut_cursor = None;
        self.shortcut_error = None;
        self.rebinding = Some(Rebinding {
            id,
            prefix: String::new(),
            held_key: None,
        });
        self.settings_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_rebind(&mut self, cx: &mut Context<Self>) {
        if self.rebinding.take().is_some() {
            cx.notify();
        }
    }

    /// The keystroke captured for `id`. Refuses on conflict rather than
    /// stealing the chord from whoever already has it, per the Keybindings
    /// tab's whole premise: `keybindings::conflict` is the single source of
    /// truth both here and in the row that shows what's currently bound.
    pub(crate) fn apply_rebind(&mut self, id: &'static str, chord: String, cx: &mut Context<Self>) {
        self.rebinding = None;
        let context = keybindings::available_registry()
            .find(|spec| spec.id == id)
            .and_then(|spec| spec.context);
        if !self.save_keybinding(id, Some(&chord), context, cx) {
            return;
        }
        let bindings = &self.settings.custom_keybindings;
        let shorter = chord.match_indices(' ').find_map(|(end, _)| {
            let prefix = &chord[..end];
            keybindings::conflict(prefix, context, id, bindings).map(|owner| (prefix, owner))
        });
        let message = if let Some((prefix, owner)) = shorter {
            crate::i18n::tf(
                "commands.bound_to_uses_and_may_block_this",
                &[("chord", &chord), ("owner", &owner), ("prefix", &prefix)],
            )
        } else if keybindings::is_prefix(&chord, bindings) {
            crate::i18n::tf(
                "commands.bound_to_this_may_block_longer_shortcuts",
                &[("chord", &chord)],
            )
        } else {
            crate::i18n::tf("commands.bound_to", &[("chord", &chord)])
        };
        self.note(message, cx);
    }

    /// Drop `id`'s override and fall back to its shipped default(s).
    pub(crate) fn reset_keybinding(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if self.settings.custom_keybindings.contains_key(id)
            && self.save_keybinding(id, None, None, cx)
        {
            self.note(crate::i18n::t("commands.reset_to_default").into(), cx);
        }
    }

    fn save_keybinding(
        &mut self,
        id: &str,
        chord: Option<&str>,
        context: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        fn save_failed() -> &'static str {
            crate::i18n::t("commands.save_failed")
        }
        // A protected profile store skips writes. Never advertise a shortcut
        // that will silently revert on the next launch.
        if self.store_unreadable {
            self.shortcut_error =
                Some(crate::i18n::t("commands.cannot_save_shortcuts_in_this_session").into());
            self.note(
                crate::i18n::t("commands.could_not_save_the_shortcut_because_profiles").into(),
                cx,
            );
            return false;
        }
        // Another process may have edited or reset an unrelated shortcut
        // since launch. Check conflicts and edit one action under the same
        // lock as the write, then activate exactly the map that was saved.
        let mut conflict = None;
        let result = self.remember_profiles_after(
            |_, bindings| {
                if let Some(chord) = chord {
                    if let Some(owner) = keybindings::conflict(chord, context, id, bindings) {
                        conflict = Some(owner);
                        return Err(crate::i18n::tf(
                            "commands.is_already_bound_to",
                            &[("chord", &chord), ("owner", &owner)],
                        ));
                    }
                    bindings.insert(id.to_owned(), chord.to_owned());
                } else {
                    bindings.remove(id);
                }
                Ok(bindings.clone())
            },
            cx,
        );
        self.settings.custom_keybindings = match result {
            Ok(bindings) => bindings,
            Err(message) => {
                // The workspace notice can sit behind Settings.
                self.shortcut_error = Some(match conflict {
                    Some(owner) => {
                        crate::i18n::tf("commands.already_used_by", &[("owner", &owner)])
                    }
                    None => save_failed().into(),
                });
                self.note(message, cx);
                return false;
            }
        };
        self.shortcut_cursor = None;
        self.shortcut_error = None;
        keybindings::rebind(&self.settings.custom_keybindings, cx);
        // AppKit reads key equivalents when the menu is installed.
        cx.set_menus(crate::app_menus(self.menu_imports_rows));
        self.refilter_settings(cx);
        cx.notify();
        true
    }

    /// Every row runs through the method its button or keystroke already calls.
    /// The palette is another way in, never a second implementation.
    pub(crate) fn run_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            Command::OpenObject(target) => self.open_explorer_target(target, window, cx),
            Command::OpenQuery(name) => self.open_saved_query(name, window, cx),
            Command::OpenFile(path) => self.open_listed_file(path, window, cx),
            Command::MoveSavedQueries => self.pick_queries_folder(window, cx),
            Command::OpenScratch => self.open_scratch_query(window, cx),
            Command::NewQuery => self.new_query(&NewQuery, window, cx),
            Command::ServerReport {
                profile,
                generation,
                report,
            } => {
                if self.profile().is_some_and(|current| {
                    current.id == profile && current.generation == generation
                }) {
                    self.open_server_report(&profile, report, window, cx);
                }
            }
            Command::RunQuery => self.run_query(&RunQuery, window, cx),
            Command::ExplainQuery(mode) => self.explain_query(&ExplainQuery { mode }, window, cx),
            Command::NewDashboard => self.open_board(String::new(), window, cx),
            Command::SavedDashboards => self.open_board_library(window, cx),
            Command::FormatQuery => self.format_query(&FormatQuery, window, cx),
            Command::ShowPlan(showing) => self.show_plan(showing, cx),
            Command::SaveQuery => self.save_query(&SaveQuery, window, cx),
            Command::SaveQueryAs => self.save_query_as(&crate::actions::SaveQueryAs, window, cx),
            Command::PickQueryToDelete => self.open_palette(PaletteMode::DeleteQuery, window, cx),
            Command::DeleteQuery(name) => self.ask_delete_saved_query(name, cx),
            Command::QueryHistory => {
                self.open_palette(PaletteMode::Search(Scope::History), window, cx)
            }
            Command::RecallStatement(sql) => self.recall_statement(sql.to_string(), window, cx),
            Command::ShowStructure(structure) => self.show_structure(structure, window, cx),
            Command::ToggleKeyTree(enabled) => self.toggle_key_tree(enabled, window, cx),
            Command::ShowDiagram {
                database,
                schema,
                centre,
            } => self.open_diagram(database, schema, centre, window, cx),
            Command::RefreshRelation(id) => self.refresh_relation(id, cx),
            Command::CountRows(id) => self.count_rows(id, cx),
            Command::NextPage => self.turn_page(true, cx),
            Command::PreviousPage => self.turn_page(false, cx),
            Command::FilterRows => self.focus_filter(window, cx),
            Command::ClearFilter => self.clear_filter(&ClearFilter, window, cx),
            Command::NewRow => self.new_row(&NewRow, window, cx),
            Command::ImportRows => self.import_rows(&ImportRows, window, cx),
            Command::ImportRowsFromClipboard => {
                self.import_rows_from_clipboard(&ImportRowsFromClipboard, window, cx)
            }
            Command::CloseObject(id) => self.ask_before_close(Tab::Object(id), window, cx),
            Command::CloseAllTabs => self.close_all_tabs(&CloseAllTabs, window, cx),
            Command::SetNull => self.set_null(&SetNull, window, cx),
            Command::SetEmpty => self.set_empty(&SetEmpty, window, cx),
            Command::SetDefault => self.set_default(&SetDefault, window, cx),
            Command::RevertCell => self.revert_cell(&RevertCell, window, cx),
            Command::DeleteRow => self.delete_row(&DeleteRow, window, cx),
            Command::ApplyEdits => self.apply_edits(&ApplyEdits, window, cx),
            Command::DiscardEdits => self.discard_edits(&DiscardEdits, window, cx),
            Command::NextEdit => self.next_edit(&NextEdit, window, cx),
            Command::PreviousEdit => self.previous_edit(&PreviousEdit, window, cx),
            Command::ExportResults => {
                let format = self.effective_export_format(cx);
                self.export_results(format, cx)
            }
            Command::SetExportFormat(format) => self.set_export_format(format, cx),
            Command::CsvExportOptions => self.open_csv_options(window, cx),
            Command::ExportDiagram(file) => self.export_front_diagram(file, cx),
            Command::CopyDiagramMermaid => self.copy_front_diagram_mermaid(cx),
            Command::CancelExport => self.cancel_export(cx),
            Command::CopyRow => self.copy_row(&CopyRow, window, cx),
            Command::CopyResults(format) => {
                let format = format.unwrap_or_else(|| self.export_format());
                self.copy_results_as(format, cx)
            }
            Command::SwitchProfile(index) => self.activate(index, cx),
            Command::SwitchConnection => self.open_connections(window, cx),
            Command::ShowSsmCleanup => self.show_pending_cleanup(window, cx),
            Command::Disconnect => self.disconnect(&Disconnect, window, cx),
            Command::ToggleProject(at) => self.toggle_project(at, cx),
            Command::SetProjectViewMode(at, mode) => self.set_project_view_mode(at, mode, cx),
            Command::SetProjectListing(at, scope) => self.set_project_listing(at, scope, cx),
            Command::EditConnection(index) => self.edit_profile(index, window, cx),
            Command::DuplicateConnection(index) => self.duplicate_profile(index, None, window, cx),
            Command::ShowToAgents(index) => self.open_agent_visibility(index, cx),
            Command::HideFromAgents(index) => {
                // Resolved to the id before anything else, as the dialog does.
                if let Some(id) = self.profiles.get(index).map(|profile| profile.id.clone()) {
                    self.set_agent_visible(&id, false, cx);
                }
            }
            Command::TurnOnAgentAccess => self.turn_on_agent_access(cx),
            Command::DisconnectAgents => self.disconnect_agents(cx),
            Command::CopyAgentRegistration => match std::env::current_exe() {
                Ok(executable) => match crate::agent::shim::registration_line(
                    &executable,
                    crate::agent::shim::appimage_path().as_deref(),
                    std::env::var("DBDELVE_VARIANT").ok().as_deref(),
                ) {
                    Some(line) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(line));
                        self.note(
                            crate::i18n::t("commands.copied_the_claude_code_registration_line")
                                .into(),
                            cx,
                        );
                    }
                    None => self.note(
                        crate::i18n::t("commands.the_path_of_this_dbdelve_is_not").into(),
                        cx,
                    ),
                },
                Err(error) => self.note(
                    crate::i18n::tf(
                        "commands.the_path_of_this_dbdelve_could_not",
                        &[("error", &error)],
                    ),
                    cx,
                ),
            },
            Command::ChooseProject(index) => {
                self.open_palette(PaletteMode::MoveToProject(index), window, cx)
            }
            Command::MoveToProject(index, project) => {
                self.move_to_project(index, project.as_deref(), cx)
            }
            Command::ChooseParentProject(at) => {
                self.open_palette(PaletteMode::NestProject(at), window, cx)
            }
            Command::Confirm(target) => self.open_palette(PaletteMode::Confirm(target), window, cx),
            Command::RemoveConnection(index) => self.remove_profile(index, window, cx),
            Command::RemoveUnavailable(at) => self.remove_unavailable(at, cx),
            Command::NewConnectionIn(project) => self.new_connection_in(project, window, cx),
            Command::PickProject(verb) => {
                self.open_palette(PaletteMode::Projects(verb), window, cx)
            }
            Command::NameProject(at) => self.open_palette(PaletteMode::NameProject(at), window, cx),
            Command::NameProjectIn(at) => {
                self.open_palette(PaletteMode::NameProjectIn(at), window, cx)
            }
            Command::CreateProject(name) => self.create_project(name, cx),
            Command::RenameProject(old, name) => self.rename_project(&old, name, cx),
            Command::DeleteProject(name) => self.remove_project(&name, cx),
            Command::NextProfile => self.cycle_profile(1, cx),
            Command::PreviousProfile => self.cycle_profile(-1, cx),
            Command::NewConnection => self.open_connection_form(&NewConnection, window, cx),
            Command::NewProject => self.new_project(&NewProject, window, cx),
            Command::ImportConnections(source) => self.import_connections(source, window, cx),
            Command::ImportFromStable => self.import_from_stable(cx),
            Command::RefreshConnection => {
                self.clear_notice();
                self.refresh_schema(cx);
            }
            Command::Reconnect => {
                if let Some(index) = self.active {
                    self.reconnect(index, cx);
                }
            }
            Command::SelectTheme => self.select_theme(&SelectTheme, window, cx),
            Command::SelectLanguage => self.open_palette(PaletteMode::Language, window, cx),
            Command::SetLanguage(language) => self.set_language(language, window, cx),
            Command::SelectDatabase => self.select_database(&SelectDatabase, window, cx),
            Command::FilterDatabases => {
                if let Some(profile) = self.profile().map(|profile| profile.id.clone()) {
                    self.open_filter_picker(&profile, window, cx);
                }
            }
            Command::FilterTables => {
                if let (Some(profile), Some(scope)) = (
                    self.profile().map(|profile| profile.id.clone()),
                    self.front_table_scope(),
                ) {
                    self.open_table_picker(scope, &profile, window, cx);
                }
            }
            Command::SetDatabase(name) => _ = self.set_database(name, window, cx),
            Command::SetTarget(target) => {
                if let Some(form) = &mut self.form {
                    form.set_target(target);
                }
                cx.notify();
            }
            Command::SetK8s(choice) => match choice {
                K8sChoice::Context(context) => self.pick_k8s_context(context, window, cx),
                K8sChoice::Namespace(namespace) => self.pick_k8s_namespace(namespace, window, cx),
                K8sChoice::Resource { name, port } => {
                    self.pick_k8s_resource(name, port, window, cx)
                }
            },
            Command::SelectSchema => self.select_schema(window, cx),
            Command::SetSchema(name) => _ = self.set_schema(name, cx),
            Command::DatabaseTool(tool) => self.run_database_tool(tool, None, window, cx),
            Command::PickSchemaToExport => self.pick_schema_to_export(window, cx),
            Command::ExportSchema(database, name) => self.open_schema_export(database, name, cx),
            Command::MatchSystemColors => self.match_system_colors(window, cx),
            // The row holds the theme as the list opened on it; a file
            // rewritten since must not be put back on screen and kept there.
            Command::SetTheme(side, theme) => {
                let theme = theme::user::current(*theme);
                match side.filter(|side| theme.appearance != *side) {
                    // Its file changed side since the list opened: filed
                    // under this one it would be worn on the wrong side.
                    Some(side) => self.note(
                        crate::i18n::tf(
                            "commands.is_no_longer_a",
                            &[
                                ("theme_name", &theme.name),
                                ("value2", &(side.theme_label().to_lowercase())),
                            ],
                        ),
                        cx,
                    ),
                    None => self.set_theme(side, theme, window, cx),
                }
            }
            Command::BrowseThemes(source, side) => {
                self.open_palette(PaletteMode::ImportTheme(source, side), window, cx)
            }
            Command::NameTheme(file) => {
                self.open_palette(PaletteMode::NameTheme(file.name), window, cx);
                if let Some(palette) = &self.palette {
                    palette.update(cx, |palette, _| palette.rename_file = Some(file));
                }
            }
            Command::RenameTheme(file, name) => self.rename_theme(file, name, window, cx),
            Command::LinkPalette => self.open_palette(PaletteMode::LinkPalette, window, cx),
            Command::OpenThemesFolder => match theme::user::directory() {
                Ok(path) => cx.open_with_system(&path),
                Err(message) => self.note(message, cx),
            },
            Command::AddTheme(how) => self.add_theme(how, window, cx),
            Command::RemoveTheme(file) => self.remove_theme(file, window, cx),
            Command::ImportTheme(source, index, side) => {
                self.import_theme(source, index, side, window, cx)
            }
            Command::PickFont(slot) => self.open_palette(PaletteMode::Font(slot), window, cx),
            Command::SetFont(slot, family) => self.set_font(slot, family, cx),
            Command::ToggleSidebar => self.toggle_sidebar(&ToggleSidebar, window, cx),
            Command::ToggleAgentPanel => self.toggle_chat(&ToggleAgentPanel, window, cx),
            Command::FocusSidebar => self.focus_sidebar(&FocusSidebar, window, cx),
            Command::ExpandAllSchemas => self.expand_all_schemas(&ExpandAllSchemas, window, cx),
            Command::CollapseAllSchemas => {
                self.collapse_all_schemas(&CollapseAllSchemas, window, cx)
            }
            Command::ToggleResultsFocus => {
                self.toggle_results_focus(&ToggleResultsFocus, window, cx)
            }
            Command::ToggleSplit => self.toggle_split(&ToggleSplit, window, cx),
            Command::SplitRight => self.split_right(&SplitRight, window, cx),
            Command::SplitLeft => self.split_left(&SplitLeft, window, cx),
            Command::SplitUp => self.split_up(&SplitUp, window, cx),
            Command::SplitDown => self.split_down(&SplitDown, window, cx),
            Command::FocusPane(side) => self.focus_direction(side, window, cx),
            Command::HidePane => self.hide_pane(&HidePane, window, cx),
            Command::ToggleResults => self.toggle_results(&ToggleResults, window, cx),
            Command::ToggleRowPanel => self.toggle_row_panel(&ToggleRowPanel, window, cx),
            Command::ToggleRowEdit => self.toggle_row_edit(&ToggleRowEdit, window, cx),
            Command::ShowResults(view) => self.set_result_view(view, window, cx),
            // Explicit, because the palette still holds focus here and would
            // read as the chrome.
            Command::ResetEditorZoom => self.set_zoom(FontSlot::Editor, 100, cx),
            Command::OpenSettings => self.show_settings(window, cx),
            Command::OpenDataFiles => self.pick_data_files(window, cx),
            Command::OpenSqlFiles => self.pick_sql_files(window, cx),
            Command::GoToColumn => self.go_to_column(&GoToColumn, window, cx),
            Command::RevealColumn(col) => self.reveal_column(col, window, cx),
            Command::CancelQuery => self.cancel_query(&CancelQuery, window, cx),
            Command::CycleMode => self.cycle_mode(&CycleMode, window, cx),
            Command::SetMode(mode) => self.choose_mode(&SetMode { mode }, window, cx),
            Command::ResetConfirmations => {
                self.reset_confirmations(&ResetConfirmations, window, cx)
            }
            Command::OpenLogsFolder => self.open_logs_folder(&OpenLogsFolder, window, cx),
            Command::CopyDiagnostics => self.copy_diagnostics(&CopyDiagnostics, window, cx),
            Command::CheckForUpdates => self.check_now(&CheckForUpdates, window, cx),
            Command::About => self.show_about(&About, window, cx),
            Command::HideColumn => self.hide_column(&HideColumn, window, cx),
            Command::TogglePinColumn => self.toggle_pin_column(&TogglePinColumn, window, cx),
            Command::ShowAllColumns => self.show_all_columns(&ShowAllColumns, window, cx),
            Command::SortActiveColumn => self.sort_active_column(&SortActiveColumn, window, cx),
            Command::CopyRows(kind) => self.copy_rows(&CopyRows { kind }, window, cx),
            Command::CopyDdl => {
                let front = self.profile().and_then(|profile| {
                    let tab = profile.session.active_object()?;
                    match tab.kind? {
                        ObjectKind::Relation(kind) => Some((
                            tab.database.clone(),
                            tab.schema.clone(),
                            tab.name.clone(),
                            kind,
                        )),
                        ObjectKind::Routine(_) | ObjectKind::Sequence => None,
                    }
                });
                if let Some((database, schema, relation, kind)) = front {
                    self.copy_ddl(database, schema, relation, kind, cx);
                }
            }
            Command::CopyText(text) => {
                views::copy_to_clipboard(ClipboardItem::new_string(text), cx)
            }
            Command::NodeAction(node, action) => self.run_node_action(&node, action, window, cx),
            Command::SelectionAction(action) => self.run_selection_action(action, window, cx),
            Command::SetViewSorting(client) => self.set_view_sorting(client, window, cx),
            Command::SetEditMode(mode) => self.set_edit_mode(mode, cx),
            Command::PreviewForeignKey => self.preview_foreign_key(cx),
            Command::FollowForeignKey => self.follow_foreign_key(&FollowForeignKey, window, cx),
            // The button only adds the bar, and the pointer that pressed it
            // goes on to click into it; the keyboard has to be put there.
            Command::AddFilter => {
                self.add_filter(&AddFilter, window, cx);
                self.focus_filter(window, cx);
            }
            Command::ToggleNextJoin => self.toggle_next_join(&ToggleNextJoin, window, cx),
            Command::ShowReferences => self.show_references(&ShowReferences, window, cx),
            Command::OpenReference(source, index) => {
                self.open_listed_reference(&source, index, window, cx)
            }
            Command::SetImportProject(project) => {
                self.set_import_project(project);
                cx.notify();
            }
            Command::PickRowLimit => self.open_palette(PaletteMode::RowLimit, window, cx),
            Command::SetRowLimit(rows) => {
                match self
                    .profile()
                    .and_then(|profile| crate::palette::row_limit_target(&profile.session))
                {
                    Some((LimitTarget::Query(_), _)) => {
                        self.set_query_limit(&SetQueryLimit { rows }, window, cx)
                    }
                    Some((LimitTarget::Relation(_), _)) => {
                        self.set_row_limit(&SetRowLimit { rows }, window, cx)
                    }
                    Some((LimitTarget::Board(revision), _)) => {
                        self.choose_board_limit(revision, rows, cx)
                    }
                    Some((LimitTarget::Default, _)) | None => {}
                }
            }
            Command::CustomRowLimit => {
                if let Some((target, _)) = self
                    .profile()
                    .and_then(|profile| crate::palette::row_limit_target(&profile.session))
                {
                    self.custom_row_limit(&CustomRowLimit { target }, window, cx);
                }
            }
            Command::MoveTabLeft => self.move_tab(-1, cx),
            Command::MoveTabRight => self.move_tab(1, cx),
            Command::NextResult => self.next_result(&NextResult, window, cx),
            Command::PreviousResult => self.previous_result(&PreviousResult, window, cx),
            Command::ToggleMessages => self.toggle_messages(&ShowMessages, window, cx),
            Command::CopyPlan => self.copy_plan(cx),
            Command::ShowStructureSection(section) => self.show_structure_section(section, cx),
            Command::DownloadUpdate(url) => cx.open_url(&url),
            Command::InstallUpdate => self.install_update(cx),
            Command::RestartIntoUpdate(installed) => {
                self.leave(Leaving::Restart(Some(installed)), cx)
            }
        }
    }

    pub(crate) fn refresh_k8s_palette(&mut self, cx: &mut Context<Self>) {
        let Some(palette) = self.palette.clone() else {
            return;
        };
        let is_k8s = matches!(palette.read(cx).mode(), PaletteMode::K8s(_));
        if is_k8s {
            palette.update(cx, |palette, cx| palette.k8s_changed(self, cx));
        }
    }
}
