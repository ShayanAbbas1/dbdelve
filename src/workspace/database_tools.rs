//! Native utilities have their own connection. Bind a picker and its confirmation
//! to one profile generation and database, even if the sidebar changes meanwhile.

use std::sync::{Arc, atomic::AtomicBool};

use gpui::{PathPromptOptions, PromptButton, WeakEntity};

use super::*;
use crate::{
    db::NativeTool,
    session::NativeJob,
    sidebar::{NodeKind, SelectedNode},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DatabaseTool {
    Native(NativeTool),
    Duplicate,
    Cancel,
}

impl DatabaseTool {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Native(NativeTool::Full) => "Back Up Database…",
            Self::Native(NativeTool::Schema) => "Back Up Schema Only…",
            Self::Native(NativeTool::Data) => "Back Up Data Only…",
            Self::Native(NativeTool::Restore) => "Restore Database…",
            Self::Cancel => "Cancel Backup or Restore",
            Self::Duplicate => "Duplicate Database…",
        }
    }
}

pub(crate) fn database_tools(profile: &Profile) -> Vec<DatabaseTool> {
    if profile.session.native_job.is_some() {
        return vec![DatabaseTool::Cancel];
    }
    let mut tools = Vec::new();
    if profile.config.native_extension().is_some() {
        tools.extend(
            [
                NativeTool::Full,
                NativeTool::Schema,
                NativeTool::Data,
                NativeTool::Restore,
            ]
            .map(DatabaseTool::Native),
        );
    }
    if profile.config.target().duplicates_database() {
        tools.push(DatabaseTool::Duplicate);
    }
    tools
}

pub(super) fn tools_menu(
    menu: PopupMenu,
    node: &SelectedNode,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    let Some(entity) = workspace.upgrade() else {
        return menu;
    };
    let Some(profile) = entity
        .read(cx)
        .profiles
        .iter()
        .find(|p| p.id == node.profile)
    else {
        return menu;
    };
    let tools = database_tools(profile);
    if tools.is_empty() {
        return menu;
    }
    let database = match node.kind {
        NodeKind::Database => Some(node.name.clone()),
        NodeKind::Schema if profile.config.target().levels() == db::Levels::DatabaseIsSchema => {
            Some(node.name.clone())
        }
        _ => node.database.clone().or_else(|| profile.active_database()),
    };
    let generation = profile.generation;
    let id = profile.id.clone();
    let workspace = workspace.clone();
    let submenu = PopupMenu::build(window, cx, move |mut menu, _, _| {
        for tool in tools {
            let (workspace, id, database) = (workspace.clone(), id.clone(), database.clone());
            menu = menu.item(
                PopupMenuItem::new(tool.label()).on_click(move |_, window, cx| {
                    _ = workspace.update(cx, |workspace, cx| {
                        if workspace.make_front(&id, cx)
                            && workspace.issued_to(&id, generation).is_some()
                        {
                            workspace.run_database_tool(tool, database.clone(), window, cx);
                        }
                    });
                }),
            );
        }
        menu
    });
    menu.item(PopupMenuItem::submenu("Database Tools", submenu))
}

struct Request {
    id: String,
    generation: u64,
    database: String,
    tool: NativeTool,
}

impl Request {
    fn check(&self, profile: &Profile) -> Result<(), &'static str> {
        if self.id != profile.id || self.generation != profile.generation {
            return Err("The connection changed. Choose the database again.");
        }
        if profile.session.native_job.is_some() {
            return Err("A backup or restore is already running on this connection.");
        }
        if self.tool == NativeTool::Restore && profile.mode != Mode::Full {
            return Err("Switch to Full access before restoring a database.");
        }
        if !matches!(profile.state, ProfileState::Connected(_)) {
            return Err("Connect before starting a backup or restore.");
        }
        if self.tool == NativeTool::Restore
            && (profile.session.exporting.is_some()
                || profile.session.import_rows.is_some()
                || profile.own_session_running())
        {
            return Err("Finish the active query or transfer before restoring.");
        }
        if profile.any_transaction_open() {
            return Err(
                "Finish the open transaction first. Database tools use a separate connection.",
            );
        }
        Ok(())
    }
}

