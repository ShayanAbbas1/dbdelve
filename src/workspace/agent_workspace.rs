//! Workspace & app control tools for the agent bridge.
//!
//! Every tool here operates strictly within DBDelve's visibility boundary
//! ([`Workspace::agent_reachable_profiles`] / [`Workspace::agent_profile`]) and
//! Hard Rule 1 (no existing user SQL buffer is ever edited or executed behind
//! the user's back; `open_query_tab` opens a new untitled tab without running
//! it).
//!
//! Tools that need a `&mut Window` (opening/closing/activating tabs, opening
//! tables or diagrams, switching databases) queue a [`PendingUiAction`] on
//! [`super::agent::AgentState::pending_ui_actions`], drained both via a
//! scheduled `window_handle.update` task and on the next [`Workspace::render`]
//! frame so each action runs at most once even if the window is occluded.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
    time::Instant,
};

use serde::Serialize;
use serde_json::json;

use super::{
    agent::{CallFacts, Decision, NO_LONGER_AVAILABLE, elapsed_ms},
    profiles::unapplied_edits_of,
    *,
};
use crate::{
    agent::{CallArgs, CallId, Reply, Status, result::RESULT_BUDGET, tools::Tool},
    db::{ConnectionConfig, RelationKind},
    session::{Binding, ObjectBody, OpenedObject, Profile, ProfileState, QueryState, Tab},
};

/// A workspace-control tool call that needs `&mut Window` to run.
pub(crate) struct PendingUiAction {
    pub(crate) id: CallId,
    pub(crate) tool: Tool,
    pub(crate) profile_id: String,
    pub(crate) profile_name: String,
    pub(crate) expected_config: ConnectionConfig,
    pub(crate) args: CallArgs,
    pub(crate) reply: SyncSender<Reply>,
    pub(crate) arrived: Instant,
    pub(crate) decision: Option<Decision>,
    pub(crate) gone: Arc<AtomicBool>,
}

/// Whether `tool` is one of the workspace-control tools handled in this module.
pub(crate) fn is_workspace_tool(tool: Tool) -> bool {
    matches!(
        tool,
        Tool::GetWorkspaceState
            | Tool::ListTabs
            | Tool::ReadQueryTab
            | Tool::SwitchConnection
            | Tool::OpenQueryTab
            | Tool::OpenTable
            | Tool::OpenDiagram
            | Tool::ActivateTab
            | Tool::CloseTab
            | Tool::SwitchDatabase
            | Tool::RefreshConnection
            | Tool::MoveConnectionToProject
            | Tool::DisconnectConnection
    )
}

/// Format a [`Tab`] as the stable string identifier returned by `list_tabs`
/// and accepted by `read_query_tab`, `activate_tab` and `close_tab`.
pub(crate) fn format_tab_id(tab: Tab) -> String {
    match tab {
        Tab::Query(id) => format!("query:{id}"),
        Tab::Object(id) => format!("object:{id}"),
    }
}

/// Parse a `tab_id` string back into a [`Tab`].
pub(crate) fn parse_tab_id(text: &str) -> Option<Tab> {
    if let Some(rest) = text.strip_prefix("query:") {
        rest.parse::<u64>().ok().map(Tab::Query)
    } else if let Some(rest) = text.strip_prefix("object:") {
        rest.parse::<u64>().ok().map(Tab::Object)
    } else {
        None
    }
}

fn profile_state_str(state: &ProfileState) -> &'static str {
    match state {
        ProfileState::Idle => "idle",
        ProfileState::Connecting { .. } => "connecting",
        ProfileState::Connected(_) => "connected",
        ProfileState::Failed(_) => "failed",
    }
}

fn query_state_str(state: &QueryState) -> &'static str {
    match state {
        QueryState::Idle => "idle",
        QueryState::Running { .. } => "running",
        QueryState::Complete { .. } => "complete",
        QueryState::Explained { .. } => "explained",
        QueryState::Failed(_) => "failed",
    }
}

fn query_state_rows(state: &QueryState) -> Option<usize> {
    match state {
        QueryState::Complete { rows, .. } => Some(*rows),
        _ => None,
    }
}

