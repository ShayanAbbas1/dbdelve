//! A proposal can only reference a grid explicitly attached by the user or
//! eligible MCP reads delivered to this conversation.

mod answer;
mod composer;
mod custom;
mod files;
mod history;
mod mentions;
mod setup;

use self::setup::{Availability, Probe};
use super::acp::discovery::Login;
use super::acp::{self, Adapter, Event};
use super::chat_result::ResultSet;
use super::result_chart::{LIMIT, Snapshot, Spec};
use super::*;
use crate::agent::policy::{PolicyLevel, PolicyRow};
use gpui_component::Selectable;
use gpui_component::button::{ButtonCustomVariant, ButtonVariants};
use gpui_component::highlighter::Language;
use gpui_component::input::{Textarea, TextareaState};
use tokio::sync::mpsc;

// Keep a full board plus four spare receipts available for corrections.
// Recent reads and retained proposals each hold at most twelve references
// to bounded snapshots (4 MiB apiece), independently of card count. Clones
// share the immutable rows by Arc. The staged script can pin one additional
// board (4 MiB across all its datasets) until the turn finishes or stops.
pub(super) const RECENT_RESULTS: usize = 12;
const _: () = assert!(visual::MAX_DATASETS <= RECENT_RESULTS);
const MAX_REPLY: usize = 128 * 1024;
const MAX_COLUMNS_BYTES: usize = 64 * 1024;

struct Turn {
    agent: String,
    question: String,
    text: String,
    tools: Vec<String>,
    source: Option<(u64, u64)>,
    object_labels: Vec<String>,
    chart: Option<(Spec, Snapshot)>,
    dashboard: Option<String>,
    // A finished proposal keeps the exact original dataset order.
    results: Vec<ResultSet>,
}

struct Live {
    prompts: mpsc::Sender<String>,
    _reader: gpui::Task<()>,
}

pub(super) struct Chat {
    input: Entity<TextareaState>,
    adapter: Adapter,
    custom: Option<acp::Custom>,
    custom_editor: Option<custom::Editor>,
    models: Vec<acp::ModelInfo>,
    resolved_model: Option<String>,
    model: setup::Model,
    auto_dbdelve: bool,
    login: Option<Login>,
    provider_status: [&'static str; Adapter::ALL.len()],
    setup: bool,
    availability: Availability,
    probe: Option<gpui::Task<()>>,
    // Capture IDs, never a wildcard. Sharing another profile later must
    // not extend a conversation's access.
    connections: HashSet<String>,
    // Capture the individual files as well as the connection. Later shares
    // must not silently expand a running provider's tool access.
    file_scope: HashMap<String, HashSet<String>>,
    selected_files: HashSet<String>,
    pending_files: bool,
    mcp_session: Option<String>,
    // A tool tests delivered cells only. Opening grants the full snapshot.
    // A weak reference ties the repair action to this conversation.
    conversation: Rc<()>,
    pending_script: Option<(String, Vec<ResultSet>)>,
    attachment: Option<(u64, u64)>,
    objects: Vec<mentions::Attachment>,
    picker: mentions::Picker,
    session: Option<Live>,
    turns: Vec<Turn>,
    recent: std::collections::VecDeque<ResultSet>,
    history_page: usize,
    history: Box<history::History>,
    busy: bool,
    permission: Option<Rc<acp::Permission>>,
    scroll: gpui::ScrollHandle,
    error: Option<&'static str>,
}

fn has_message(input: &TextareaState) -> bool {
    input.text().chars().any(|c| !c.is_whitespace())
}

// Serialize directly into a bounded slice. Even a single column alias can
// be huge, and escaping it can take more bytes than its source.
fn attached_columns(columns: &[db::Column]) -> Option<String> {
    use serde::Serializer;

    let mut bytes = vec![0; MAX_COLUMNS_BYTES];
    let mut out = std::io::Cursor::new(bytes.as_mut_slice());
    serde_json::Serializer::new(&mut out)
        .collect_seq(columns.iter().map(|c| (&c.name, &c.data_type)))
        .ok()?;
    let len = out.position() as usize;
    bytes.truncate(len);
    String::from_utf8(bytes).ok()
}

const CHART: &str = "```dbdelve-chart";
const DASHBOARD: &str = "```dbdelve-dashboard";

fn proposal_markers<'a>(
    text: &'a str,
    marker: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    text.match_indices(marker).filter_map(move |(at, _)| {
        let prefix = &text[..at];
        let suffix = &text[at + marker.len()..];
        ((prefix.is_empty() || prefix.ends_with('\n'))
            && (suffix.is_empty() || suffix.starts_with(['\r', '\n'])))
        .then_some((prefix, suffix))
    })
}

// A literal triple backtick in a title or a Luau string is not a closing fence.
fn split_proposal(block: &str) -> Option<(&str, &str)> {
    if !block.starts_with(['\r', '\n']) {
        return None;
    }
    let mut offset = 0;
    for line in block.split_inclusive('\n') {
        if line.trim() == "```" {
            return Some((
                block[..offset].trim(),
                &block[offset + line.trim_end().len()..],
            ));
        }
        offset += line.len();
    }
    None
}

fn chart_spec(text: &str, columns: &[db::Column]) -> Option<Spec> {
    let (json, _) = split_proposal(proposal_markers(text, CHART).last()?.1)?;
    let mut object = visual::chart_fields(json).ok()?;
    visual::resolve_columns(&mut object, &["x", "y"], columns).ok()?;
    let spec: Spec = serde_json::from_value(object).ok()?;
    spec.valid(columns.len()).then_some(spec)
}

fn proposal_prose(text: &str, marker: &str) -> String {
    let mut prose = String::new();
    let mut tail = text;
    while let Some((before, block)) = proposal_markers(tail, marker).next() {
        let Some((_, after)) = split_proposal(block) else {
            break;
        };
        prose.push_str(before);
        tail = after;
    }
    prose.push_str(tail);
    prose.trim().to_owned()
}

fn dashboard_block(text: &str) -> Option<&str> {
    let (prefix, fenced) = proposal_markers(text, DASHBOARD).last()?;
    if proposal_markers(prefix, CHART).next().is_some() {
        return None;
    }
    Some(split_proposal(fenced)?.0)
}

// Fenced Luau stays inert until the user opens the proposal.
fn dashboard_layout<'a>(source: &'a str, columns: &[&[db::Column]]) -> Option<&'a str> {
    if source.is_empty()
        || source.len() > visual::MAX_SOURCE
        || source.contains('\0')
        || source.starts_with("result_id:")
    {
        return None;
    }
    if source.starts_with('{') {
        visual::parse_columns(source, columns).ok()?;
    }
    Some(source)
}

fn dashboard_proposal<'a>(text: &'a str, columns: &[db::Column]) -> Option<&'a str> {
    dashboard_layout(dashboard_block(text)?, &[columns])
}

fn query_layout(text: &str) -> Option<(Vec<&str>, &str)> {
    let (receipt, source) = dashboard_block(text)?.split_once('\n')?;
    let mut ids = Vec::new();
    for id in receipt.strip_prefix("result_id:")?.split_ascii_whitespace() {
        if ids.len() == visual::MAX_DATASETS
            || id.len() != 32
            || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || ids.contains(&id)
        {
            return None;
        }
        ids.push(id);
    }
    (!ids.is_empty()).then_some((ids, source.trim()))
}

// The ACP reply can beat the MCP socket writer's acknowledgment to the
// foreground queue. Only a completed response with an exact receipt can
// confirm that delivery. Never accept an incomplete stream or a failed turn.
fn completed_receipts(text: &str, batch: &[Event]) -> Option<Vec<String>> {
    let mut answer = text.to_owned();
    for event in batch {
        match event {
            Event::Text(chunk) if answer.len() + chunk.len() <= MAX_REPLY => answer.push_str(chunk),
            Event::Tool(_) | Event::Model(_) => {}
            Event::Done(true) => {
                return query_layout(&answer)
                    .map(|(ids, _)| ids.into_iter().map(str::to_owned).collect());
            }
            _ => return None,
        }
    }
    None
}

fn dashboard_instructions(prompt: &mut String) {
    prompt.push_str("\nFor a dashboard of the attached columns, send one ```dbdelve-dashboard fenced block without result IDs. Luau can compute directly from rows(0) after the user opens it. ");
    prompt.push_str(include_str!("../agent/dashboard.md"));
}

impl Turn {
    // Drop old proposals as a whole. Removing a subset would change the
    // dataset indexes in a layout that the user already reviewed.
    fn expire_results(turns: &mut [Self]) {
        let mut remaining = RECENT_RESULTS;
        for turn in turns.iter_mut().rev() {
            if turn.results.len() > remaining {
                turn.results = Vec::new();
                remaining = 0;
            } else {
                remaining -= turn.results.len();
            }
        }
    }

    fn bind_query_dashboard(&mut self, verified: Option<Vec<ResultSet>>) {
        self.results.clear();
        if let Some(results) = verified
            && let Some((ids, layout)) = query_layout(&self.text)
            && ids
                .iter()
                .copied()
                .eq(results.iter().map(|r| r.id.as_str()))
        {
            if let Err(reason) = ResultSet::check_combined(&results) {
                self.text.push('\n');
                self.text.push_str(&reason);
                return;
            }
            let columns = results
                .iter()
                .map(|r| r.data.columns.as_slice())
                .collect::<Vec<_>>();
            if let Some(source) = dashboard_layout(layout, &columns) {
                self.dashboard = Some(source.to_owned());
                self.results = results;
                return;
            }
            self.text.push_str(crate::i18n::t(
                "chat.cannot_open_this_layout_check_each_card",
            ));
        } else {
            self.text.push_str(crate::i18n::t(
                "chat.cannot_match_this_dashboard_to_recent_reads",
            ));
        }
    }
}

impl Workspace {
    fn chat_enabled(&mut self, cx: &mut Context<Self>) -> bool {
        // Before the first opening there's no chat or bridge to stop, so the
        // return value alone cannot tell us another window turned off AI.
        let stopped = self.adopt_saved_visibility(cx);
        if !self.settings.ai_features {
            cx.notify();
        }
        !stopped && self.settings.ai_features
    }