impl Workspace {
    pub(super) fn run_database_tool(
        &mut self,
        tool: DatabaseTool,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tool = match tool {
            DatabaseTool::Native(tool) => tool,
            DatabaseTool::Duplicate => return self.duplicate_database(database, window, cx),
            DatabaseTool::Cancel => {
                if let Some(job) = self.profile().and_then(|p| p.session.native_job.as_ref()) {
                    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    cx.notify();
                }
                return;
            }
        };
        let Some(profile) = self.profile() else {
            return;
        };
        let Some(extension) = profile.config.native_extension() else {
            return;
        };
        let Some(database) = database
            .or_else(|| profile.active_database())
            .filter(|s| !s.is_empty())
        else {
            self.note("Choose a database first.".into(), cx);
            return;
        };
        let request = Request {
            id: profile.id.clone(),
            generation: profile.generation,
            database,
            tool,
        };
        if let Err(message) = request.check(profile) {
            self.note(message.into(), cx);
            return;
        }
        let stem = match tool {
            NativeTool::Restore => {
                let chosen = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Choose Backup".into()),
                });
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = chosen.await;
                    _ = workspace.update_in(cx, |workspace, window, cx| {
                        let path = match result {
                            Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.remove(0),
                            Ok(Err(error)) => return workspace.note(error.to_string(), cx),
                            _ => return,
                        };
                        let Some(profile) = workspace.profile() else { return };
                        if let Err(message) = request.check(profile) {
                            workspace.note(message.into(), cx);
                            return;
                        }
                        let message = format!("Restore {} to {} on {} ({})?\n\nOnly restore trusted backups. Commands run on a separate connection and may affect other databases. Cancelling can leave partial changes.",
                            path.display(), request.database, profile.name, profile.config.endpoint());
                        workspace.ask(&message, &[PromptButton::cancel("Cancel"), PromptButton::new("Restore")], window, cx, move |workspace, answer, _, cx| {
                            if answer == 1 {
                                workspace.start_native(request, path, cx);
                            }
                        });
                    });
                }).detach();
                return;
            }
            NativeTool::Full => "backup",
            NativeTool::Schema => "schema",
            NativeTool::Data => "data",
        };
        // A database identifier can contain path separators or even be an
        // absolute path. Only suggest a basename to the save panel.
        let name: String = request
            .database
            .chars()
            .take(48)
            .map(|ch| {
                if ch.is_alphanumeric() || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let chosen = exports::choose_path(&format!("{name}-{stem}"), extension, cx);
        cx.spawn(async move |workspace, cx| {
            if let Some(path) = chosen.await {
                _ = workspace.update(cx, |workspace, cx| {
                    workspace.start_native(request, path, cx)
                });
            }
        })
        .detach();
    }

    // A bound database has its own catalog. Refreshing it does not run the
    // active catalog's invalidation pass, so its previews need their own.
    pub(super) fn refresh_restored_database(
        &mut self,
        index: usize,
        database: String,
        cx: &mut Context<Self>,
    ) {
        let profile = &mut self.profiles[index];
        let id = profile.id.clone();
        let mut front = None;
        for tab in &mut profile.session.objects {
            if tab.database.as_deref() != Some(database.as_str()) {
                continue;
            }
            profile.session.structure_requests.remove(&tab.id);
            if let ObjectBody::Relation { stale, .. } | ObjectBody::Diagram { stale, .. } =
                &mut tab.body
            {
                *stale = true;
            }
            if self.active == Some(index) && profile.session.active == Tab::Object(tab.id) {
                front = Some(tab.id);
            }
        }
        self.reload_database(&id, database, cx);
        if let Some(object) = front {
            self.load_relation(object, cx);
        }
    }

    fn start_native(&mut self, request: Request, path: PathBuf, cx: &mut Context<Self>) {
        let Some(profile) = self.profile_mut() else {
            return;
        };
        if let Err(message) = request.check(profile) {
            self.note(message.into(), cx);
            return;
        }
        let mut config = profile.config.clone();
        config.set_database(request.database.clone());
        let mode = profile.mode;
        let tool = request.tool;
        let cancel = Arc::new(AtomicBool::new(false));
        profile.session.native_job = Some(NativeJob {
            tool,
            cancel: cancel.clone(),
        });
        profile.session.notice = None;
        cx.notify();
        let work = spawn_blocking(cx.background_executor(), {
            let id = request.id.clone();
            let cancel = cancel.clone();
            move || {
                if config.password_command().is_none()
                    && !config.signs_with_aws()
                    && let Some(slot) = config.password_mut()
                    && slot.is_empty()
                    && let Some(password) = store::password(&id, None)?
                {
                    *slot = password;
                }
                config.run_native(tool, &path, mode, &cancel)?;
                Ok::<_, String>(path)
            }
        });
        cx.spawn(async move |workspace, cx| {
            let result = work.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(index) = workspace.profiles.iter().position(|p| {
                    p.session
                        .native_job
                        .as_ref()
                        .is_some_and(|job| Arc::ptr_eq(&job.cancel, &cancel))
                }) else {
                    return;
                };
                let profile = &mut workspace.profiles[index];
                profile.session.native_job = None;
                // A failed or cancelled utility can already have committed changes.
                let refresh = tool == NativeTool::Restore
                    && profile.generation == request.generation
                    && profile.connection().is_some();
                let outcome = match result {
                    Ok(_) if tool == NativeTool::Restore => {
                        format!("Restored {}.", request.database)
                    }
                    Ok(path) => format!("Backed up {} to {}.", request.database, path.display()),
                    Err(message) => message,
                };
                if tool == NativeTool::Restore {
                    profile.session.report_restore(outcome);
                } else {
                    profile.session.notice = Some(outcome);
                }
                if refresh {
                    if profile.config.target().levels().lists_other_databases()
                        && profile.active_database().as_deref() != Some(&request.database)
                    {
                        workspace.refresh_restored_database(index, request.database, cx);
                    } else {
                        workspace.queue_schema_refresh(index, false, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
