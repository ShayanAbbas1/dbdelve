//! Workspace & app control tools for the agent bridge.
//!
//! Every tool here operates strictly within DBDelve's visibility boundary
//! ([`Workspace::agent_reachable_profiles`] / [`Workspace::agent_profile`]) and
//! Hard Rule 1 (no existing user SQL buffer is ever edited or executed behind
//! the user's back; `open_query_tab` opens a new untitled tab without running
//! it).
//!
//! Tools that need a `&mut Window` (opening a query tab, a table or a diagram)
//! queue a [`PendingUiAction`] on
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
    agent::{CallFacts, Decision, NO_LONGER_AVAILABLE, TURNED_OFF, elapsed_ms},
    *,
};
use crate::{
    agent::{
        CallArgs, CallId, Reply, Status,
        result::RESULT_BUDGET,
        tools::{TableView, Tool},
    },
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

/// Format a [`Tab`] as the stable string identifier returned by `list_tabs`
/// and accepted by `read_query_tab`.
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

/// One entry of `list_connections`.
#[derive(Serialize)]
struct ConnectionSummary {
    name: String,
    engine: &'static str,
    mode: &'static str,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    database: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tabs: Option<usize>,
}

/// `shape` of all of `items` when it fits the reply budget; otherwise of as
/// many as fit, with how many were left out, so the agent is told rather than
/// handed a list it would take for the whole. A name has no length limit, so
/// even one item may not fit, and then none is listed.
fn fitted<T: Serialize>(items: &[T], shape: impl Fn(&[T]) -> serde_json::Value) -> String {
    let whole = shape(items).to_string();
    if whole.len() <= RESULT_BUDGET {
        return whole;
    }
    let mut fit = items.len();
    loop {
        let mut value = shape(&items[..fit]);
        value["omitted"] = json!(items.len() - fit);
        value["note"] = json!("Not everything fits in one answer: the names are too long.");
        let text = value.to_string();
        if text.len() <= RESULT_BUDGET || fit == 0 {
            return text;
        }
        fit -= 1;
    }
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

/// Said for a tab an agent asked to open while the user had a row edited in
/// Row mode, which leaving the tab would send.
pub(crate) const ROW_EDITED: &str = "The user is editing a row in DBDelve that opening another \
     tab would save, so nothing was opened. Ask the user to save or discard the edit first.";

/// Said for a tab an agent asked to open while the connection form was open.
pub(crate) const FORM_OPEN: &str = "The user has the connection form open in DBDelve, so \
     nothing was opened. Ask the user to finish with it first.";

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
            Tool::OpenQueryTab | Tool::OpenTable | Tool::RenderDashboard => {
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
            // Popped before the read that may find access turned off in
            // another window, so the shutdown's sweep cannot answer it.
            let turned_off =
                self.adopt_saved_visibility_for_read(cx) || self.agent.access_choice == Some(false);
            let still_ok = self
                .sole_profile(&profile_id)
                .is_some_and(|p| p.agent_accessible() && p.config == expected_config);
            if turned_off || !still_ok {
                self.agent_answered(
                    id,
                    tool,
                    Some(profile_name),
                    None,
                    &reply,
                    Reply {
                        status: Status::Rejected,
                        text: if turned_off {
                            TURNED_OFF
                        } else {
                            NO_LONGER_AVAILABLE
                        }
                        .to_string(),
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
            let busy = self.busy_for_agent(cx);
            let answer = match tool {
                _ if let Some(busy) = busy => Reply {
                    status: Status::Failed,
                    text: busy.to_string(),
                },
                // The user can tighten Open tabs while the action is waiting
                // for a window. Only an explicit approval survives Auto → Ask.
                _ if self.settings.agent_policy.tool_level(tool).is_none_or(
                    |level| match level {
                        crate::agent::policy::PolicyLevel::Deny => true,
                        crate::agent::policy::PolicyLevel::Ask => {
                            decision != Some(Decision::Approved)
                        }
                        crate::agent::policy::PolicyLevel::Auto => false,
                    },
                ) =>
                {
                    Reply {
                        status: Status::RefusedByPolicy,
                        text: "Open tabs permission changed. Request this tab again.".into(),
                    }
                }
                Tool::RenderDashboard
                    if !(args.mcp_session.is_some()
                        && matches!(decision, Some(Decision::Approved)))
                        && !args
                            .layout
                            .as_deref()
                            .is_some_and(|s| s.trim_start().starts_with('{')) =>
                {
                    Reply {
                        status: Status::RefusedByGate,
                        text: "Only the user can open a Luau proposal.".into(),
                    }
                }
                Tool::RenderDashboard => {
                    let opened = self
                        .dashboard_request(&profile_id, &args)
                        .and_then(|results| {
                            let refs: Vec<_> = results.iter().collect();
                            self.try_open_agent_boards(
                                &refs,
                                args.layout.clone().unwrap_or_default(),
                                window,
                                cx,
                            )
                        });
                    match opened {
                        Ok(()) => Reply {
                            status: Status::Executed,
                            text: if args.layout.as_deref().is_some_and(|s| s.trim_start().starts_with('{')) {
                                "Dashboard validated and opened in a tab."
                            } else {
                                "User opened the dashboard in a tab. Full snapshot evaluation is pending. Live editing enables inspection."
                            }.into(),
                        },
                        Err(text) => Reply {
                            status: Status::Failed,
                            text,
                        },
                    }
                }
                Tool::OpenQueryTab => self.agent_open_query_tab(&profile_id, &args, window, cx),
                Tool::OpenTable if args.view == Some(TableView::Diagram) => {
                    self.agent_open_diagram(&profile_id, &args, window, cx)
                }
                Tool::OpenTable => self.agent_open_table(&profile_id, &args, window, cx),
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

    /// Only disclose connections this caller can reach, without endpoints or credentials.
    pub(super) fn connections_json(&self, args: &CallArgs) -> String {
        let active_id = self.profile().map(|p| p.id.as_str());
        let connections: Vec<ConnectionSummary> = self
            .agent_choices()
            .into_iter()
            .filter(|(p, _)| self.in_chat_scope(args, &p.id))
            .map(|(profile, reason)| {
                let reason = reason.or_else(|| profile.checked_agent_refusal());
                let files = profile.config.lives_with_its_connection();
                ConnectionSummary {
                    name: profile.name.clone(),
                    engine: profile.config.engine().as_str(),
                    mode: self.agent_access_mode(profile).audit_label(),
                    state: if reason.is_some() {
                        "unavailable"
                    } else {
                        profile_state_str(&profile.state)
                    },
                    reason,
                    note: files.then(|| {
                        let mut note = crate::db::data_file::FILES_NOTE.to_owned();
                        // Without a count, an agent takes the shared files for
                        // all of them, and so does the user it reports to.
                        let private = profile
                            .session
                            .queries
                            .iter()
                            .filter(|tab| tab.data_file().is_some() && !tab.file_shared)
                            .count();
                        if private > 0 {
                            note.push_str(&format!(
                                " {private} more {} open but not shared. Ask for the paths and use open_files, or ask the user to choose Share open files in AI Features.",
                                if private == 1 { "file is" } else { "files are" }
                            ));
                        }
                        let missing =
                            profile.agent_files().filter(|file| !file.current()).count()
                                + profile.absent_files().count();
                        if missing > 0 && reason.is_none() {
                            note.push_str(&format!(
                                " {missing} shared {} moved or unreadable.",
                                if missing == 1 { "file is" } else { "files are" }
                            ));
                        }
                        note
                    }),
                    database: if files {
                        None
                    } else {
                        profile.active_database()
                    },
                    schema: if files {
                        Some("main".into())
                    } else {
                        profile.active_schema().map(str::to_string)
                    },
                    project: self.group_of(&profile.id).map(str::to_string),
                    active: active_id == Some(profile.id.as_str()),
                    tabs: (!files)
                        .then_some(profile.session.queries.len() + profile.session.objects.len()),
                }
            })
            .collect();
        fitted(&connections, |fit| json!({ "connections": fit }))
    }

    fn list_tabs_json(&self, profile_id: &str, cx: &App) -> Result<String, (Status, String)> {
        let Some(profile) = self
            .sole_profile(profile_id)
            .filter(|p| p.agent_accessible())
        else {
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
                            ObjectBody::Board(_) => ("dashboard", false, None, None),
                            ObjectBody::Diagram { .. } => ("diagram", false, None, None),
                            ObjectBody::Routine(_) => ("routine", false, None, None),
                            ObjectBody::Users { .. } => ("users", false, None, None),
                        };
                        tabs.push(TabSummary {
                            tab_id: format_tab_id(Tab::Object(id)),
                            kind,
                            // A Luau title can contain arbitrary snapshot values.
                            // Only the grant-checked dashboard tools share it.
                            title: if matches!(ot.body, ObjectBody::Board(_)) {
                                "Dashboard".into()
                            } else {
                                ot.label().to_string()
                            },
                            active: profile.session.active == Tab::Object(id),
                            dirty,
                            database: ot.database.clone(),
                            schema: (!ot.schema.is_empty()).then(|| ot.schema.clone()),
                            table: (!matches!(ot.body, ObjectBody::Board(_))
                                && !ot.name.is_empty())
                            .then(|| ot.name.clone()),
                            state,
                            rows,
                        });
                    }
                }
            }
        }
        Ok(fitted(
            &tabs,
            |fit| json!({ "connection": profile.name, "tabs": fit }),
        ))
    }

    fn read_query_tab_json(
        &self,
        profile_id: &str,
        tab_id: &str,
        cx: &App,
    ) -> Result<String, (Status, String)> {
        let Some(profile) = self
            .sole_profile(profile_id)
            .filter(|p| p.agent_accessible())
        else {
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
        let full_sql = tab.editor.read(cx).text().to_string();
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
        if !sole.agent_accessible() {
            return None;
        }
        self.profiles.iter().position(|p| p.id == profile_id)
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
        if !self.ensure_front(index, cx) {
            return Reply {
                status: Status::Failed,
                text: "Could not switch to the requested connection.".to_string(),
            };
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
        if !self.ensure_front(index, cx) {
            return Reply {
                status: Status::Failed,
                text: "Could not switch to the requested connection.".to_string(),
            };
        }
        let database = self.elsewhere(asked_database);
        let kind = self
            .profile()
            .map(|profile| relation_kind_in_catalog(profile, database.as_deref(), schema, table))
            .unwrap_or(RelationKind::Table);
        let structure = args.view == Some(TableView::Structure);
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
        if !self.ensure_front(index, cx) {
            return Reply {
                status: Status::Failed,
                text: "Could not switch to the requested connection.".to_string(),
            };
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_past_the_budget_says_what_it_left_out() {
        #[derive(Serialize)]
        struct Named<'a> {
            name: &'a str,
        }
        let shape = |fit: &[Named]| json!({ "connections": fit });
        assert_eq!(
            fitted(&[Named { name: "Orders" }], shape),
            r#"{"connections":[{"name":"Orders"}]}"#
        );
        let long = "n".repeat(RESULT_BUDGET / 3);
        let many: Vec<_> = (0..5).map(|_| Named { name: &long }).collect();
        let text = fitted(&many, shape);
        assert!(text.len() <= RESULT_BUDGET, "{}", text.len());
        let read: serde_json::Value = serde_json::from_str(&text).expect("the answer is JSON");
        assert_eq!(read["connections"].as_array().map(Vec::len), Some(2));
        assert_eq!(read["omitted"], 3);
        let huge = "n".repeat(RESULT_BUDGET * 2);
        let text = fitted(&[Named { name: &huge }], shape);
        assert!(text.len() <= RESULT_BUDGET, "{}", text.len());
    }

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