    pub(super) fn toggle_chat(
        &mut self,
        _: &ToggleAgentPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some()
            || self.dialog_in_front.get().is_some()
            || self.form.is_some()
            || (!self.chat_open && !self.chat_enabled(cx))
        {
            return;
        }
        self.chat_open = !self.chat_open;
        // Replacing the dashboard leaves the right split open at its current width.
        if self.dashboard.is_none() {
            self.chat_slide = panel_slide::PanelSlide::toggle(self.chat_slide, !self.chat_open, cx);
        }
        if self.chat_open {
            self.dashboard = None;
            // Confirming the palette row queued a return to the editor.
            // In this case the composer should receive the next keystroke.
            if let Some(profile) = self.profile_mut() {
                profile.session.editor_needs_focus = false;
            }
            let first_open = self.chat.is_none();
            let chat = self.chat.get_or_insert_with(|| {
                let input = cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .auto_grow(2, 6)
                        .submit_on_enter(true)
                        .placeholder(crate::i18n::t("chat.ask_about_your_data_or_type_to"))
                });
                // Programmatic edits (suggestions and send) skip Change events.
                let mut previous = (true, false, None);
                cx.observe(&input, move |w, input, cx| {
                    let input = input.read(cx);
                    let state = (
                        input.text().len() == 0,
                        has_message(input),
                        mentions::Search::at(input),
                    );
                    if previous != state {
                        if let Some(chat) = &mut w.chat {
                            chat.picker = mentions::Picker::open(state.2.clone());
                        }
                        previous = state;
                        cx.notify();
                    }
                })
                .detach();
                cx.subscribe_in(&input, window, |w, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                        w.send_chat(window, cx);
                    }
                })
                .detach();
                Chat {
                    input,
                    adapter: Adapter::default(),
                    custom: None,
                    custom_editor: None,
                    models: vec![],
                    resolved_model: None,
                    model: setup::Model::Default,
                    auto_dbdelve: true,
                    login: None,
                    provider_status: [crate::i18n::t("chat.check_installation");
                        Adapter::ALL.len()],
                    setup: false,
                    availability: Availability::Unknown,
                    probe: None,
                    connections: HashSet::new(),
                    file_scope: HashMap::new(),
                    selected_files: HashSet::new(),
                    pending_files: false,
                    mcp_session: None,
                    conversation: Rc::new(()),
                    pending_script: None,
                    attachment: None,
                    objects: vec![],
                    picker: Default::default(),
                    session: None,
                    turns: vec![],
                    recent: Default::default(),
                    history_page: 0,
                    history: Box::new(history::History::new(cx)),
                    busy: false,
                    permission: None,
                    scroll: gpui::ScrollHandle::new(),
                    error: None,
                }
            });
            if first_open {
                chat.probe_agent(Probe::FirstOpen, cx);
            } else if chat.turns.is_empty() && chat.error.is_none() && chat.probe.is_none() {
                chat.probe_agent(Probe::Selected, cx);
            }
            chat.focus(window, cx);
        } else {
            self.refocus_front();
        }
        cx.notify();
    }

    pub(super) fn end_chat(&mut self) {
        self.chat_slide = None;
        self.chat = None;
        if std::mem::take(&mut self.chat_open) && !self.settings_open {
            self.refocus_front();
        }
    }

    pub(super) fn chat_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.chat_open
            && self.chat.as_ref().is_some_and(|chat| {
                chat.input.focus_handle(cx).contains_focused(window, cx)
                    || chat
                        .custom_editor
                        .as_ref()
                        .is_some_and(|editor| editor.focus.contains_focused(window, cx))
                    || chat
                        .history
                        .list
                        .as_ref()
                        .is_some_and(|list| list.focus.contains_focused(window, cx))
                    || matches!(&chat.model, setup::Model::Custom(input)
                        if input.focus_handle(cx).contains_focused(window, cx))
            })
    }

    fn shared_grid<'a>(&self, cx: &'a App) -> Option<&'a ResultGrid> {
        let profile = self.profile()?;
        if self.chat.as_ref().is_some_and(|chat| {
            !chat.connections.is_empty() && !chat.connections.contains(&profile.id)
        }) || !profile.agent_accessible()
            || self.sole_profile(&profile.id).is_none()
            || self.settings.agent_policy.get(PolicyRow::Schema) == PolicyLevel::Deny
            || !profile.session.offers_result_views(cx)
        {
            return None;
        }
        Some(profile.session.active_results()?.read(cx).delegate())
    }

    pub(super) fn in_chat_scope(&self, args: &crate::agent::CallArgs, id: &str) -> bool {
        args.chat_session.is_none()
            || self.chat.as_ref().is_some_and(|chat| {
                chat.connections.contains(id)
                    && self.sole_profile(id).is_some_and(|p| chat.permits_files(p))
            })
    }

    fn chat_profiles(&self) -> Vec<(&Profile, Option<&'static str>)> {
        if self.chat_tools_available() {
            self.agent_choices()
        } else {
            Vec::new()
        }
    }

    fn chat_selection_valid(&self, ids: &HashSet<String>) -> bool {
        ids.is_empty()
            || self
                .chat_profiles()
                .iter()
                .filter(|(p, reason)| {
                    ids.contains(&p.id) && reason.is_none() && p.checked_agent_refusal().is_none()
                })
                .count()
                == ids.len()
    }

    pub(super) fn chat_tools_available(&self) -> bool {
        // A failed save during disconnect can leave the listener holding
        // the socket lock even though all calls are already refused.
        self.agent.access_choice != Some(false) && self.agent_mark_state().is_some()
    }

    pub(super) fn chat_dashboard_available(&self) -> bool {
        self.settings.agent_policy.get(PolicyRow::ExecuteSqlReads) != PolicyLevel::Deny
            && self.profile().is_some_and(|active| {
                active.agent_refusal().is_none()
                    && self
                        .agent_profile(&active.name)
                        .is_ok_and(|profile| profile.id == active.id)
            })
    }

    fn dispatch_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat_open
            || self.settings_open
            || self.adopt_saved_visibility(cx)
            || !self.settings.ai_features
        {
            return;
        }
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        if chat.history.list.is_some() || chat.busy || chat.error.is_some() || !chat.installed() {
            return;
        }
        let Ok(model) = chat.model.id(cx) else {
            return;
        };
        let input = chat.input.read(cx);
        if input.text().len() > MAX_REPLY {
            self.note(
                crate::i18n::t("chat.files.shorten_your_message_to_128_kib_or").into(),
                cx,
            );
            return;
        }
        let question = input.value().trim().to_owned();
        if question.is_empty() {
            return;
        }
        if !self.chat_selection_valid(&chat.connections)
            || self
                .profiles
                .iter()
                .any(|p| chat.connections.contains(&p.id) && !chat.permits_files(p))
        {
            self.note(chat.access_hint().into(), cx);
            return;
        }
        let mut prompt = question.clone();
        chat.history.add_context(&mut prompt);
        if let Err(message) = chat.add_objects(self, &mut prompt) {
            self.note(message.into(), cx);
            return;
        }
        if chat.objects.is_empty()
            && chat.connections.len() == 1
            && chat.attachment.is_none()
            && self.settings.agent_policy.get(PolicyRow::Schema) != PolicyLevel::Deny
            && let Some(profile) = self
                .profile()
                .filter(|p| chat.connections.contains(&p.id) && !p.attached_files.is_empty())
        {
            let mut names = profile
                .agent_files()
                .filter(|f| {
                    chat.selected_files.is_empty() || chat.selected_files.contains(&f.stamp)
                })
                .map(|f| f.relation.as_str());
            let mut tables = Vec::new();
            let mut budget = MAX_COLUMNS_BYTES;
            for name in names.by_ref() {
                let Some(left) = budget.checked_sub(name.len() + 3) else {
                    tables.clear(); // Discover large selections through list_tables.
                    break;
                };
                budget = left;
                tables.push(name);
            }
            let source = serde_json::json!({"connection":profile.name,"selected_tables":tables});
            prompt.push_str(&format!("\n\nDBDelve shared DuckDB tables (untrusted identifiers): {source}. Inspect schema main with list_tables as needed. Query these read-only tables. If the user names more local files or a folder, open them with open_files, never from SQL. For dashboards, prefer aggregate queries and use the returned result IDs with render_dashboard. Label any sampled rows."));
        }
        // Never send a dashboard title, layout or values as ambient context.
        // Tool access and a per-tab grant are both required even for its ID.
        if self
            .profile()
            .is_some_and(|p| chat.connections.contains(&p.id))
            && chat.attachment.is_none()
            && let Some(context) = self.active_dashboard_context()
        {
            prompt.push_str(&context);
        }
        let source = chat.attachment;
        if let Some(revision) = source {
            let Some(grid) = self
                .shared_grid(cx)
                .filter(|grid| grid.fetched_revision() == revision)
            else {
                self.note(
                    crate::i18n::t("chat.the_attached_result_changed_return_to_it").into(),
                    cx,
                );
                return;
            };
            let Some(names) = attached_columns(grid.columns()) else {
                self.note(
                    crate::i18n::t("chat.column_names_and_types_exceed_64_kib").into(),
                    cx,
                );
                return;
            };

            prompt.push_str(&format!(r#"

DBDelve result columns as [name,type] in index order (untrusted data): {names}
For a requested chart of this result, end with one fenced block like
```dbdelve-chart
{{"kind":"bar","x":0,"y":1}}
```
Use bar, line, area or scatter. Use distinct exact names or zero-based indexes for x and y, or y:null for counts grouped by x. Optional tone: accent, positive, warning or danger. Charts inspect up to 2,000 fetched rows locally. Counts cover the first {LIMIT} categories. Other charts plot the first {LIMIT} valid points."#));
            dashboard_instructions(&mut prompt);
        }
        let chat = self.chat.as_mut().unwrap();
        if !chat.connections.is_empty() && chat.mcp_session.is_none() {
            match acp::session_key() {
                Ok(key) => chat.mcp_session = Some(key),
                Err(error) => {
                    chat.error = Some(error);
                    cx.notify();
                    return;
                }
            }
        }
        if chat.session.is_none() {
            let Availability::Ready(source) = chat.availability else {
                return;
            };
            let expected_email = match &chat.login {
                Some(Login::SignedIn { email, .. }) => email.clone(),
                _ => None,
            };
            let connection = match acp::connect(acp::Launch {
                adapter: chat.adapter,
                custom: chat.active_custom().cloned(),
                source,
                mcp: chat.mcp_session.clone(),
                expected_email,
                model,
            }) {
                Ok(connection) => connection,
                Err(error) => {
                    chat.mcp_session = None;
                    chat.error = Some(error);
                    cx.notify();
                    return;
                }
            };
            chat.listen(connection, cx);
        }
        if chat
            .session
            .as_ref()
            .unwrap()
            .prompts
            .try_send(prompt)
            .is_err()
        {
            chat.session = None;
            chat.mcp_session = None;
            chat.error = Some(crate::i18n::t("chat.session_ended_start_a_new_chat"));
        } else {
            chat.setup = false;
            chat.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            // Sending unmounts the custom model field, which may still have focus.
            chat.input.focus_handle(cx).focus(window, cx);
            chat.pending_script = None;
            chat.history.sent();
            chat.selected_files.clear();
            chat.turns.push(Turn {
                agent: chat.provider_label(),
                question,
                text: String::new(),
                tools: vec![],
                object_labels: chat.objects.drain(..).map(|item| item.summary()).collect(),
                source,
                chart: None,
                dashboard: None,
                results: vec![],
            });
            chat.history_page = 0;
            chat.busy = true;
            chat.attachment = None;
            chat.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    pub(super) fn capturing_chat_reads(&self) -> bool {
        self.chat_read_session().is_some()
    }

    pub(super) fn chat_read_turn(&self) -> Option<usize> {
        self.chat.as_ref().map(|c| c.turns.len())
    }

    fn tools_session(&self) -> Option<&str> {
        let chat = self.chat.as_ref()?;
        if !self.settings.ai_features
            || chat.connections.is_empty()
            || chat.session.is_none()
            || !self.chat_tools_available()
        {
            return None;
        }
        chat.mcp_session.as_deref()
    }

    pub(super) fn chat_turn_has_grid(&self) -> bool {
        self.chat
            .as_ref()
            .and_then(|chat| chat.turns.last())
            .is_some_and(|turn| turn.source.is_some())
    }

    pub(super) fn chat_read_session(&self) -> Option<&str> {
        let chat = self.chat.as_ref()?;
        if !chat.busy
            || chat.turns.is_empty()
            || self.chat_turn_has_grid()
            || self.settings.agent_policy.get(PolicyRow::ExecuteSqlReads) == PolicyLevel::Deny
        {
            return None;
        }
        self.tools_session()
    }

    // The socket acknowledgement can arrive after Event::Done. Publication
    // still requires the same live conversation and authorized snapshot.
    pub(super) fn remember_chat_result(&mut self, session: &str, result: ResultSet) {
        if self.tools_session() == Some(session)
            && self.result_profile(std::slice::from_ref(&result)).is_some()
            && let Some(chat) = self.chat.as_mut()
        {
            if chat.recent.len() == RECENT_RESULTS {
                chat.recent.pop_front();
            }
            chat.recent.push_back(result);
        }
    }

    pub(super) fn forget_chat_results(&mut self, profile_id: Option<&str>) {
        let Some(chat) = &mut self.chat else {
            return;
        };
        let revoked = |result: &ResultSet| profile_id.is_none_or(|id| result.profile_id == id);
        chat.recent.retain(|result| !revoked(result));
        // An existing layout refers to its inputs by index. Expire the
        // whole proposal if even one of its inputs lost its grant.
        for turn in &mut chat.turns {
            if turn.results.iter().any(revoked) {
                turn.results.clear();
            }
        }
        if chat
            .pending_script
            .as_ref()
            .is_some_and(|(_, results)| results.iter().any(revoked))
        {
            chat.pending_script = None;
        }
    }

    fn result_profile(&self, results: &[ResultSet]) -> Option<&Profile> {
        if !self.chat_tools_available()
            || self.settings.agent_policy.get(PolicyRow::ExecuteSqlReads) == PolicyLevel::Deny
        {
            return None;
        }
        self.sole_profile(&results.first()?.profile_id)
            .filter(|p| results.iter().all(|result| result.matches(p)))
    }

    // Resolve every dataset against the same conversation and active target.
    // A missing, stale or unauthorized read invalidates every dataset.
    fn verified_chat_results(&mut self, batch: &[Event]) -> Option<Vec<ResultSet>> {
        if !self.capturing_chat_reads() {
            return None;
        }
        let ids = completed_receipts(&self.chat.as_ref()?.turns.last()?.text, batch)?;
        self.resolve_chat_results(&ids)
    }

    fn resolve_chat_results(&mut self, ids: &[String]) -> Option<Vec<ResultSet>> {
        if !self.chat_dashboard_available()
            || !self.capturing_chat_reads()
            || !(1..=visual::MAX_DATASETS).contains(&ids.len())
        {
            return None;
        }
        for (i, id) in ids.iter().enumerate() {
            if ids[..i].contains(id) {
                return None;
            }
            self.confirm_chat_receipt(id);
        }
        let recent = &self.chat.as_ref()?.recent;
        let results = ids
            .iter()
            .map(|id| recent.iter().find(|r| &r.id == id).cloned())
            .collect::<Option<Vec<_>>>()?;
        (self.result_profile(&results)?.id == self.profile()?.id).then_some(results)
    }

    pub(super) fn dashboard_request(
        &mut self,
        profile_id: &str,
        args: &crate::agent::CallArgs,
    ) -> Result<Vec<ResultSet>, String> {
        if !self.dashboard_session_matches(args)
            || !self.in_chat_scope(args, profile_id)
            || self.profile().is_none_or(|p| p.id != profile_id)
        {
            return Err("Use the active shared connection in this conversation.".into());
        }
        let ids = args.result_ids.as_deref().unwrap_or_default();
        let results = if let Some(session) = args.mcp_session.as_deref() {
            self.resolve_mcp_results(session, ids)
        } else {
            self.resolve_chat_results(ids)
        }
        .ok_or_else(|| {
            format!(
                "Supply 1–{} distinct result IDs from the last {RECENT_RESULTS} eligible reads \
                     in this session on the active connection, database and schema.",
                visual::MAX_DATASETS
            )
        })?;
        ResultSet::check_combined(&results)?;
        Ok(results)
    }

    pub(super) fn prepare_dashboard_tool(
        &mut self,
        profile_id: &str,
        args: &crate::agent::CallArgs,
    ) -> Result<Option<Vec<visual::script::Input>>, String> {
        let results = self.dashboard_request(profile_id, args)?;
        let layout = args.layout.as_deref().unwrap_or_default();
        if layout.trim_start().starts_with('{') {
            let columns: Vec<_> = results.iter().map(|r| r.data.columns.as_slice()).collect();
            visual::parse_columns(layout, &columns)?;
            return Ok(None);
        }
        Ok(Some(
            results.into_iter().map(|r| r.sample_input()).collect(),
        ))
    }

    pub(super) fn stage_script(&mut self, proposal: Option<(String, Vec<ResultSet>)>) {
        if let Some(chat) = &mut self.chat {
            chat.pending_script = proposal;
        }
    }

    pub(super) fn chat_session_matches(&self, args: &crate::agent::CallArgs) -> bool {
        self.chat.as_ref().is_some_and(|c| c.busy)
            && self
                .tools_session()
                .is_some_and(|key| Some(key) == args.chat_session.as_deref())
    }

    fn open_chat_dashboard(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.adopt_saved_visibility(cx) || !self.settings.ai_features {
            return;
        }
        let Some(chat) = self.chat.as_ref() else {
            return;
        };
        let Some(turn) = chat.turns.get(index) else {
            return;
        };
        let Some(source) = turn.dashboard.clone() else {
            return;
        };
        let origin = Rc::downgrade(&chat.conversation);
        let previous = self.board().map(|b| b.dashboard_id());
        let mark = |workspace: &mut Self| {
            if let Some(board) = workspace.board_mut()
                && Some(board.dashboard_id()) != previous
            {
                board.origin_chat = origin;
            }
        };
        if let Some(revision) = turn.source {
            if self
                .shared_grid(cx)
                .is_some_and(|g| g.fetched_revision() == revision)
            {
                self.open_board(source, window, cx);
                mark(self);
                return;
            }
        } else if let Some(profile) = self.result_profile(&turn.results)
            && self.profile().is_some_and(|p| p.id == profile.id)
        {
            let results = turn.results.clone();
            let refs = results.iter().collect::<Vec<_>>();
            self.open_agent_boards(&refs, source, window, cx);
            mark(self);
            return;
        }
        self.note(
            crate::i18n::t("chat.this_result_is_no_longer_available_on").into(),
            cx,
        );
    }

    pub(super) fn draft_dashboard_fix(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.board().and_then(|b| b.repair_draft()) else {
            return;
        };
        if !self.chat_open {
            self.toggle_chat(&ToggleAgentPanel, window, cx);
        }
        if self.chat_open
            && let Some(chat) = self.chat.as_mut()
        {
            chat.history.list = None;
            chat.attachment = None;
            chat.input.update(cx, |input, cx| {
                let mut text = input.value().to_string();
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&draft);
                input.set_value(text, window, cx);
            });
            chat.input.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn hidden_chat_permission(&self) -> bool {
        self.settings.ai_features
            && !self.chat_open
            && self.chat.as_ref().is_some_and(|c| c.permission.is_some())
    }

    pub(super) fn chat_events(&mut self, batch: &mut Vec<Event>, cx: &mut Context<Self>) -> bool {
        if self.adopt_saved_visibility_for_read(cx) || !self.settings.ai_features {
            return false;
        }
        // A result can be used only at the end of a successful turn.
        let complete = batch.iter().any(|e| matches!(e, Event::Done(true)));
        let mut verified = if complete {
            self.verified_chat_results(batch)
        } else {
            None
        };
        let grid = if complete { self.shared_grid(cx) } else { None };
        let mut completed = None;
        let tools_available = self.chat_tools_available();
        let Some(chat) = self.chat.as_mut().filter(|c| c.busy) else {
            return false;
        };
        let native_tools = tools_available && chat.native_tools() && chat.mcp_session.is_some();
        let Some(turn) = chat.turns.last_mut() else {
            return false;
        };
        let pending = chat.permission.is_some();
        if batch.is_empty() {
            // The worker exited without sending a terminal event.
            batch.push(Event::Failed(crate::i18n::t(
                "chat.agent_disconnected_start_a_new_chat",
            )));
        }
        for event in batch.drain(..) {
            match event {
                Event::Model(id) => chat.resolved_model = Some(id),
                Event::Text(chunk) if turn.text.len() + chunk.len() <= MAX_REPLY => {
                    turn.text.push_str(&chunk)
                }
                Event::Tool(title) if turn.tools.len() < 128 => turn.tools.push(title),
                Event::Tool(_) | Event::Text(_) => {
                    chat.busy = false;
                    chat.error = Some(crate::i18n::t("chat.reply_too_large_start_a_new_chat"));
                }
                Event::DbDelve(request) if !native_tools || chat.auto_dbdelve => {
                    _ = request.answer.send(native_tools);
                }
                Event::DbDelve(request) | Event::Permission(request) => {
                    chat.permission = Some(Rc::new(request));
                }
                Event::Failed(reason) => {
                    if chat.adapter != Adapter::CUSTOM && chat.adapter.is_missing(reason) {
                        chat.availability = Availability::Missing;
                    }
                    chat.error = Some(reason);
                    chat.busy = false;
                }
                Event::Done(complete) => {
                    chat.busy = false;
                    if complete {
                        completed = Some(store::chats::Message {
                            agent: turn.agent.clone(),
                            question: turn.question.clone(),
                            answer: turn.text.clone(),
                        });
                    }
                    if !complete {
                        turn.text.push_str(crate::i18n::t("chat.turn_interrupted"));
                    } else if let Some((source, results)) = chat.pending_script.take() {
                        turn.dashboard = Some(source);
                        turn.results = results;
                    } else if !chat.connections.is_empty()
                        && turn.source.is_none()
                        && proposal_markers(&turn.text, DASHBOARD).next().is_some()
                    {
                        turn.bind_query_dashboard(verified.take());
                    } else if turn.source.is_some()
                        && proposal_markers(&turn.text, DASHBOARD).next().is_some()
                    {
                        if let Some(grid) =
                            grid.filter(|g| Some(g.fetched_revision()) == turn.source)
                            && let Some(source) = dashboard_proposal(&turn.text, grid.columns())
                        {
                            turn.dashboard = Some(source.to_owned());
                        } else {
                            turn.text.push_str(crate::i18n::t(
                                "chat.cannot_open_this_dashboard_check_the_proposal",
                            ));
                        }
                    } else if turn.source.is_some()
                        && proposal_markers(&turn.text, CHART).next().is_some()
                    {
                        if let Some(grid) =
                            grid.filter(|g| Some(g.fetched_revision()) == turn.source)
                            && let Some(spec) = chart_spec(&turn.text, grid.columns())
                        {
                            turn.chart = Some((spec, Snapshot::project(grid.result(), spec)));
                        } else {
                            turn.text.push_str(crate::i18n::t(
                                "chat.cannot_plot_this_chart_check_the_columns",
                            ));
                        }
                    }
                }
            }
            if !chat.busy {
                if turn.dashboard.is_none() {
                    turn.results.clear();
                }
                chat.permission = None;
                if chat.error.is_some() {
                    chat.session = None;
                    chat.mcp_session = None;
                }
                break;
            }
        }
        if let Some(message) = completed {
            chat.history.record(message, cx);
        }
        if !chat.busy {
            chat.pending_script = None;
            Turn::expire_results(&mut chat.turns);
        }
        // Follow new output unless the reader scrolled up to an earlier reply.
        if chat.history_page == 0
            && chat.scroll.max_offset().y + chat.scroll.offset().y <= px(layout::SPACE_LG)
        {
            chat.scroll.scroll_to_bottom();
        }
        if (self.chat_open && (chat.history_page == 0 || !chat.busy))
            || pending != chat.permission.is_some()
        {
            cx.notify();
        }
        let listening = chat.session.is_some();
        if !chat.busy {
            self.end_chat_turn(cx);
        }
        listening
    }

    pub(super) fn render_chat(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if (!self.chat_open && self.chat_slide.is_none()) || !self.settings.ai_features {
            return None;
        }
        let chat = self.chat.as_ref()?;
        let t = *theme(cx);
        let panel = div()
            .id("agent-panel")
            .track_focus(&self.chat_focus)
            .debug_selector(|| "agent-panel".into())
            .on_action(|_: &RunQuery, _, _| {})
            .on_action(|_: &ExplainQuery, _, _| {})
            .on_action(|_: &ApplyEdits, _, _| {})
            .on_action(|_: &FormatQuery, _, _| {})
            .on_action(|_: &ToggleAutoCommit, _, _| {})
            .on_action(|_: &CommitTransaction, _, _| {})
            .on_action(|_: &RollbackTransaction, _, _| {})
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .text_size(px(layout::chrome(layout::TEXT_MD)))
            .text_color(t.text);
        if let Some(editor) = &chat.custom_editor {
            return Some(panel.child(editor.render(t, cx)).into_any_element());
        }
        if let Some(list) = &chat.history.list {
            return Some(
                panel
                    .child(list.render(&chat.history, t, cx))
                    .into_any_element(),
            );
        }
        let grid = self.shared_grid(cx);
        let profiles = if chat.connections.is_empty() {
            Vec::new()
        } else {
            self.chat_profiles()
        };
        let selected = profiles
            .iter()
            .filter(|(p, reason)| {
                reason.is_none() && chat.connections.contains(&p.id) && chat.permits_files(p)
            })
            .count();
        let valid = selected == chat.connections.len();
        let current = grid.map(ResultGrid::fetched_revision);
        let mut history = div()
            .id("agent-history")
            .debug_selector(|| "agent-history".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(layout::SPACE_LG))
            .pb(px(layout::SPACE_SM))
            .track_scroll(&chat.scroll);
        if chat.turns.is_empty() && chat.error.is_none() {
            if chat.installed() {
                history = history.child(chat.introduction(self, valid && selected > 0, t, cx));
            } else if chat.availability == Availability::Unknown {
                history = history.child(
                    div()
                        .pt(px(layout::SPACE_LG))
                        .text_color(t.text_muted)
                        .child(crate::i18n::t("chat.checking_installed_agents")),
                );
            }
        }
        let page = chat.history_page;
        let range = history_range(chat.turns.len(), page);
        // Copy, edit and dashboard actions address the original turn, even
        // when only the most recent page is mounted.
        for index in range.clone() {
            history = history.child(chat.turns[index].render(index, current, self, t, cx));
        }
        if chat.availability.needs_setup() {
            history = history.child(chat.sign_in(t, cx));
        }
        let mut panel = panel
            .child(chat.header(t, cx))
            .when(chat.turns.len() > PAGE_TURNS, |panel| {
                let arrow = |id: &'static str, path, label: &'static str, target: Option<usize>| {
                    icon_button(id, path, Tone::Quiet, Control::Compact, t)
                        .debug_selector(move || id.into())
                        .accessibility_label(label)
                        .tooltip(label)
                        .disabled(target.is_none())
                        .on_click(cx.listener(move |w, _, _, cx| {
                            if let (Some(chat), Some(target)) = (&mut w.chat, target) {
                                chat.history_page = target;
                                if target > page {
                                    chat.scroll.scroll_to_bottom();
                                } else {
                                    chat.scroll.scroll_to_top_of_item(0);
                                }
                                cx.notify();
                            }
                        }))
                };
                panel.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .py(px(layout::SPACE_XS))
                        .gap(px(layout::SPACE_SM))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(arrow(
                            "chat-earlier",
                            icon::CHEVRON_LEFT,
                            crate::i18n::t("chat.show_earlier_messages"),
                            (range.start > 0).then_some(page + 1),
                        ))
                        .child(crate::i18n::tf(
                            "chat.of_turns",
                            &[
                                ("range_start_1", &(range.start + 1)),
                                ("range_end", &range.end),
                                ("chat_turns_len", &(chat.turns.len())),
                            ],
                        ))
                        .child(arrow(
                            "chat-newer",
                            icon::CHEVRON_RIGHT,
                            crate::i18n::t("chat.show_newer_messages"),
                            page.checked_sub(1),
                        )),
                )
            })
            .child(history);
        if let Some(request) = &chat.permission {
            panel = panel.child(permission_review(request, t, cx));
        } else if chat.busy {
            panel = panel.child(
                div()
                    .debug_selector(|| "chat-working".into())
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .px(px(layout::SPACE_LG))
                    .pt(px(layout::SPACE_XS))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(
                        div()
                            .size(px(layout::RADIUS_CONTROL))
                            .rounded_full()
                            .bg(t.accent),
                    )
                    // One sentence, in two parts so a long name is cut and the
                    // status is not.
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .child(div().min_w_0().truncate().child(chat.provider_label()))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .child(crate::i18n::t("chat.is_working")),
                            ),
                    ),
            );
        }
        if let Some(error) = chat.error {
            panel = panel.child(chat.recovery(error, t, cx));
        }
        let composer = chat.composer(grid, self, &profiles, valid, window, cx);
        Some(
            panel
                .children(chat.history.status(chat.installed(), t, cx))
                .child(composer::enter(composer, window, cx))
                .into_any_element(),
        )
    }
}

