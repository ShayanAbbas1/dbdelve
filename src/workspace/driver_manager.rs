//! A download belongs to the workspace, so closing a form never loses its
//! progress and a second form cannot start it again.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use super::*;
use crate::drivers;
use crate::store::driver_migrations;

pub(super) struct DriverRestore {
    candidates: driver_migrations::Candidates,
    active: Option<String>,
}

impl DriverRestore {
    // Capture the generation only after the ordinary startup connect
    // encountered the missing driver. An environment override or a file
    // opened on launch may already have changed the profile in front.
    pub(super) fn resume(&self, workspace: &Workspace) -> Option<(String, u64)> {
        let profile = workspace.profile()?;
        let id = workspace.missing_driver(profile.config.target())?;
        (self.active.as_ref() == Some(&profile.id)
            && self.candidates.get(id)?.contains(&profile.id)
            && workspace.form.is_none()
            && matches!(profile.state, ProfileState::Idle))
        .then(|| (profile.id.clone(), profile.generation))
    }
}

#[derive(Default)]
pub(super) struct DriverManager {
    // A render must never hit the filesystem. The executable is verified
    // separately when a connection actually launches it.
    // A job finishing or another window activation supersedes an older
    // availability check, even when both checks started from the same list.
    revision: u64,
    installed: HashMap<&'static str, Option<(u64, u64)>>,
    needed: Vec<(&'static str, &'static str)>,
    removed: std::collections::BTreeSet<&'static str>,
    busy: HashMap<&'static str, Job>,
    errors: HashMap<&'static str, String>,
}

#[derive(Clone)]
enum Job {
    Install(Arc<AtomicU8>),
    Migrate(fn(&str) -> Result<(), String>),
    Reconcile,
    Remove,
}

impl Job {
    fn label(&self) -> String {
        match self {
            Self::Install(percent) => match percent.load(Ordering::Relaxed) {
                0 => crate::i18n::t("driver_manager.installing").into(),
                100 => crate::i18n::t("driver_manager.verifying").into(),
                n => format!("{n}%"),
            },
            Self::Migrate(_) => crate::i18n::t("driver_manager.installing").into(),
            Self::Reconcile => crate::i18n::t("driver_manager.updating").into(),
            Self::Remove => crate::i18n::t("driver_manager.removing").into(),
        }
    }
}

impl DriverManager {
    pub(super) fn discover() -> Self {
        let mut manager = Self::default();
        for id in Engine::ALL.into_iter().filter_map(Engine::driver_id) {
            if drivers::installed(id) {
                manager.installed.insert(id, drivers::details(id));
            }
        }
        manager
    }

    fn adopt(&mut self, revision: u64, mut found: Self) -> bool {
        if self.revision != revision {
            return false;
        }
        // Let each local job publish its own result. A scan can see the
        // new file before its completion callback has handled the action.
        for &id in self.busy.keys() {
            if let Some(details) = self.installed.get(id) {
                found.installed.insert(id, *details);
            } else {
                found.installed.remove(id);
            }
        }
        if self.installed == found.installed {
            return false;
        }
        // Keep failures the user can still act on. A different installation
        // replacing the failed one makes the old error irrelevant.
        self.errors
            .retain(|id, _| self.installed.get(id) == found.installed.get(id));
        self.installed = found.installed;
        true
    }

    pub(super) fn missing(&self, target: Target) -> Option<&'static str> {
        target.driver_id().filter(|id| {
            !matches!(self.installed.get(id), Some(Some(_)))
                || matches!(self.busy.get(id), Some(Job::Remove))
        })
    }

    fn ready_drivers(&self) -> Vec<(&'static str, (u64, u64))> {
        self.installed
            .iter()
            .filter_map(|(&id, &details)| details.map(|details| (id, details)))
            .collect()
    }

    fn description(&self, id: &str) -> String {
        let error = self.errors.get(id);
        match self.installed.get(id) {
            Some(Some((_, size))) => {
                let installed = crate::i18n::tf(
                    "driver_manager.installed",
                    &[("human_bytes_size", &(human_bytes(*size)))],
                );
                match error {
                    Some(message) => format!("{installed} · {message}"),
                    None => installed,
                }
            }
            Some(None) => error.cloned().unwrap_or_else(|| {
                crate::i18n::t("driver_manager.installation_needs_repair").into()
            }),
            None => error
                .cloned()
                .unwrap_or_else(|| crate::i18n::t("driver_manager.available_to_install").into()),
        }
    }
}