/// Display title of a query tab, never exposing directory paths on disk.
fn query_tab_title(tab: &QueryTab) -> String {
    tab.file
        .as_ref()
        .and_then(|file| file.path.file_name())
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Query {}", tab.id + 1))
}

fn tab_exists(profile: &Profile, tab: Tab) -> bool {
    match tab {
        Tab::Query(id) => profile.session.queries.iter().any(|q| q.id == id),
        Tab::Object(id) => profile.session.objects.iter().any(|o| o.id == id),
    }
}

fn relation_kind_in_catalog(
    profile: &Profile,
    database: Option<&str>,
    schema: &str,
    table: &str,
) -> RelationKind {
    let catalog = match database {
        Some(db) => match profile.database_catalogs.get(db) {
            Some(CatalogState::Loaded(catalog, _)) => Some(catalog),
            _ => None,
        },
        None => match &profile.catalog {
            CatalogState::Loaded(catalog, _) => Some(catalog),
            _ => None,
        },
    };
    catalog
        .and_then(|catalog| {
            catalog
                .schemas
                .iter()
                .find(|s| s.name == schema)
                .and_then(|s| s.relations.iter().find(|r| r.name == table))
                .map(|r| r.kind)
        })
        .unwrap_or(RelationKind::Table)
}

#[derive(Serialize)]
struct WorkspaceConnectionSummary {
    name: String,
    engine: &'static str,
    mode: &'static str,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    active: bool,
    tab_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_tab_id: Option<String>,
}

#[derive(Serialize)]
struct VisibleProjectSummary {
    name: String,
    connections: Vec<String>,
}

#[derive(Serialize)]
struct TabSummary {
    tab_id: String,
    kind: &'static str,
    title: String,
    active: bool,
    dirty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<usize>,
}

impl Workspace {
    /// Execute a workspace-control tool call that has already passed policy
    /// (either `Auto` or approved by the human). Tools that do not need
    /// `&mut Window` answer immediately; tools that do queue a
    /// [`PendingUiAction`] and schedule a window drain.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_workspace_tool(
        &mut self,
        id: CallId,
        tool: Tool,
        profile_id: Option<String>,
        profile_name: Option<String>,
        expected_config: Option<ConnectionConfig>,
        args: CallArgs,
        reply: SyncSender<Reply>,
        arrived: Instant,
        decision: Option<Decision>,
        gone: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        if tool == Tool::GetWorkspaceState {
            let text = self.workspace_state_json();
            self.agent_answered(
                id,
                tool,
                None,
                None,
                &reply,
                Reply {
                    status: Status::Executed,
                    text,
                },
                CallFacts {
                    elapsed_ms: elapsed_ms(arrived),
                    decision,
                    ..CallFacts::default()
                },
            );
            return;
        }

        let Some(profile_id) = profile_id else {
            self.agent_answered(
                id,
                tool,
                profile_name,
                None,
                &reply,
                Reply {
                    status: Status::RefusedByGate,
                    text: NO_LONGER_AVAILABLE.to_string(),
                },
                CallFacts {
                    elapsed_ms: elapsed_ms(arrived),
                    decision,
                    ..CallFacts::default()
                },
            );
            return;
        };
        let profile_name = profile_name.unwrap_or_default();
        let engine = expected_config.as_ref().map(ConnectionConfig::engine);