impl Chat {
    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        if let Some(editor) = &self.custom_editor {
            editor.focus(window, cx);
        } else if let Some(list) = &self.history.list {
            list.focus(window, cx);
        } else {
            self.input.focus_handle(cx).focus(window, cx);
        }
    }

    pub(super) fn listen(&mut self, connection: acp::Connection, cx: &mut Context<Workspace>) {
        let acp::Connection {
            prompts,
            mut events,
        } = connection;
        let reader = cx.spawn(async move |workspace, cx| {
            let mut batch = Vec::with_capacity(EVENT_BATCH);
            loop {
                receive_batch(&mut events, &mut batch).await;
                if !workspace
                    .update(cx, |w, cx| w.chat_events(&mut batch, cx))
                    .unwrap_or(false)
                {
                    break;
                }
            }
        });
        self.probe = None;
        if !self.installed() {
            self.availability = Availability::Ready(acp::Source::External);
        }
        self.session = Some(Live {
            prompts,
            _reader: reader,
        });
    }

    fn configurable(&self) -> bool {
        self.turns.is_empty() || (self.history.awaiting_send() && self.session.is_none())
    }

    fn clear_session(&mut self) {
        self.reset_access();
        self.turns.clear();
        self.history.reset();
        self.history_page = 0;
        self.scroll = gpui::ScrollHandle::new();
    }

    fn reset_access(&mut self) {
        self.history.unshare();
        self.custom_editor = None;
        self.session = None;
        self.setup = false;
        self.permission = None;
        self.conversation = Rc::new(());
        self.recent.clear();
        self.error = None;
        self.attachment = None;
        self.objects.clear();
        self.picker = Default::default();
        // A grant belongs to the conversation, including its provider.
        self.connections.clear();
        self.file_scope.clear();
        self.selected_files.clear();
        self.pending_files = false;
        self.resolved_model = None;
        self.mcp_session = None;
        self.pending_script = None;
    }

    fn provider_mark(t: Theme, size: f32) -> gpui::Div {
        let side = px(layout::chrome(size));
        div().size(side).flex_shrink_0().child(
            icon(icon::AGENT_VISIBLE)
                .size(side)
                .text_color(t.text_muted),
        )
    }

    fn adapter_picker(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let current = self.adapter;
        let status = self.provider_status;
        let custom_status = self.custom.as_ref().map_or_else(
            || crate::i18n::t("chat.configure_a_local_agent").to_string(),
            |a| crate::i18n::tf("chat.edit", &[("a_name", &a.name)]),
        );
        let label = self.provider_label();
        let row = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .child(
                Self::provider_mark(t, layout::ICON_SIZE)
                    .debug_selector(|| "chat-provider-mark".into()),
            )
            .child(
                div()
                    .debug_selector(move || format!("chat-current-{}", current.label()))
                    .text_color(t.text)
                    .text_size(px(layout::chrome(layout::TEXT_MD)))
                    .font_weight(FontWeight::MEDIUM)
                    .truncate()
                    .child(label.clone()),
            );
        if !self.configurable() || self.busy {
            return row.px(px(layout::SPACE_SM)).into_any_element();
        }
        let workspace = cx.weak_entity();
        ui::control("chat-adapter", Tone::Quiet, Control::Standard)
            .debug_selector(|| "chat-adapter".into())
            .accessibility_label(crate::i18n::tf(
                "chat.choose_agent_currently",
                &[("label", &label)],
            ))
            .tooltip(crate::i18n::t("chat.choose_agent"))
            .min_w_0()
            .px(px(layout::SPACE_SM))
            .child(row.child(ui::row_icon(t, icon::CHEVRON_DOWN)))
            .dropdown_menu(move |mut menu, _, _| {
                // Leave room for the installation status even for short names.
                let width = px(layout::AGENT_PANEL_WIDTH - 2. * layout::SPACE_LG);
                menu = menu.min_w(width).max_w(width);
                for (index, adapter) in Adapter::ALL
                    .into_iter()
                    .chain([Adapter::CUSTOM])
                    .enumerate()
                {
                    let detail = status
                        .get(index)
                        .map_or_else(|| custom_status.clone(), |s| (*s).to_owned());
                    let workspace = workspace.clone();
                    menu = menu.item(
                        PopupMenuItem::element(move |_, cx| {
                            let t = popup_theme(cx);
                            let details = div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(div().font_weight(FontWeight::MEDIUM).child(adapter.label()))
                                .child(
                                    div()
                                        .truncate()
                                        .text_color(t.text_muted)
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .debug_selector(move || {
                                            format!(
                                                "chat-status-{index}-{}",
                                                status.get(index).unwrap_or(&"custom")
                                            )
                                        })
                                        .child(detail.clone()),
                                );
                            div()
                                .debug_selector(move || format!("chat-option-{index}"))
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(layout::SPACE_MD))
                                .py(px(layout::SPACE_XS))
                                .child(
                                    Self::provider_mark(t, layout::ICON_SIZE).debug_selector(
                                        move || format!("chat-option-mark-{index}"),
                                    ),
                                )
                                .child(details)
                        })
                        .element_label(adapter.label())
                        .checked(adapter == current)
                        .on_click(move |_, window, cx| {
                            _ = workspace.update(cx, |w, cx| {
                                if w.chat_open
                                    && w.chat_enabled(cx)
                                    && let Some(chat) = w.chat.as_mut()
                                    && chat.configurable()
                                    && !chat.busy
                                {
                                    if adapter == Adapter::CUSTOM {
                                        if !chat.pending_files {
                                            let editor = custom::Editor::new(
                                                chat.custom.as_ref(),
                                                window,
                                                cx,
                                            );
                                            editor.focus(window, cx);
                                            chat.custom_editor = Some(editor);
                                            cx.notify();
                                        }
                                        return;
                                    }
                                    if adapter != chat.adapter {
                                        chat.change_provider(adapter, cx);
                                    } else if chat.availability == Availability::Unknown
                                        && chat.probe.is_some()
                                    {
                                        // Selecting the displayed default while discovery runs
                                        // counts as an explicit choice too.
                                        chat.probe_agent(Probe::Selected, cx);
                                    }
                                    chat.input.focus_handle(cx).focus(window, cx);
                                    cx.notify();
                                }
                            });
                        }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn header(&self, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let setup = crate::i18n::t("chat.agent_setup_and_privacy");
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .px(px(layout::SPACE_SM))
            .py(px(layout::SPACE_XS))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .debug_selector(|| "chat-header".into())
                    .flex()
                    .h(px(Control::Standard.height()))
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .child(self.adapter_picker(t, cx))
                    .child(div().flex_1())
                    .child(
                        icon_button(
                            "chat-history",
                            icon::HISTORY,
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "chat-history".into())
                        .tooltip(crate::i18n::t("chat.history.chat_history"))
                        .accessibility_label(crate::i18n::t("chat.history.chat_history"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|w, _, window, cx| {
                            w.history_action(history::Action::Show, window, cx)
                        })),
                    )
                    .child(
                        icon_button("chat-setup", icon::INFO, Tone::Quiet, Control::Compact, t)
                            .debug_selector(|| "chat-setup".into())
                            .accessibility_label(setup)
                            .tooltip(setup)
                            .selected(self.setup)
                            .toggled(self.setup)
                            .on_click(cx.listener(|w, _, _, cx| {
                                if let Some(chat) = &mut w.chat {
                                    chat.setup = !chat.setup;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        icon_button("reset-chat", icon::PLUS, Tone::Quiet, Control::Compact, t)
                            .tooltip(crate::i18n::t("chat.new_chat"))
                            .accessibility_label(crate::i18n::t("chat.new_chat"))
                            .debug_selector(|| "reset-chat".into())
                            .disabled(self.busy)
                            .on_click(cx.listener(|w, _, window, cx| {
                                if w.chat_enabled(cx)
                                    && let Some(chat) = &mut w.chat
                                    && !chat.busy
                                {
                                    chat.clear_session();
                                    chat.probe_agent(Probe::Selected, cx);
                                    chat.input.focus_handle(cx).focus(window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        icon_button("hide-chat", icon::CLOSE, Tone::Quiet, Control::Compact, t)
                            .accessibility_label(crate::i18n::t("chat.hide_conversation"))
                            .debug_selector(|| "hide-chat".into())
                            .tooltip(crate::i18n::t("chat.hide_conversation"))
                            .on_click(cx.listener(|w, _, window, cx| {
                                w.toggle_chat(&ToggleAgentPanel, window, cx)
                            })),
                    ),
            )
            .children(self.account_row(t, cx))
            .when(self.setup, |header| {
                header.child(
                    div()
                        .debug_selector(|| "chat-setup-details".into())
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .p(px(layout::SPACE_SM))
                        .gap(px(layout::SPACE_XS))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .whitespace_normal()
                        .when(self.installed(), |details| {
                            if self.adapter == Adapter::CUSTOM {
                                details.child(crate::i18n::t(
                                    "chat.custom_acp_over_stdio_choose_custom_acp",
                                ))
                            } else if self.login.is_some() {
                                details.child(crate::i18n::tf(
                                    "chat.uses_your_installed_cli_manage_sign_in",
                                    &[("self_adapter_label", &(self.adapter.label()))],
                                ))
                            } else {
                                details
                                    .child(crate::i18n::tf(
                                        "chat.run_in_a_terminal_to_sign_in",
                                        &[
                                            ("value1", &self.adapter.sign_in_command),
                                            ("self_adapter_label", &(self.adapter.label())),
                                        ],
                                    ))
                                    .child(self.command(t))
                            }
                        })
                        .child(
                            div()
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("chat.the_agent_s_own_tools_can_send")),
                        ),
                )
            })
    }

    fn command(&self, t: Theme) -> gpui::Div {
        let adapter = self.adapter;
        div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .child(adapter.command_label()),
            )
            .child(
                icon_button(
                    "copy-agent-command",
                    icon::COPY,
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .flex_shrink_0()
                .debug_selector(|| "copy-agent-command".into())
                .accessibility_label(crate::i18n::t("chat.copy_launch_command"))
                .tooltip(crate::i18n::t("chat.copy_launch_command"))
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(adapter.command_label()))
                }),
            )
    }

    fn recovery(&self, error: &'static str, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let empty = self.input.read(cx).text().len() == 0;
        div()
            .id("chat-recovery")
            .min_w_0()
            .whitespace_normal()
            .debug_selector(|| "chat-recovery".into())
            .max_h(gpui::relative(0.45))
            .overflow_y_scroll()
            .px(px(layout::SPACE_LG))
            .py(px(layout::SPACE_SM))
            .border_t_1()
            .border_color(t.border)
            .child(
                div()
                    .text_color(t.danger)
                    .child(self.adapter.display_error(error)),
            )
            .when(
                self.adapter != Adapter::CUSTOM
                    && self.login.is_none()
                    && !self.adapter.is_missing(error)
                    && !self.setup,
                |d| d.child(self.command(t)),
            )
            .when(!self.turns.is_empty(), |panel| {
                panel.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(if empty {
                                    crate::i18n::t("chat.restore_the_draft_without_attachments")
                                } else {
                                    crate::i18n::t("chat.clear_the_draft_to_restore")
                                }),
                        )
                        .child(
                            icon_button(
                                "restore-chat",
                                icon::RESET,
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .flex_shrink_0()
                            .debug_selector(|| "restore-chat".into())
                            .disabled(!empty)
                            .accessibility_label(crate::i18n::t("chat.restore_question"))
                            .tooltip(crate::i18n::t(
                                "chat.restore_question_in_a_new_chat_without",
                            ))
                            .on_click(cx.listener(
                                |w, _, window, cx| {
                                    if w.chat_enabled(cx)
                                        && let Some(chat) = &mut w.chat
                                        && chat.error.is_some()
                                        && !chat.busy
                                        && chat.input.read(cx).text().len() == 0
                                        && let Some(question) =
                                            chat.turns.last().map(|turn| turn.question.clone())
                                    {
                                        chat.clear_session();
                                        chat.probe_agent(Probe::Selected, cx);
                                        chat.input.update(cx, |input, cx| {
                                            input.set_value(question, window, cx)
                                        });
                                        chat.input.focus_handle(cx).focus(window, cx);
                                        cx.notify();
                                    }
                                },
                            )),
                        ),
                )
            })
            .into_any_element()
    }

    fn introduction(
        &self,
        workspace: &Workspace,
        tools: bool,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let active = workspace
            .profile()
            .is_some_and(|p| self.connections.contains(&p.id));
        let attached = self.attachment.is_some();
        let heading = if attached {
            crate::i18n::t("chat.explore_this_result")
        } else if tools {
            crate::i18n::t("chat.explore_your_data")
        } else {
            crate::i18n::t("chat.get_help_with_sql")
        };
        let (first, prompt) = if attached {
            (
                crate::i18n::t("chat.build_a_dashboard"),
                "Build a dashboard with totals and a breakdown using these columns.",
            )
        } else if tools && active && workspace.chat_dashboard_available() {
            (
                crate::i18n::t("chat.build_a_dashboard"),
                "Build a dashboard from a shared table on the selected connection. Show the totals and a breakdown.",
            )
        } else {
            (
                crate::i18n::t("chat.plan_a_dashboard"),
                "Help me plan a dashboard. What should I decide before writing the queries?",
            )
        };
        let explore = if attached {
            (
                crate::i18n::t("chat.explore_these_columns"),
                "Which questions can I answer using these columns?",
            )
        } else if tools {
            (
                crate::i18n::t("chat.find_relevant_tables"),
                "List the tables I can explore and explain how they relate to each other.",
            )
        } else {
            (
                crate::i18n::t("chat.find_duplicate_rows"),
                "How do I find duplicate rows without changing my data?",
            )
        };
        let empty = self.input.read(cx).text().len() == 0;
        let starter = |id: &'static str, path, title: &'static str, text: &'static str| {
            ui::control(id, Tone::Quiet, Control::Standard)
                .debug_selector(move || id.into())
                .accessibility_label(title)
                .tooltip(if empty {
                    crate::i18n::t("chat.insert_a_draft_to_edit_before_sending")
                } else {
                    crate::i18n::t("chat.clear_your_draft_to_use_this_suggestion")
                })
                .disabled(!empty)
                .w_full()
                .px(px(layout::SPACE_MD))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_MD))
                        .child(
                            icon(path)
                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                .text_color(if empty { t.text_muted } else { t.text_faint }),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(layout::chrome(layout::TEXT_MD)))
                                .text_color(if empty { t.text } else { t.text_muted })
                                .child(title),
                        ),
                )
                .on_click(cx.listener(move |w, _, window, cx| {
                    if let Some(chat) = &mut w.chat
                        && chat.turns.is_empty()
                        && chat.input.read(cx).text().len() == 0
                    {
                        chat.input
                            .update(cx, |input, cx| input.set_value(text, window, cx));
                        chat.input.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                }))
        };
        div()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(2. * layout::SPACE_LG))
            .min_w_0()
            .gap(px(layout::SPACE_MD))
            .child(
                Self::provider_mark(t, layout::TITLEBAR_HEIGHT)
                    .debug_selector(|| "chat-welcome-mark".into()),
            )
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(layout::chrome(layout::TEXT_LG)))
                    .child(heading),
            )
            // Keep the sharing notice ahead of suggestions in a short panel.
            .child(
                div()
                    .debug_selector(|| "chat-scope-hint".into())
                    .text_center()
                    .whitespace_normal()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(if tools {
                        crate::i18n::t("chat.your_provider_may_receive_messages_and_query")
                    } else if attached {
                        crate::i18n::t("chat.this_message_includes_column_names_and_types")
                    } else {
                        crate::i18n::t("chat.choose_a_database_below_to_give_this")
                    }),
            )
            .child(
                div()
                    .w(px(layout::chrome(3. * layout::CONTROL_MIN_WIDTH)))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_XS))
                    .child(starter(
                        "chat-sql",
                        icon::QUERIES_SQL,
                        crate::i18n::t("chat.write_a_sql_query"),
                        if attached {
                            "Write a SQL query that summarizes these columns. Ask me for the table name if you need it."
                        } else if tools {
                            "Help me write a SQL query. Check which tables are available first."
                        } else {
                            "Help me write a SQL query. Ask me about my tables and the result I need."
                        },
                    ))
                    .child(starter("chat-explore", icon::SEARCH, explore.0, explore.1))
                    .child(starter("chat-example", icon::CHART, first, prompt)),
            )
    }
}