impl Workspace {
    pub(crate) fn missing_driver(&self, target: Target) -> Option<&'static str> {
        self.driver_manager.missing(target)
    }

    // Another window can install, repair or remove a driver. Refresh only
    // the hints, never start a connection or download on an activation.
    pub(super) fn refresh_installed_drivers(&mut self, cx: &mut Context<Self>) {
        if !Engine::ALL
            .into_iter()
            .any(|engine| engine.driver_id().is_some())
        {
            return;
        }
        self.driver_manager.revision += 1;
        let revision = self.driver_manager.revision;
        let scan = spawn_blocking(cx.background_executor(), DriverManager::discover);
        cx.spawn(async move |workspace, cx| {
            let found = scan.await;
            _ = workspace.update(cx, |workspace, cx| {
                if workspace.driver_manager.adopt(revision, found) {
                    workspace.refresh_driver_setup();
                    workspace.rebuild_connections(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn saved_drivers(&self, imported: bool) -> DriverRestore {
        // Include empty entries: first run with no profiles still establishes
        // a baseline. Drivers still linked into this build have no entry yet.
        let mut candidates = driver_migrations::Candidates::new();
        for id in Engine::ALL.into_iter().filter_map(Engine::driver_id) {
            candidates.entry(id).or_default();
        }
        if !imported && !self.settings.driver_setup_dismissed {
            for profile in &self.profiles {
                if let Some(id) = self.missing_driver(profile.config.target()) {
                    candidates.entry(id).or_default().insert(profile.id.clone());
                }
            }
        }
        DriverRestore {
            candidates,
            active: self.profile().map(|profile| profile.id.clone()),
        }
    }

    pub(super) fn migrate_saved_drivers(
        &mut self,
        restore: DriverRestore,
        ensure: fn(&str) -> Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        if restore.candidates.is_empty() {
            return;
        }
        let resume = restore.resume(self);
        let plan = spawn_blocking(cx.background_executor(), move || {
            driver_migrations::plan(restore.candidates)
        });
        cx.spawn(async move |workspace, cx| {
            let plan = match plan.await {
                Ok(plan) => plan,
                Err(error) => {
                    tracing::warn!("Could not check saved connection driver upgrades: {error}");
                    return;
                }
            };
            _ = workspace.update(cx, |workspace, cx| {
                workspace.driver_manager.removed.extend(plan.removed);
                if !workspace.settings.driver_setup_dismissed {
                    for (id, saved) in plan.pending {
                        if !workspace.driver_manager.removed.contains(id)
                            && workspace.profiles.iter().any(|profile| {
                                saved.contains(&profile.id)
                                    && workspace.missing_driver(profile.config.target()) == Some(id)
                            })
                        {
                            let resume = resume
                                .as_ref()
                                .filter(|(profile, _)| saved.contains(profile))
                                .cloned();
                            workspace.change_driver(id, Job::Migrate(ensure), resume, cx);
                        }
                    }
                }
                workspace.refresh_driver_setup();
                cx.notify();
            });
        })
        .detach();
    }

    // Restore, import, saving profiles and completing a download can change
    // this list. An editor repaint should never walk every saved profile.
    pub(super) fn refresh_driver_setup(&mut self) {
        self.driver_manager.needed.clear();
        if !self.settings.driver_setup_dismissed {
            for saved in &self.profiles {
                let target = saved.config.target();
                if let Some(id) = self.missing_driver(target)
                    && !self.driver_manager.removed.contains(id)
                    && !self
                        .driver_manager
                        .needed
                        .iter()
                        .any(|&(other, _)| other == id)
                {
                    self.driver_manager.needed.push((id, target.engine.label()));
                }
            }
        }
    }

    fn leave_driver_button(&mut self) {
        // The button disappears on success. Hand the keyboard back now,
        // since a user can be typing elsewhere by the time that happens.
        if let Some(form) = &mut self.form {
            if form.needs_focus.is_none() {
                form.needs_focus = Some(form.name.clone());
            }
        } else if self.settings_open {
            self.settings_search_needs_focus = true;
        } else {
            self.refocus_front();
        }
    }

    // External installers can skip the updater. Check the installed inventory
    // against this app release even when no saved profile uses a driver.
    // Missing drivers belong to saved-profile migration or an explicit install.
    pub(super) fn reconcile_installed_drivers(&self, cx: &mut Context<Self>) {
        let mut installed = self.driver_manager.ready_drivers();
        if installed.is_empty() {
            return;
        }
        let scan = spawn_blocking(cx.background_executor(), move || {
            installed.retain(|(id, _)| drivers::needs_refresh(id));
            installed
        });
        cx.spawn(async move |workspace, cx| {
            let pending = scan.await;
            _ = workspace.update(cx, |workspace, cx| {
                for (id, details) in pending {
                    // The user may have removed or replaced it during the scan.
                    if workspace.driver_manager.installed.get(id) == Some(&Some(details)) {
                        workspace.change_driver(id, Job::Reconcile, None, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn can_resume_driver(&self, id: &str, profile_id: &str, generation: u64) -> bool {
        self.form.is_none()
            && self.profile().is_some_and(|profile| {
                profile.id == profile_id
                    && profile.generation == generation
                    && profile.config.target().driver_id() == Some(id)
            })
    }

    fn change_driver(
        &mut self,
        id: &'static str,
        job: Job,
        resume: Option<(String, u64)>,
        cx: &mut Context<Self>,
    ) {
        if self.driver_manager.busy.contains_key(id) {
            return;
        }
        if matches!(job, Job::Remove) && self.driver_in_use(id) {
            return;
        }
        if self.palette.is_none() && matches!(job, Job::Install(_) | Job::Remove) {
            self.leave_driver_button();
        }
        self.driver_manager.errors.remove(id);
        self.driver_manager.busy.insert(id, job.clone());
        cx.notify();
        if let Job::Install(progress) = &job {
            let progress = progress.clone();
            cx.spawn(async move |workspace, cx| {
                let mut shown = 0;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    let running = workspace.update(cx, |workspace, cx| {
                        let running = matches!(workspace.driver_manager.busy.get(id),
                            Some(Job::Install(current)) if Arc::ptr_eq(current, &progress));
                        let percent = progress.load(Ordering::Relaxed);
                        if running && percent != shown {
                            shown = percent;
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
        let work = spawn_blocking(cx.background_executor(), move || {
            let removed = matches!(job, Job::Remove);
            let manual = matches!(job, Job::Remove | Job::Install(_));
            let result = match job {
                Job::Install(percent) => drivers::install(id, |done, total| {
                    if let Some(value) = done.saturating_mul(100).checked_div(total) {
                        percent.store(value.min(100) as u8, Ordering::Relaxed);
                    }
                }),
                Job::Migrate(ensure) => driver_migrations::ensure_pending(id, ensure),
                Job::Reconcile => drivers::update(id),
                Job::Remove => drivers::remove(id),
            };
            if result.is_ok()
                && manual
                && let Err(error) = driver_migrations::finish(id, removed)
            {
                tracing::warn!("Could not record the {id} driver change: {error}");
            }
            (result, drivers::installed(id).then(|| drivers::details(id)))
        });
        cx.spawn(async move |workspace, cx| {
            let (result, state) = work.await;
            _ = workspace.update(cx, |workspace, cx| {
                let manager = &mut workspace.driver_manager;
                manager.revision += 1;
                let finished = manager.busy.remove(id);
                let was_ready = matches!(manager.installed.get(id), Some(Some(_)));
                match state {
                    Some(details) => {
                        manager.installed.insert(id, details);
                    }
                    None => {
                        manager.installed.remove(id);
                    }
                }
                if let Err(message) = result {
                    manager.errors.insert(id, message);
                } else if matches!(finished, Some(Job::Remove)) {
                    manager.removed.insert(id);
                } else if state.is_some() {
                    manager.removed.remove(id);
                }
                if !manager.errors.contains_key(id)
                    && let Some((profile_id, generation)) = resume
                    && matches!(state, Some(Some(_)))
                    && workspace.can_resume_driver(id, &profile_id, generation)
                {
                    // Only resume the original startup or Install and connect
                    // action. Switching or editing while waiting revokes it.
                    workspace.connect_active(cx);
                }
                workspace.refresh_driver_setup();
                if was_ready != matches!(state, Some(Some(_)))
                    || matches!(finished, Some(Job::Remove))
                {
                    workspace.rebuild_connections(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn driver_in_use(&self, id: &str) -> bool {
        self.profiles.iter().any(|profile| {
            profile.config.target().driver_id() == Some(id)
                && matches!(
                    profile.state,
                    ProfileState::Connected(_) | ProfileState::Connecting { .. }
                )
        })
    }

    pub(crate) fn driver_description(&self, id: &'static str) -> String {
        self.driver_manager.description(id)
    }

    pub(crate) fn driver_control(
        &self,
        id: &'static str,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.driver_manager.installed.contains_key(id) {
            return self.install_button(id, None, t, cx);
        }
        let busy = self.driver_manager.busy.get(id);
        let label = busy.map_or_else(
            || crate::i18n::t("driver_manager.manage").into(),
            Job::label,
        );
        let weak = cx.entity().downgrade();
        let in_use = self.driver_in_use(id);
        button(
            format!("manage-{id}"),
            label,
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .disabled(busy.is_some())
        .dropdown_menu(move |menu, _, _| {
            let repair = weak.clone();
            let remove = weak.clone();
            menu.item(
                PopupMenuItem::new(crate::i18n::t("driver_manager.repair_driver")).on_click(
                    move |_, _, cx| {
                        _ = repair.update(cx, |workspace, cx| {
                            workspace.change_driver(id, Job::Install(Arc::default()), None, cx)
                        });
                    },
                ),
            )
            .separator()
            .item(
                PopupMenuItem::new(if in_use {
                    crate::i18n::t("driver_manager.disconnect_to_remove")
                } else {
                    crate::i18n::t("driver_manager.remove_driver")
                })
                .disabled(in_use)
                .on_click(move |_, _, cx| {
                    _ = remove.update(cx, |workspace, cx| {
                        workspace.change_driver(id, Job::Remove, None, cx)
                    });
                }),
            )
        })
        .into_any_element()
    }

    pub(crate) fn picker_driver_button(
        &self,
        target: Target,
        t: Theme,
    ) -> Option<gpui_component::button::Button> {
        let id = self.missing_driver(target)?;
        let key = format!("picker-install-{id}");
        let control = if let Some(job) = self.driver_manager.busy.get(id) {
            button(key, job.label(), Tone::Quiet, Control::Compact, t).disabled(true)
        } else {
            let error = self.driver_manager.errors.get(id);
            ui::icon_label_button(
                key,
                icon::EXPORT,
                if error.is_some() {
                    crate::i18n::t("cleanup.retry")
                } else {
                    crate::i18n::t("driver_manager.install")
                },
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .tooltip(error.cloned().unwrap_or_else(|| {
                crate::i18n::tf(
                    "driver_manager.install_the_driver",
                    &[("target_label", &(target.label()))],
                )
            }))
        };
        Some(control.debug_selector(move || format!("picker-install-{id}")))
    }

    pub(crate) fn install_from_picker(&mut self, target: Target, cx: &mut Context<Self>) {
        if let Some(id) = self.missing_driver(target) {
            self.change_driver(id, Job::Install(Arc::default()), None, cx);
        }
    }

    pub(super) fn welcome_driver_button(
        &self,
        target: Target,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let id = self.missing_driver(target)?;
        let busy = self.driver_manager.busy.get(id);
        let label = busy.map_or_else(
            || {
                crate::i18n::tf(
                    "driver_manager.install_the_driver",
                    &[("target_label", &(target.label()))],
                )
            },
            Job::label,
        );
        Some(
            icon_button(
                format!("download-{id}"),
                icon::EXPORT,
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .tooltip(label)
            .disabled(busy.is_some())
            .on_click(cx.listener(move |workspace, _, window, cx| {
                workspace.new_connection_on(target, window, cx);
                workspace.change_driver(id, Job::Install(Arc::default()), None, cx);
            }))
            .into_any_element(),
        )
    }

    fn install_button(
        &self,
        id: &'static str,
        resume: Option<(String, u64)>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Neutral while it works, as in the picker: the label is the progress,
        // and a dimmed accent leaves it too faint to read.
        if let Some(job) = self.driver_manager.busy.get(id) {
            return button(
                format!("install-{id}"),
                job.label(),
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .debug_selector(move || format!("install-driver-{id}"))
            .disabled(true)
            .into_any_element();
        }
        let action = if resume.is_some() && self.driver_manager.errors.contains_key(id) {
            crate::i18n::t("driver_manager.retry_and_connect").into()
        } else if resume.is_some()
            && self.driver_manager.needed.len() > 1
            && let Some(profile) = self.profile()
        {
            crate::i18n::tf(
                "driver_manager.install_and_connect",
                &[("value1", &(profile.config.target().label()))],
            )
        } else if resume.is_some() {
            crate::i18n::t("driver_manager.install_and_connect_2").into()
        } else if self.driver_manager.errors.contains_key(id) {
            crate::i18n::t("cleanup.retry").into()
        } else {
            crate::i18n::t("driver_manager.install").into()
        };
        ui::accent_button(
            format!("install-{id}"),
            action,
            true,
            Control::Compact,
            t,
            cx,
        )
        .debug_selector(move || format!("install-driver-{id}"))
        .on_click(cx.listener(move |workspace, _, _, cx| {
            workspace.change_driver(id, Job::Install(Arc::default()), resume.clone(), cx);
        }))
        .into_any_element()
    }

    fn dismiss_driver_setup(&self, busy: bool, t: Theme, cx: &mut Context<Self>) -> AnyElement {
        button(
            "later-drivers",
            crate::i18n::t("cleanup.dismiss"),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .debug_selector(|| "dismiss-driver-setup".into())
        .disabled(busy)
        .on_click(cx.listener(|workspace, _, _, cx| {
            workspace.settings.driver_setup_dismissed = true;
            workspace.refresh_driver_setup();
            workspace.remember_profiles(cx);
            workspace.leave_driver_button();
            cx.notify();
        }))
        .into_any_element()
    }

    pub(super) fn driver_prompt(
        &self,
        target: Target,
        resume: Option<(String, u64)>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let id = self.missing_driver(target)?;
        let error = self.driver_manager.errors.get(id);
        Some(
            strip(t)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if error.is_some() { t.danger } else { t.text })
                        .child(error.cloned().unwrap_or_else(|| {
                            if matches!(self.driver_manager.busy.get(id), Some(Job::Migrate(_))) {
                                crate::i18n::tf(
                                    "driver_manager.restoring_the_driver_for_saved_connections",
                                    &[("target_label", &(target.label()))],
                                )
                            } else {
                                crate::i18n::tf(
                                    "driver_manager.install_the_driver_to_connect",
                                    &[("target_label", &(target.label()))],
                                )
                            }
                        })),
                )
                .children(
                    (error.is_some() && resume.is_some() && !self.settings.driver_setup_dismissed)
                        .then(|| self.dismiss_driver_setup(false, t, cx)),
                )
                .child(self.install_button(id, resume, t, cx))
                .into_any_element(),
        )
    }

    pub(super) fn driver_setup(&self, t: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let needed = &self.driver_manager.needed;
        let current = self.profile().filter(|profile| {
            matches!(profile.state, ProfileState::Idle | ProfileState::Failed(_))
                && self.missing_driver(profile.config.target()).is_some()
        });
        if needed.is_empty()
            || (needed.len() == 1
                && current.is_some_and(|profile| {
                    profile.config.target().driver_id() == Some(needed[0].0)
                }))
        {
            let profile = current?;
            return self.driver_prompt(
                profile.config.target(),
                Some((profile.id.clone(), profile.generation)),
                t,
                cx,
            );
        }
        // The active connection's own driver, or another's failure would stand
        // over a tab that does not need it, even while its own installs.
        let own = current.and_then(|profile| profile.config.target().driver_id());
        let failed = needed.iter().find_map(|(id, name)| {
            if own.is_some_and(|own| own != *id) {
                return None;
            }
            self.driver_manager
                .errors
                .get(id)
                .map(|error| (*id, format!("{name} · {error}")))
        });
        let names = needed
            .iter()
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
            .join(", ");
        let busy = needed
            .iter()
            .any(|(id, _)| self.driver_manager.busy.contains_key(id));
        let label = if busy {
            crate::i18n::t("driver_manager.installing")
        } else if current.is_some_and(|profile| {
            needed
                .iter()
                .any(|(id, _)| profile.config.target().driver_id() == Some(*id))
        }) {
            crate::i18n::t("driver_manager.install_all_and_connect")
        } else if failed.is_some() {
            if needed.len() > 1 {
                crate::i18n::t("driver_manager.retry_all")
            } else {
                crate::i18n::t("cleanup.retry")
            }
        } else if needed.len() > 1 {
            crate::i18n::t("driver_manager.install_all")
        } else {
            crate::i18n::t("driver_manager.install")
        };
        // A saved profile may be the only one the user needs today. Keep
        // installing everything as a secondary action in that case.
        let single = current.and_then(|profile| {
            let id = self.missing_driver(profile.config.target())?;
            Some(self.install_button(id, Some((profile.id.clone(), profile.generation)), t, cx))
        });
        let bulk = if single.is_some() || busy {
            button("install-drivers", label, Tone::Quiet, Control::Compact, t).disabled(busy)
        } else {
            ui::accent_button("install-drivers", label, true, Control::Compact, t, cx)
        };
        Some(
            strip(t)
                .flex_wrap()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(2. * layout::CONTROL_MIN_WIDTH))
                        .text_color(if failed.is_some() { t.danger } else { t.text })
                        .map(|line| match failed {
                            Some((id, error)) => line
                                .debug_selector(move || format!("driver-setup-error-{id}"))
                                .child(error),
                            None => line.child(crate::i18n::tf(
                                "driver_manager.saved_connections_need",
                                &[("names", &names)],
                            )),
                        }),
                )
                .child(self.dismiss_driver_setup(busy, t, cx))
                .child(
                    bulk.debug_selector(|| "install-saved-drivers".into())
                        .on_click(cx.listener(|workspace, _, _, cx| {
                            for (id, _) in workspace.driver_manager.needed.clone() {
                                let resume = workspace
                                    .profile()
                                    .filter(|profile| {
                                        workspace.missing_driver(profile.config.target())
                                            == Some(id)
                                    })
                                    .map(|profile| (profile.id.clone(), profile.generation));
                                workspace.change_driver(
                                    id,
                                    Job::Install(Arc::default()),
                                    resume,
                                    cx,
                                );
                            }
                        })),
                )
                .children(single)
                .into_any_element(),
        )
    }
}

fn strip(t: Theme) -> gpui::Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .px(px(layout::SPACE_MD))
        .py(px(layout::SPACE_SM))
        .bg(t.accent.alpha(layout::ACCENT_WASH))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text)
}

#[cfg(test)]
mod tests {
    use super::{DriverManager, Job};

    #[test]
    fn driver_setup_refreshes_other_windows_without_undoing_a_finished_install() {
        let mut manager = DriverManager::default();
        manager.errors.insert("redis", "Offline".into());
        manager.errors.insert("turso", "Still offline".into());
        let mut other = DriverManager::default();
        other.installed.insert("redis", Some((34, 2_500_000)));
        assert!(manager.adopt(0, other));
        assert!(!manager.errors.contains_key("redis"));
        assert!(manager.errors.contains_key("turso"));
        manager.revision += 1;
        assert!(!manager.adopt(0, DriverManager::default()));
        assert!(manager.installed.contains_key("redis"));
        assert!(manager.adopt(1, DriverManager::default()));
        assert!(!manager.installed.contains_key("redis"));
    }

    #[test]
    fn driver_setup_a_scan_cannot_complete_an_install_before_the_job_does() {
        let mut manager = DriverManager::default();
        manager
            .busy
            .insert("redis", Job::Install(Default::default()));
        let mut found = DriverManager::default();
        found.installed.insert("redis", Some((12, 30_000)));
        assert!(!manager.adopt(0, found));
        assert!(!manager.installed.contains_key("redis"));
    }

    #[test]
    fn driver_setup_reconciles_installed_drivers_without_saved_profiles() {
        let mut manager = DriverManager::default();
        manager.installed.insert("redis", Some((34, 2_500_000)));
        manager.installed.insert("turso", None);
        manager.needed.push(("oracle", "Oracle"));
        assert_eq!(manager.ready_drivers(), vec![("redis", (34, 2_500_000))]);
        manager.installed.remove("redis");
        assert!(manager.ready_drivers().is_empty());
    }

    #[test]
    fn driver_setup_shows_installed_size_and_failure_without_build_numbers() {
        let mut manager = DriverManager::default();
        manager.installed.insert("redis", Some((34, 2_500_000)));
        manager.errors.insert("redis", "Offline".into());
        assert_eq!(manager.description("redis"), "Installed · 2.5 MB · Offline");
        manager.installed.remove("redis");
        assert_eq!(manager.description("redis"), "Offline");
    }
}