        match tool {
            Tool::ListTabs => {
                let answer = match self.list_tabs_json(&profile_id, cx) {
                    Ok(text) => Reply {
                        status: Status::Executed,
                        text,
                    },
                    Err((status, text)) => Reply { status, text },
                };
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
            }
            Tool::ReadQueryTab => {
                let tab_id = args.tab_id.as_deref().unwrap_or_default();
                let answer = match self.read_query_tab_json(&profile_id, tab_id, cx) {
                    Ok(text) => Reply {
                        status: Status::Executed,
                        text,
                    },
                    Err((status, text)) => Reply { status, text },
                };
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
            }
            Tool::SwitchConnection => {
                let answer = self.agent_switch_connection(&profile_id, cx);
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
            }
            Tool::RefreshConnection => {
                let answer = self.agent_refresh_connection(&profile_id, cx);
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
            }
            Tool::MoveConnectionToProject => {
                let answer =
                    self.agent_move_connection_to_project(&profile_id, args.project.as_deref(), cx);
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
            }
            Tool::DisconnectConnection => {
                let answer = self.agent_disconnect_connection(&profile_id, cx);
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
            }
            Tool::OpenQueryTab
            | Tool::OpenTable
            | Tool::OpenDiagram
            | Tool::ActivateTab
            | Tool::CloseTab
            | Tool::SwitchDatabase => {
                let Some(expected_config) = expected_config else {
                    self.agent_answered(
                        id,
                        tool,
                        Some(profile_name),
                        None,
                        &reply,
                        Reply {
                            status: Status::RefusedByGate,
                            text: NO_LONGER_AVAILABLE.to_string(),
                        },
                        CallFacts {
                            elapsed_ms: elapsed_ms(arrived),
                            decision,
                            engine,
                            ..CallFacts::default()
                        },
                    );
                    return;
                };
                self.agent.pending_ui_actions.push_back(PendingUiAction {
                    id,
                    tool,
                    profile_id,
                    profile_name,
                    expected_config,
                    args,
                    reply,
                    arrived,
                    decision,
                    gone,
                });
                self.schedule_agent_ui_actions(cx);
            }
            _ => {}
        }
    }

    /// Schedule a window update to drain [`AgentState::pending_ui_actions`]
    /// even if the window is currently occluded; [`Workspace::render`] drains
    /// the same queue so whichever fires first executes each action once.
    fn schedule_agent_ui_actions(&self, cx: &mut Context<Self>) {
        let handle = self.window_handle;
        let workspace = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            _ = handle.update(cx, |_, window, cx| {
                _ = workspace.update(cx, |workspace, cx| {
                    workspace.drain_agent_ui_actions(window, cx);
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Execute any queued window-requiring agent workspace actions.
    pub(crate) fn drain_agent_ui_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(action) = self.agent.pending_ui_actions.pop_front() {
            let PendingUiAction {
                id,
                tool,
                profile_id,
                profile_name,
                expected_config,
                args,
                reply,
                arrived,
                decision,
                gone,
            } = action;
            let engine = Some(expected_config.engine());
            if gone.load(Ordering::Acquire) {
                self.agent.record(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    Status::Cancelled,
                    CallFacts {
                        sql: args.sql,
                        elapsed_ms: elapsed_ms(arrived),
                        requester_gone: true,
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
                drop(reply);
                continue;
            }
            self.adopt_saved_visibility_for_read(cx);
            let still_ok = self
                .sole_profile(&profile_id)
                .is_some_and(|p| p.agent_visible && p.config == expected_config);
            if !still_ok {
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    Reply {
                        status: Status::Rejected,
                        text: NO_LONGER_AVAILABLE.to_string(),
                    },
                    CallFacts {
                        sql: args.sql,
                        elapsed_ms: elapsed_ms(arrived),
                        decision,
                        engine,
                        ..CallFacts::default()
                    },
                );
                continue;
            }
            let answer = match tool {
                Tool::OpenQueryTab => self.agent_open_query_tab(&profile_id, &args, window, cx),
                Tool::OpenTable => self.agent_open_table(&profile_id, &args, window, cx),
                Tool::OpenDiagram => self.agent_open_diagram(&profile_id, &args, window, cx),
                Tool::ActivateTab => self.agent_activate_tab(&profile_id, &args, window, cx),
                Tool::CloseTab => self.agent_close_tab(&profile_id, &args, window, cx),
                Tool::SwitchDatabase => self.agent_switch_database(&profile_id, &args, window, cx),
                _ => Reply {
                    status: Status::Failed,
                    text: "Unsupported workspace UI action.".to_string(),
                },
            };
            self.agent_answered(
                id,
                tool,
                Some(profile_name),
                None,
                &reply,
                answer,
                CallFacts {
                    sql: args.sql,
                    elapsed_ms: elapsed_ms(arrived),
                    decision,
                    engine,
                    ..CallFacts::default()
                },
            );
        }
    }

    fn workspace_state_json(&self) -> String {
        let active_id = self.profile().map(|p| p.id.as_str());
        let visible_ids: HashSet<&str> = self
            .agent_reachable_profiles()
            .map(|p| p.id.as_str())
            .collect();

        let summaries: Vec<WorkspaceConnectionSummary> = self
            .agent_reachable_profiles()
            .map(|profile| {
                let active = active_id == Some(profile.id.as_str());
                let active_tab_id = tab_exists(profile, profile.session.active)
                    .then(|| format_tab_id(profile.session.active));
                WorkspaceConnectionSummary {
                    name: profile.name.clone(),
                    engine: profile.config.engine().as_str(),
                    mode: profile.mode.label(),
                    state: profile_state_str(&profile.state),
                    database: profile.active_database(),
                    schema: profile.active_schema().map(str::to_string),
                    project: self.group_of(&profile.id).map(str::to_string),
                    active,
                    tab_count: profile.session.queries.len() + profile.session.objects.len(),
                    active_tab_id,
                }
            })
            .collect();

        // Only disclose projects that hold at least one agent-visible profile.
        let projects: Vec<VisibleProjectSummary> = self
            .projects
            .iter()
            .filter_map(|project| {
                let members: Vec<String> = project
                    .connections
                    .iter()
                    .filter(|id| visible_ids.contains(id.as_str()))
                    .filter_map(|id| self.sole_profile(id).map(|p| p.name.clone()))
                    .collect();
                (!members.is_empty()).then(|| VisibleProjectSummary {
                    name: project.name.clone(),
                    connections: members,
                })
            })
            .collect();

        let active_connection = summaries.iter().find(|s| s.active);
        let sidebar_mode = self.view_mode().slug();

        let whole = json!({
            "active_connection": active_connection,
            "sidebar_mode": sidebar_mode,
            "connections": summaries,
            "projects": projects,
        })
        .to_string();
        if whole.len() <= RESULT_BUDGET {
            return whole;
        }
        let mut fit = summaries.len();
        loop {
            let text = json!({
                "active_connection": active_connection,
                "sidebar_mode": sidebar_mode,
                "connections": &summaries[..fit],
                "omitted_connections": summaries.len() - fit,
                "projects": projects,
                "note": "Some visible connections were omitted to stay within the reply budget.",
            })
            .to_string();
            if text.len() <= RESULT_BUDGET || fit == 0 {
                return text;
            }
            fit -= 1;
        }
    }

    fn list_tabs_json(&self, profile_id: &str, cx: &App) -> Result<String, (Status, String)> {
        let Some(profile) = self.sole_profile(profile_id).filter(|p| p.agent_visible) else {
            return Err((Status::Rejected, NO_LONGER_AVAILABLE.to_string()));
        };
        let mut tabs = Vec::new();
        for tab in profile.session.strip_tabs() {
            match tab {
                Tab::Query(id) => {
                    if let Some(qt) = profile.session.query_tab(id) {
                        tabs.push(TabSummary {
                            tab_id: format_tab_id(Tab::Query(id)),
                            kind: "query",
                            title: query_tab_title(qt),
                            active: profile.session.active == Tab::Query(id),
                            dirty: qt.dirty || qt.results.read(cx).delegate().has_pending(),
                            database: qt.binding.as_ref().map(|b| b.database.clone()),
                            schema: qt.binding.as_ref().and_then(|b| b.schema.clone()),
                            table: None,
                            state: Some(query_state_str(&qt.query)),
                            rows: query_state_rows(&qt.query),
                        });
                    }
                }
                Tab::Object(id) => {
                    if let Some(ot) = profile.session.objects.iter().find(|o| o.id == id) {
                        let (kind, dirty, state, rows) = match &ot.body {
                            ObjectBody::Relation { results, query, .. } => (
                                "relation",
                                results.read(cx).delegate().has_pending(),
                                Some(query_state_str(query)),
                                query_state_rows(query),
                            ),
                            ObjectBody::Structure { .. } => ("structure", false, None, None),
                            ObjectBody::Diagram { .. } => ("diagram", false, None, None),
                            ObjectBody::Routine(_) => ("routine", false, None, None),
                            ObjectBody::Users { .. } => ("users", false, None, None),
                        };
                        tabs.push(TabSummary {
                            tab_id: format_tab_id(Tab::Object(id)),
                            kind,
                            title: ot.label().to_string(),
                            active: profile.session.active == Tab::Object(id),
                            dirty,
                            database: ot.database.clone(),
                            schema: (!ot.schema.is_empty()).then(|| ot.schema.clone()),
                            table: (!ot.name.is_empty()).then(|| ot.name.clone()),
                            state,
                            rows,
                        });
                    }
                }
            }
        }
        let whole = json!({
            "connection": profile.name,
            "tabs": tabs,
        })
        .to_string();
        if whole.len() <= RESULT_BUDGET {
            return Ok(whole);
        }
        let mut fit = tabs.len();
        loop {
            let text = json!({
                "connection": profile.name,
                "tabs": &tabs[..fit],
                "omitted": tabs.len() - fit,
                "note": "Some tabs were omitted to stay within the reply budget.",
            })
            .to_string();
            if text.len() <= RESULT_BUDGET || fit == 0 {
                return Ok(text);
            }
            fit -= 1;
        }
    }

    fn read_query_tab_json(
        &self,
        profile_id: &str,
        tab_id: &str,
        cx: &App,
    ) -> Result<String, (Status, String)> {
        let Some(profile) = self.sole_profile(profile_id).filter(|p| p.agent_visible) else {
            return Err((Status::Rejected, NO_LONGER_AVAILABLE.to_string()));
        };
        let Some(Tab::Query(id)) = parse_tab_id(tab_id) else {
            return Err((
                Status::Failed,
                "That tab_id does not name an open query tab on this connection.".to_string(),
            ));
        };
        let Some(tab) = profile.session.query_tab(id) else {
            return Err((
                Status::Failed,
                "No open query tab with that tab_id exists on this connection.".to_string(),
            ));
        };
        let full_sql = tab.editor.read(cx).value().to_string();
        let total_chars = full_sql.chars().count();
        // Reserve generous room for JSON escaping and metadata fields inside
        // RESULT_BUDGET.
        let max_sql_bytes = RESULT_BUDGET / 2;
        let (sql, truncated) = if full_sql.len() > max_sql_bytes {
            let cut = full_sql
                .char_indices()
                .take_while(|(idx, _)| *idx <= max_sql_bytes)
                .last()
                .map_or(0, |(idx, _)| idx);
            (full_sql[..cut].to_string(), true)
        } else {
            (full_sql, false)
        };
        let title = query_tab_title(tab);
        let payload = json!({
            "connection": profile.name,
            "tab_id": format_tab_id(Tab::Query(id)),
            "title": title,
            "active": profile.session.active == Tab::Query(id),
            "dirty": tab.dirty,
            "database": tab.binding.as_ref().map(|b| b.database.as_str()),
            "schema": tab.binding.as_ref().and_then(|b| b.schema.as_deref()),
            "state": query_state_str(&tab.query),
            "sql": sql,
            "truncated": truncated,
            "total_chars": total_chars,
        })
        .to_string();
        Ok(payload)
    }

    fn visible_profile_index(&self, profile_id: &str) -> Option<usize> {
        let sole = self.sole_profile(profile_id)?;
        if !sole.agent_visible {
            return None;
        }
        self.profiles.iter().position(|p| p.id == profile_id)
    }

    fn agent_switch_connection(&mut self, profile_id: &str, cx: &mut Context<Self>) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        let Some(profile) = self.profiles.get(index) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": profile.name,
                "active": true,
                "state": profile_state_str(&profile.state),
            })
            .to_string(),
        }
    }

    fn agent_refresh_connection(&mut self, profile_id: &str, cx: &mut Context<Self>) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        self.refresh_schema_of(index, cx);
        let Some(profile) = self.profiles.get(index) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": profile.name,
                "refreshed": true,
                "state": profile_state_str(&profile.state),
            })
            .to_string(),
        }
    }

    fn agent_move_connection_to_project(
        &mut self,
        profile_id: &str,
        project: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Reply {
        if self.pending_import.is_some() {
            return Reply {
                status: Status::Failed,
                text: "An import is waiting for a project choice, so connections cannot be moved right now."
                    .to_string(),
            };
        }
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        let target_project = project.map(str::trim).filter(|name| !name.is_empty());
        if let Some(name) = target_project {
            let _ = self.project_named(name);
            self.move_to_project(index, Some(name), cx);
        } else {
            self.move_to_project(index, None, cx);
        }
        let name = self.profiles[index].name.clone();
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "project": target_project,
            })
            .to_string(),
        }
    }

    fn agent_disconnect_connection(&mut self, profile_id: &str, cx: &mut Context<Self>) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        if let Some(running) = self.running_import_into(profile_id) {
            return Reply {
                status: Status::Failed,
                text: format!(
                    "An import into {running} is running, so the connection was not closed."
                ),
            };
        }
        if let Some(edited) = unapplied_edits_of(&self.profiles[index], cx) {
            return Reply {
                status: Status::Failed,
                text: format!("{edited}, so the connection was not closed."),
            };
        }
        if let Some(exporting) = self.profiles[index].session.exporting.as_ref() {
            return Reply {
                status: Status::Failed,
                text: format!(
                    "An export to {} is running, so the connection was not closed.",
                    exporting.file
                ),
            };
        }

        let was_front = self.active == Some(index);
        if was_front {
            let _ = self.persist_buffer(cx);
        }
        self.abandon_import(profile_id, cx);
        self.runs_on_connect
            .retain(|(waiting, ..)| waiting != profile_id);
        let (queries, objects) = {
            let session = &self.profiles[index].session;
            (
                session.queries.iter().map(|tab| tab.id).collect::<Vec<_>>(),
                session.objects.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            )
        };
        if was_front {
            for query in queries {
                self.stop_queue_on(Tab::Query(query), cx);
                self.stop_run(Tab::Query(query), cx);
            }
            for object in objects {
                self.stop_run(Tab::Object(object), cx);
                self.cancel_count(object, cx);
            }
        }
        self.cancel_diagram_reads(index, cx);
        let rolled_back = self.close_sessions(index, cx);
        let name = self.profiles[index].name.clone();
        if was_front {
            self.active = None;
            self.refocus_front();
        }
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        cx.notify();
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "disconnected": true,
                "rolled_back_transaction": rolled_back,
            })
            .to_string(),
        }
    }

    fn agent_open_query_tab(
        &mut self,
        profile_id: &str,
        args: &CallArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        let target = self.profiles[index].config.target();
        let database = args.database.as_deref().filter(|d| !d.is_empty());
        let schema = args.schema.as_deref().filter(|s| !s.is_empty());
        if database.is_some() && !target.switches_database() {
            return Reply {
                status: Status::Failed,
                text: format!(
                    "A {} connection does not support binding a tab to another database.",
                    target.label()
                ),
            };
        }
        let binding = Binding::for_target(target, database, schema);
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        let Some(expected_id) = self.profile().map(|p| p.session.next_query_id) else {
            return Reply {
                status: Status::Failed,
                text: "Could not open a query tab on this connection.".to_string(),
            };
        };
        self.open_query_tab(binding.clone(), window, cx);
        // Verify by id before writing SQL so Hard Rule 1 holds: if `open_query_tab`
        // refused (for example because persisting the previous buffer failed),
        // we never write into the user's existing buffer.
        let Some((name, editor, title)) = self.profile().and_then(|profile| {
            let tab = profile
                .session
                .active_query_tab()
                .filter(|tab| tab.id == expected_id)?;
            Some((
                profile.name.clone(),
                tab.editor.clone(),
                query_tab_title(tab),
            ))
        }) else {
            return Reply {
                status: Status::Failed,
                text: "Could not open a new query tab on this connection.".to_string(),
            };
        };
        if let Some(sql) = args.sql.as_ref().filter(|s| !s.is_empty()) {
            let sql = sql.clone();
            editor.update(cx, |editor, cx| editor.set_value(sql, window, cx));
        }
        self.remember_profiles(cx);
        cx.notify();
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "tab_id": format_tab_id(Tab::Query(expected_id)),
                "title": title,
                "database": binding.as_ref().map(|b| b.database.as_str()),
                "schema": binding.as_ref().and_then(|b| b.schema.as_deref()),
                "executed": false,
            })
            .to_string(),
        }
    }

    fn agent_open_table(
        &mut self,
        profile_id: &str,
        args: &CallArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        let schema = args.schema.as_deref().unwrap_or_default().trim();
        let table = args.table.as_deref().unwrap_or_default().trim();
        if schema.is_empty() || table.is_empty() {
            return Reply {
                status: Status::Failed,
                text: "Both `schema` and `table` must be non-empty.".to_string(),
            };
        }
        let target = self.profiles[index].config.target();
        let asked_database = args
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        if asked_database.is_some() && !target.switches_database() {
            return Reply {
                status: Status::Failed,
                text: format!(
                    "A {} connection does not have other databases to open.",
                    target.label()
                ),
            };
        }
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        let database = self.elsewhere(asked_database);
        let kind = self
            .profile()
            .map(|profile| relation_kind_in_catalog(profile, database.as_deref(), schema, table))
            .unwrap_or(RelationKind::Table);
        let structure = args.structure.unwrap_or(false);
        let opened = if structure {
            OpenedObject::Structure {
                schema: schema.to_string(),
                name: table.to_string(),
                kind,
                origin: None,
            }
        } else {
            OpenedObject::Relation {
                schema: schema.to_string(),
                name: table.to_string(),
                kind,
                filter: String::new(),
                filters: Vec::new(),
            }
        };
        let Some(id) = self.open_object(opened, database.clone(), window, cx) else {
            return Reply {
                status: Status::Failed,
                text: "Could not open the table tab.".to_string(),
            };
        };
        self.activate_tab(Tab::Object(id), window, cx);
        self.remember_profiles(cx);
        let name = self.profile().map(|p| p.name.clone()).unwrap_or_default();
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "tab_id": format_tab_id(Tab::Object(id)),
                "schema": schema,
                "table": table,
                "database": database,
                "kind": if structure { "structure" } else { "relation" },
            })
            .to_string(),
        }
    }

    fn agent_open_diagram(
        &mut self,
        profile_id: &str,
        args: &CallArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        if !self.profiles[index].draws_diagrams() {
            return Reply {
                status: Status::Failed,
                text: "This connection does not support ER diagrams.".to_string(),
            };
        }
        let schema = args.schema.as_deref().unwrap_or_default().trim();
        if schema.is_empty() {
            return Reply {
                status: Status::Failed,
                text: "`schema` must be non-empty.".to_string(),
            };
        }
        let target = self.profiles[index].config.target();
        let asked_database = args
            .database
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        if asked_database.is_some() && !target.switches_database() {
            return Reply {
                status: Status::Failed,
                text: format!(
                    "A {} connection does not have other databases to open.",
                    target.label()
                ),
            };
        }
        let centre = args
            .table
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        let database = self.elsewhere(asked_database);
        self.open_diagram(
            database.clone(),
            schema.to_string(),
            centre.clone(),
            window,
            cx,
        );
        let Some((name, active_tab)) = self.profile().map(|p| (p.name.clone(), p.session.active))
        else {
            return Reply {
                status: Status::Failed,
                text: "Could not open the ER diagram.".to_string(),
            };
        };
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "tab_id": format_tab_id(active_tab),
                "schema": schema,
                "database": database,
                "centred_on": centre,
            })
            .to_string(),
        }
    }

    fn agent_activate_tab(
        &mut self,
        profile_id: &str,
        args: &CallArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        let raw_tab_id = args.tab_id.as_deref().unwrap_or_default();
        let Some(tab) = parse_tab_id(raw_tab_id) else {
            return Reply {
                status: Status::Failed,
                text: "Invalid `tab_id`: expected `query:<id>` or `object:<id>`.".to_string(),
            };
        };
        if !tab_exists(&self.profiles[index], tab) {
            return Reply {
                status: Status::Failed,
                text: "No open tab with that tab_id exists on this connection.".to_string(),
            };
        }
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        self.activate_tab(tab, window, cx);
        let name = self.profiles[index].name.clone();
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "tab_id": format_tab_id(tab),
                "active": true,
            })
            .to_string(),
        }
    }

    fn agent_close_tab(
        &mut self,
        profile_id: &str,
        args: &CallArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        let raw_tab_id = args.tab_id.as_deref().unwrap_or_default();
        let Some(tab) = parse_tab_id(raw_tab_id) else {
            return Reply {
                status: Status::Failed,
                text: "Invalid `tab_id`: expected `query:<id>` or `object:<id>`.".to_string(),
            };
        };
        if !tab_exists(&self.profiles[index], tab) {
            return Reply {
                status: Status::Failed,
                text: "No open tab with that tab_id exists on this connection.".to_string(),
            };
        }
        if self.profiles[index].session.running(tab) {
            return Reply {
                status: Status::RefusedByGate,
                text: "That tab has a statement running, so it was not closed.".to_string(),
            };
        }
        if let Tab::Query(id) = tab
            && let Some(qt) = self.profiles[index].session.query_tab(id)
            && qt.dirty
        {
            return Reply {
                status: Status::RefusedByGate,
                text: "That tab has unsaved file changes, so it was not closed.".to_string(),
            };
        }
        if self.profiles[index]
            .session
            .results(tab)
            .is_some_and(|results| results.read(cx).delegate().has_pending())
        {
            return Reply {
                status: Status::RefusedByGate,
                text: "That tab has unapplied cell edits, so it was not closed.".to_string(),
            };
        }
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        if self.would_lose_on_close(tab, cx) {
            return Reply {
                status: Status::RefusedByGate,
                text: "That tab has unapplied cell edits, so it was not closed.".to_string(),
            };
        }
        if self.has_unsaved_file(tab) {
            return Reply {
                status: Status::RefusedByGate,
                text: "That tab has unsaved file changes, so it was not closed.".to_string(),
            };
        }
        self.close_now(tab, window, cx);
        let name = self.profiles[index].name.clone();
        Reply {
            status: Status::Executed,
            text: json!({
                "connection": name,
                "tab_id": format_tab_id(tab),
                "closed": true,
            })
            .to_string(),
        }
    }

    fn agent_switch_database(
        &mut self,
        profile_id: &str,
        args: &CallArgs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Reply {
        let Some(index) = self.visible_profile_index(profile_id) else {
            return Reply {
                status: Status::Rejected,
                text: NO_LONGER_AVAILABLE.to_string(),
            };
        };
        let target = self.profiles[index].config.target();
        if !target.switches_database() {
            return Reply {
                status: Status::Failed,
                text: format!(
                    "A {} connection has no other database to switch to.",
                    target.label()
                ),
            };
        }
        let database = args.database.as_deref().unwrap_or_default().trim();
        if database.is_empty() {
            return Reply {
                status: Status::Failed,
                text: "`database` must be non-empty.".to_string(),
            };
        }
        let name = self.profiles[index].name.clone();
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        if self.set_database(database.to_string(), window, cx) {
            Reply {
                status: Status::Executed,
                text: json!({
                    "connection": name,
                    "database": database,
                    "switched": true,
                    "note": "This connection is now hidden from agents because its database changed; re-enable it in DBDelve to continue using it.",
                })
                .to_string(),
            }
        } else {
            let reason = self
                .profile()
                .and_then(|p| p.session.notice.clone())
                .unwrap_or_else(|| "Could not switch the database.".to_string());
            Reply {
                status: Status::Failed,
                text: reason,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_id_round_trips_and_rejects_invalid_strings() {
        assert_eq!(format_tab_id(Tab::Query(0)), "query:0");
        assert_eq!(format_tab_id(Tab::Object(42)), "object:42");
        assert_eq!(parse_tab_id("query:0"), Some(Tab::Query(0)));
        assert_eq!(parse_tab_id("object:42"), Some(Tab::Object(42)));
        for bad in ["", "query:", "object:abc", "tab:1", "query:-1", "Query:1"] {
            assert_eq!(parse_tab_id(bad), None, "{bad:?}");
        }
    }
}