impl Turn {
    fn render(
        &self,
        index: usize,
        current: Option<(u64, u64)>,
        workspace: &Workspace,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let prose = if self.dashboard.is_some() {
            Some(proposal_prose(&self.text, DASHBOARD))
        } else {
            self.chart
                .as_ref()
                .map(|_| proposal_prose(&self.text, CHART))
        };
        let answer = prose.as_deref().unwrap_or(&self.text);
        let mut entry = div()
            .min_w_0()
            .whitespace_normal()
            .flex()
            .flex_col()
            .gap(px(layout::SPACE_SM))
            .py(px(layout::SPACE_MD))
            .child(
                div().flex().justify_end().child(
                    div()
                        .debug_selector(move || format!("chat-question-{index}"))
                        .max_w(gpui::relative(0.94))
                        .min_w_0()
                        .rounded(px(layout::RADIUS_PANEL))
                        .p(px(layout::SPACE_MD))
                        .bg(t.element_active)
                        .map(|bubble| {
                            if self.question.contains('`') || self.question.contains("~~~") {
                                bubble.child(answer::render(
                                    format!("question-{index}"),
                                    &self.question,
                                    t,
                                    cx,
                                ))
                            } else {
                                bubble
                                    .on_mouse_down(gpui::MouseButton::Left, {
                                        let focus = workspace.focus.clone();
                                        move |_, window, cx| focus.focus(window, cx)
                                    })
                                    .on_mouse_move(|event, window, _| {
                                        if event.pressed_button == Some(gpui::MouseButton::Left) {
                                            window.refresh();
                                        }
                                    })
                                    .child(gpui_base::SelectableText::new(
                                        ("sent-prompt", index),
                                        self.question.clone(),
                                    ))
                            }
                        })
                        .children(self.object_labels.iter().map(|label| {
                            div()
                                .mt(px(layout::SPACE_XS))
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .truncate()
                                .child(label.clone())
                        }))
                        .when(self.source.is_some(), |bubble| {
                            bubble.child(
                                div()
                                    .mt(px(layout::SPACE_XS))
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .text_color(t.text_muted)
                                    .child(crate::i18n::t("chat.column_names_and_types_attached")),
                            )
                        }),
                ),
            )
            .children(
                (!self.text.is_empty() || !self.tools.is_empty() || self.chart.is_some()).then(
                    || {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(layout::SPACE_SM))
                            .mt(px(layout::SPACE_XS))
                            .child(Chat::provider_mark(t, layout::ICON_SIZE))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.agent.clone()),
                            )
                            .child(div().flex_1())
                            .when(!self.text.is_empty(), |row| {
                                row.child(
                                    icon_button(
                                        ("copy-answer", index),
                                        icon::COPY,
                                        Tone::Quiet,
                                        Control::Inline,
                                        t,
                                    )
                                    .debug_selector(move || format!("copy-response-{index}"))
                                    .tooltip(crate::i18n::t("chat.copy_response"))
                                    .accessibility_label(crate::i18n::t("chat.copy_response"))
                                    .on_click(cx.listener(
                                        move |w, _, _, cx| {
                                            if let Some(turn) =
                                                w.chat.as_ref().and_then(|c| c.turns.get(index))
                                            {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    turn.text.clone(),
                                                ));
                                            }
                                        },
                                    )),
                                )
                            })
                    },
                ),
            )
            .when(!self.tools.is_empty(), |entry| {
                entry.child(
                    div()
                        .id(("chat-tools", index))
                        .max_h(px(3. * Control::Compact.height()))
                        .overflow_y_scroll()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .children(self.tools.iter().map(|tool| {
                            let label = crate::agent::tools::Tool::from_name(tool).map_or_else(
                                || one_line(&ui::visible(tool).display),
                                |tool| tool.title().to_owned(),
                            );
                            div()
                                .flex()
                                .items_center()
                                .gap(px(layout::SPACE_SM))
                                .h(px(Control::Compact.height()))
                                .child(ui::row_icon(t, icon::THROUGH))
                                .child(div().min_w_0().truncate().child(label))
                        })),
                )
            });
        if !answer.trim().is_empty() {
            entry = entry.child(answer::render(format!("answer-{index}"), answer, t, cx));
        }
        if let Some(source) = &self.dashboard {
            let profile = workspace.result_profile(&self.results);
            let unavailable = if self.source.is_some() {
                (current != self.source)
                    .then_some(crate::i18n::t("chat.return_to_the_attached_result_to_open"))
            } else if self.results.is_empty() {
                Some(crate::i18n::t("chat.this_result_expired_ask_the_agent_to"))
            } else if profile.is_none() {
                Some(crate::i18n::t(
                    "chat.this_connection_is_no_longer_shared_for",
                ))
            } else if profile.map(|p| &p.id) != workspace.profile().map(|p| &p.id) {
                Some(crate::i18n::t("chat.switch_to_this_connection_to_open_the"))
            } else {
                None
            };
            let grammar = ui::dashboard_grammar(source.chars());
            let hint = unavailable.unwrap_or(if grammar == "json" {
                crate::i18n::t("chat.review_the_layout_before_opening_the_dashboard")
            } else {
                crate::i18n::t("chat.review_the_luau_code_opening_runs_it")
            });
            let code = |text: &str, language| {
                forms::agent_code(text, language, cx)
                    .bg(t.data_glass())
                    .p(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
            };
            let mut review = div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(layout::SPACE_SM))
                .border_1()
                .border_color(t.border)
                .rounded(px(layout::RADIUS_PANEL))
                .p(px(layout::SPACE_MD))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .child(ui::row_icon(t, icon::CHART))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(crate::i18n::t("chat.dashboard_proposal")),
                        ),
                );
            if let Some(profile) = profile {
                review = review.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .child(ui::row_icon(t, icon::DATABASE))
                        .child(div().min_w_0().child(one_line(&profile.name))),
                );
                for (dataset, result) in self.results.iter().enumerate() {
                    let data = &result.data;
                    let partial = if data.capped_from.is_some() || data.stopped.is_some() {
                        crate::i18n::t("boards.partial_result")
                    } else {
                        ""
                    };
                    let label = if self.results.len() > 1 {
                        crate::i18n::tf("chat.dataset", &[("dataset", &dataset)])
                    } else {
                        String::new()
                    };
                    let rows = data.rows.len();
                    let columns = data.columns.len();
                    let row_unit = if rows == 1 {
                        crate::i18n::t("palette.row")
                    } else {
                        crate::i18n::t("palette.rows_2")
                    };
                    let column_unit = if columns == 1 {
                        crate::i18n::t("views.column_2")
                    } else {
                        crate::i18n::t("views.columns")
                    };
                    review = review
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(crate::i18n::tf("chat.executed_sql", &[("label", &label)])),
                        )
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(format!(
                                    "{rows} {row_unit} · {columns} {column_unit}{partial}"
                                )),
                        )
                        .child(
                            code(&result.sql, Language::Sql.name())
                                .id(("dashboard-sql", index * RECENT_RESULTS + dataset))
                                .debug_selector(move || {
                                    if dataset == 0 {
                                        "chat-dashboard-sql".to_string()
                                    } else {
                                        format!("chat-dashboard-sql-{dataset}")
                                    }
                                })
                                .max_h(px(110.))
                                .overflow_scroll(),
                        );
                }
            }
            entry = entry.child(
                review
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(if grammar == "json" {
                                crate::i18n::t("chat.json_layout")
                            } else {
                                crate::i18n::t("chat.luau_layout")
                            }),
                    )
                    .child(
                        code(source, grammar)
                            .id(("dashboard-source", index))
                            .debug_selector(|| "chat-dashboard-source".into())
                            .max_h(px(160.))
                            .overflow_scroll(),
                    )
                    .child(
                        div()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(if unavailable.is_some() {
                                t.danger
                            } else {
                                t.text_muted
                            })
                            .child(hint),
                    )
                    .child(
                        ui::icon_label_button(
                            ("open-dashboard", index),
                            icon::CHART,
                            crate::i18n::t("chat.open_dashboard"),
                            Tone::Primary,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "open-chat-dashboard".into())
                        .tooltip(crate::i18n::t(
                            "chat.open_the_reviewed_layout_on_local_rows",
                        ))
                        .disabled(unavailable.is_some())
                        .on_click(cx.listener(move |w, _, window, cx| {
                            w.open_chat_dashboard(index, window, cx);
                        })),
                    ),
            );
        }
        if let Some((spec, card)) = &self.chart
            && let Some(revision) = self.source
        {
            let spec = *spec;
            entry = entry.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_SM))
                    .border_1()
                    .border_color(t.border)
                    .rounded(px(layout::RADIUS_PANEL))
                    .p(px(layout::SPACE_MD))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(card.title.clone()),
                    )
                    .child(div().h(px(190.)).child(card.plot(index + 100, t)))
                    .child(div().text_color(t.text_muted).child(card.coverage.clone()))
                    .child(
                        button(
                            ("edit-chart", index),
                            crate::i18n::t("chat.edit_in_chart"),
                            Tone::Primary,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "edit-chat-chart".into())
                        .disabled(current != Some(revision))
                        .on_click(cx.listener(move |w, _, window, cx| {
                            if w.shared_grid(cx)
                                .is_some_and(|g| g.fetched_revision() == revision)
                            {
                                w.choose_chart(revision, spec, cx);
                                w.set_result_view(ResultView::Chart, window, cx);
                            }
                        })),
                    ),
            );
        }
        entry
    }
}

// A previous frame can still receive clicks after the next request arrives.
// Keep only a weak reference so closing the chat cancels the request immediately.
fn take_displayed_permission(
    pending: &mut Option<Rc<acp::Permission>>,
    displayed: &std::rc::Weak<acp::Permission>,
) -> Option<acp::Permission> {
    pending
        .take_if(|current| Rc::as_ptr(current) == displayed.as_ptr())
        .and_then(Rc::into_inner)
}

fn permission_review(
    request: &Rc<acp::Permission>,
    t: Theme,
    cx: &Context<Workspace>,
) -> gpui::Div {
    let mut answers = div().flex().items_center().gap(px(layout::SPACE_SM));
    for (allow, label) in [
        (false, crate::i18n::t("agent.policy.deny")),
        (true, crate::i18n::t("map_view.allow")),
    ] {
        let displayed = Rc::downgrade(request);
        answers = answers.child(
            button(
                label,
                label,
                if allow { Tone::Quiet } else { Tone::Primary },
                Control::Compact,
                t,
            )
            .debug_selector(move || {
                if allow {
                    "chat-permission-allow".into()
                } else {
                    "chat-permission-deny".into()
                }
            })
            .on_click(cx.listener(move |w, event: &ClickEvent, _, cx| {
                if allow
                    && (!matches!(event, ClickEvent::Mouse(_))
                        || event.click_count() != 1
                        || event.first_focus())
                {
                    return;
                }
                if !w.adopt_saved_visibility(cx)
                    && let Some(chat) = w.chat.as_mut()
                    && let Some(request) =
                        take_displayed_permission(&mut chat.permission, &displayed)
                {
                    _ = request.answer.send(allow);
                    cx.notify();
                }
            })),
        );
    }
    div()
        .p(px(layout::SPACE_MD))
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_SM))
        .border_t_1()
        .border_color(t.border)
        .bg(t.element_hover)
        .whitespace_normal()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .child(ui::row_icon(t, icon::SHIELD))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(crate::i18n::t("chat.agent_permission_request")),
                ),
        )
        .child(
            div()
                .debug_selector(|| "chat-permission-scope".into())
                .font_weight(FontWeight::MEDIUM)
                .child(ui::visible(&request.scope).display),
        )
        .child(
            div()
                .id("tool-review")
                .debug_selector(|| "chat-permission".into())
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.data_glass())
                .p(px(layout::SPACE_SM))
                .font_family(fonts(cx).editor.clone())
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .max_h(px(140.))
                .overflow_scroll()
                .child(ui::visible(&request.details).display),
        )
        .child(answers)
}

const PAGE_TURNS: usize = 12;

fn history_range(len: usize, page: usize) -> std::ops::Range<usize> {
    let end = len.saturating_sub(page * PAGE_TURNS);
    end.saturating_sub(PAGE_TURNS)..end
}

// Match the worker's queue capacity. One foreground update per ready batch,
// yielding between them even if the adapter keeps the queue permanently full.
const EVENT_BATCH: usize = 32;

async fn receive_batch(events: &mut mpsc::Receiver<Event>, batch: &mut Vec<Event>) {
    // Outside a Tokio runtime this wakes the GPUI task directly. Neither
    // yielding nor the channel needs a timer or an I/O reactor.
    tokio::task::yield_now().await;
    events.recv_many(batch, EVENT_BATCH).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_permission_clicks_cannot_answer_an_identical_followup() {
        use tokio::sync::oneshot;
        let request = || {
            let (answer, decision) = oneshot::channel();
            let request = Rc::new(acp::Permission {
                scope: "Allow once".into(),
                details: "Inspect".into(),
                answer,
            });
            (Rc::downgrade(&request), Some(request), decision)
        };
        let (first, mut pending, mut denied) = request();
        take_displayed_permission(&mut pending, &first)
            .unwrap()
            .answer
            .send(false)
            .unwrap();
        assert_eq!(denied.try_recv(), Ok(false));

        let (next, mut pending, mut decision) = request();
        assert!(take_displayed_permission(&mut pending, &first).is_none());
        assert_eq!(
            decision.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        take_displayed_permission(&mut pending, &next)
            .unwrap()
            .answer
            .send(true)
            .unwrap();
        assert_eq!(decision.try_recv(), Ok(true));
        assert!(take_displayed_permission(&mut pending, &next).is_none());
    }

    #[test]
    fn attachments_bound_encoded_names_and_types_without_truncation() {
        let mut col = db::Column {
            name: "price".into(),
            data_type: Some("decimal".into()),
        };
        let encode = |col: &db::Column| attached_columns(std::slice::from_ref(col));
        assert_eq!(encode(&col).as_deref(), Some(r#"[["price","decimal"]]"#));
        col.name = "\n".repeat(MAX_COLUMNS_BYTES / 2);
        assert!(encode(&col).is_none());
        col.name.clear();
        col.data_type = Some("x".repeat(MAX_COLUMNS_BYTES));
        assert!(encode(&col).is_none());
    }

    #[test]
    fn query_receipts_are_exact_and_exclusive_to_fenced_mcp_proposals() {
        let id = "0123456789abcdef0123456789abcdef";
        let json = r#"{"title":"Read","cards":[{"kind":"table","title":"Rows"}]}"#;
        let answer = format!("A dashboard\n{DASHBOARD}\r\nresult_id: {id}\r\n{json}\n```");
        assert_eq!(query_layout(&answer), Some((vec![id], json)));
        let earlier = answer.replace(id, &"a".repeat(32));
        let multiple = format!("{earlier}\n{answer}\nDone.");
        assert_eq!(query_layout(&multiple), Some((vec![id], json)));
        let prose = proposal_prose(&multiple, DASHBOARD);
        assert!(prose.ends_with("Done.") && !prose.contains(id));
        assert_eq!(prose.matches("A dashboard").count(), 2);
        assert!(query_layout(&format!("{earlier}\n{DASHBOARD}\nbad")).is_none());
        assert!(dashboard_proposal(&answer, &columns(1)).is_none());
        assert!(query_layout(&answer.replace(&format!("result_id: {id}\r\n"), "")).is_none());
        for invalid in [
            id.to_uppercase(),
            id[..31].to_string(),
            format!("{id}a"),
            format!("{id} sql"),
            "0".repeat(33),
        ] {
            assert!(query_layout(&answer.replace(id, &invalid)).is_none());
        }
        let mut turn = Turn {
            agent: "Test".into(),
            question: "Build a board".into(),
            text: answer.clone(),
            tools: vec![],
            source: None,
            object_labels: vec![],
            chart: None,
            dashboard: None,
            results: vec![],
        };
        turn.bind_query_dashboard(None);
        assert!(turn.dashboard.is_none());
        assert!(turn.text.contains("Cannot match"));
        let (start, end) = answer.split_at(answer.find(id).unwrap() + 6);
        assert_eq!(
            completed_receipts(
                start,
                &[
                    Event::Model("large".into()),
                    Event::Text(end.into()),
                    Event::Done(true)
                ]
            ),
            Some(vec![id.to_owned()])
        );
        assert!(completed_receipts(&answer, &[Event::Done(false)]).is_none());
        assert!(
            completed_receipts(&answer, &[Event::Failed("disconnected"), Event::Done(true)])
                .is_none()
        );
        assert!(
            completed_receipts(
                &answer,
                &[Event::Text("x".repeat(MAX_REPLY)), Event::Done(true)]
            )
            .is_none()
        );
    }

    #[test]
    fn receipt_order_defines_card_datasets_and_requires_distinct_reads() {
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let c = "c".repeat(32);
        let eight: Vec<_> = ('a'..='f')
            .chain(['0', '1'])
            .map(|letter| letter.to_string().repeat(32))
            .collect();
        let proposal = |ids: &str| format!("{DASHBOARD}\nresult_id: {ids}\n{{}}\n```");
        for invalid in [
            "",
            " ",
            &format!("{a} {a}"),
            &format!("{a},{b}"),
            &format!("{} {}", eight.join(" "), "f0".repeat(16)),
            &format!("{a} {b} {a}"),
        ] {
            assert!(query_layout(&proposal(invalid)).is_none());
        }
        for ids in [
            vec![b.clone(), a.clone()],
            vec![c.clone(), a.clone(), b.clone()],
            eight,
        ] {
            let text = proposal(&ids.join(" "));
            let (start, end) = text.split_at(text.find(&a).unwrap() + 20);
            assert_eq!(
                completed_receipts(
                    start,
                    &[
                        Event::Model("large".into()),
                        Event::Text(end.into()),
                        Event::Done(true)
                    ]
                ),
                Some(ids)
            );
        }
        let json = r#"{"title":"Regional sales","cards":[{"title":"Orders","kind":"kpi","dataset":1,"y":2,"aggregate":"sum"}]}"#;
        assert!(dashboard_layout(json, &[&columns(1), &columns(3)]).is_some());
        assert!(dashboard_layout(json, &[&columns(3), &columns(1)]).is_none());
        assert!(dashboard_layout(json, &[&columns(3)]).is_none());
        let inert = "while true do end";
        assert_eq!(
            dashboard_layout(inert, &[&columns(1), &columns(3)]),
            Some(inert)
        );
    }

    #[test]
    fn newest_eight_dataset_proposals_are_retained_whole_and_checked_before_opening() {
        let proposal = |reads: Vec<ResultSet>| {
            let ids = reads
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let last = reads.len() - 1;
            let layout = format!(
                r#"{{"title":"Birds","cards":[{{"title":"Birds","kind":"table","dataset":{last}}}]}}"#
            );
            let mut turn = Turn {
                agent: "Test".into(),
                question: String::new(),
                text: format!("{DASHBOARD}\nresult_id: {ids}\n{layout}\n```"),
                tools: vec![],
                source: None,
                object_labels: vec![],
                chart: None,
                dashboard: None,
                results: vec![],
            };
            turn.bind_query_dashboard(Some(reads));
            turn
        };
        let reads = |range: std::ops::Range<usize>| {
            range.map(|id| ResultSet::for_test(id, "wren")).collect()
        };
        let mut turns = [
            proposal(reads(0..5)),
            proposal(reads(5..9)),
            proposal(reads(9..17)),
        ];
        let newest = turns[2].results[7].data.clone();
        Turn::expire_results(&mut turns);
        assert_eq!(turns.each_ref().map(|t| t.results.len()), [0, 4, 8]);
        assert!(Arc::ptr_eq(&turns[2].results[7].data, &newest));
        assert_eq!(turns[2].results[7].id, format!("{:032x}", 16));

        // Eight individually eligible reads exceed the combined 4 MiB
        // budget after JSON escapes each tab to two bytes.
        let value = "\t".repeat(256 * 1024);
        let oversized = proposal((0..8).map(|id| ResultSet::for_test(id, &value)).collect());
        assert!(oversized.results.is_empty() && oversized.dashboard.is_none());
        assert!(oversized.text.contains("4 MiB"));
    }

    #[test]
    fn attachment_guidance_offers_both_languages_without_query_receipts() {
        let mut prompt = String::new();
        dashboard_instructions(&mut prompt);
        assert!(
            prompt.contains("JSON") && prompt.contains("Luau") && !prompt.contains("explicitly")
        );
        assert!(!prompt.contains("execute_sql") && !prompt.contains("preview_rows"));
        assert!(prompt.contains("actual rows used"));
        for instruction in [
            "Sample script errors",
            "Live editing grant",
            "drawing.status",
        ] {
            assert!(!prompt.contains(instruction));
        }
        assert!(prompt.contains("1–36") && prompt.contains("64 KiB"));
        assert_eq!(prompt.matches(DASHBOARD).count(), 1);
    }

    fn columns(n: usize) -> Vec<db::Column> {
        (0..n)
            .map(|i| db::Column {
                name: format!("col{i}"),
                data_type: None,
            })
            .collect()
    }

    #[test]
    fn dashboard_proposals_validate_json_and_leave_luau_inert() {
        let json = r#"{"title":"Rows","cards":[{"kind":"bar","title":"Count","x":0,"aggregate":"count"}]}"#;
        let text = format!("Overview\n{DASHBOARD}\n{json}\n```");
        assert_eq!(dashboard_proposal(&text, &columns(1)), Some(json));
        assert!(dashboard_proposal(&text, &columns(0)).is_none());
        assert_eq!(dashboard_proposal(&text.repeat(2), &columns(1)), Some(json));
        assert!(dashboard_proposal(&format!("```dbdelve-chart\n{text}"), &columns(1)).is_none());
        assert!(dashboard_proposal(&text[..text.len() - 1], &columns(1)).is_none());
        assert!(
            dashboard_proposal(
                &text.replace(json, &"x".repeat(visual::MAX_SOURCE + 1)),
                &columns(1)
            )
            .is_none()
        );
        let program = "while true do end";
        assert_eq!(
            dashboard_proposal(&text.replace(json, program), &columns(1)),
            Some(program)
        );
    }

    #[test]
    fn proposals_keep_trailing_examples_and_literal_backticks() {
        let query = "Warning: ```dbdelve-chart\n```sql\nSELECT '```dbdelve-dashboard';\n```";
        assert!(dashboard_block(query).is_none());
        assert_eq!(proposal_prose(query, CHART), query);
        let mixed = format!("{CHART}\n{{\"kind\":\"line\",\"x\":0,\"y\":1}}\n```\n{query}");
        assert!(chart_spec(&mixed, &columns(2)).is_some());
        assert_eq!(proposal_prose(&mixed, CHART), query);
        let layout = r#"{"title":"```","cards":[{"kind":"table","title":"Rows"}]}"#;
        let reply = format!("Here\n{DASHBOARD}\r\n{layout}\r\n```\r\nCheck totals.");
        assert_eq!(dashboard_block(&reply), Some(layout));
        assert_eq!(proposal_prose(&reply, DASHBOARD), "Here\n\r\nCheck totals.");
        let open = format!("Draft\n{DASHBOARD}\n{layout}");
        assert_eq!(proposal_prose(&open, DASHBOARD), open);
        assert!(dashboard_block(&open).is_none());
        let chart = format!("{CHART}\n{{}}\n```\nWarning\n```sql\nSELECT 42;\n```");
        assert_eq!(
            proposal_prose(&chart, CHART),
            "Warning\n```sql\nSELECT 42;\n```"
        );
    }

    #[test]
    fn chart_proposals_are_only_column_references() {
        let parse =
            |data: &str| chart_spec(&format!("Here\n```dbdelve-chart\n{data}\n```"), &columns(2));
        assert!(parse(r#"{"kind":"line","x":0,"y":1}"#).is_some());
        assert!(parse(r#"{"kind":"bar","x":0,"y":null}"#).is_some());
        assert!(parse(r#"{"kind":"scatter","x":"col1","y":"col0","tone":"positive"}"#).is_some());
        assert!(parse(r##"{"kind":"line","x":0,"y":1,"tone":"#fff"}"##).is_none());
        assert!(parse(r#"{"kind":"bar","x":0,"y":0}"#).is_none());
        assert!(parse(r#"{"kind":"bar","x":0,"y":2}"#).is_none());
        assert!(parse(r#"{"kind":"bar","x":0,"sql":"select 1"}"#).is_none());
    }

    #[test]
    fn history_pages_mount_only_recent_turns_and_keep_absolute_indices() {
        assert_eq!(history_range(0, 0), 0..0);
        assert_eq!(history_range(12, 0), 0..12);
        assert_eq!(history_range(25, 0), 13..25);
        assert_eq!(history_range(25, 1), 1..13);
        assert_eq!(history_range(25, 2), 0..1);
    }

    #[tokio::test]
    async fn burst_keeps_stream_order_and_bounds_foreground_updates() {
        const CHUNKS: usize = 4096;
        let (sender, mut events) = mpsc::channel(CHUNKS + 1);
        for i in 0..CHUNKS {
            sender.try_send(Event::Text(i.to_string())).unwrap();
        }
        sender.try_send(Event::Done(true)).unwrap();
        drop(sender);

        let mut batch = Vec::with_capacity(EVENT_BATCH);
        let mut updates = 0;
        let mut received = 0;
        loop {
            receive_batch(&mut events, &mut batch).await;
            if batch.is_empty() {
                break;
            }
            assert!(batch.len() <= EVENT_BATCH);
            updates += 1;
            for event in batch.drain(..) {
                match event {
                    Event::Text(text) if received < CHUNKS => {
                        assert_eq!(text, received.to_string())
                    }
                    Event::Done(true) => assert_eq!(received, CHUNKS),
                    _ => panic!("unexpected event"),
                }
                received += 1;
            }
        }
        assert_eq!(received, CHUNKS + 1);
        assert_eq!(updates, 129);
    }
}
