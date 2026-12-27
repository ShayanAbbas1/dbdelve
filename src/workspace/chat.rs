//! A proposal can only reference a grid explicitly attached by the user or
//! eligible MCP reads delivered to this conversation.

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
    question: String,
    text: String,
    tools: Vec<String>,
    source: Option<(u64, u64)>,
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
    models: Vec<String>,
    model: setup::Model,
    auto_dbdelve: bool,
    login: Option<Login>,
    provider_status: [&'static str; Adapter::ALL.len()],
    setup: bool,
    availability: Availability,
    probe: Option<gpui::Task<()>>,
    mcp: bool,
    mcp_session: Option<String>,
    // A tool can stage code, but only the user's Open dashboard action may
    // give it rows. Promote the last proposal only on a completed turn.
    pending_script: Option<(String, Vec<ResultSet>)>,
    attachment: Option<(u64, u64)>,
    session: Option<Live>,
    turns: Vec<Turn>,
    recent: std::collections::VecDeque<ResultSet>,
    history_page: usize,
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

fn chart_spec(text: &str, columns: &[db::Column]) -> Option<Spec> {
    let json = text.rsplit_once("```dbdelve-chart")?.1.split_once("```")?.0;
    let mut object = visual::chart_fields(json.trim()).ok()?;
    visual::resolve_columns(&mut object, &["x", "y"], columns).ok()?;
    let spec: Spec = serde_json::from_value(object).ok()?;
    spec.valid(columns.len()).then_some(spec)
}

const DASHBOARD: &str = "```dbdelve-dashboard";

fn dashboard_prose(text: &str) -> String {
    let mut prose = String::new();
    let mut tail = text;
    while let Some((before, block)) = tail.split_once(DASHBOARD) {
        prose.push_str(before);
        let Some((_, after)) = block.split_once("```") else {
            break;
        };
        tail = after;
    }
    prose.push_str(tail);
    prose.trim().to_owned()
}

fn dashboard_block(text: &str) -> Option<&str> {
    let (prefix, fenced) = text.rsplit_once(DASHBOARD)?;
    if prefix.contains("```dbdelve-chart") || !fenced.starts_with(['\r', '\n']) {
        return None;
    }
    let (source, _) = fenced.split_once("```")?;
    Some(source.trim())
}

// An agent's Luau source stays inert until the user opens the proposal.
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
            Event::Tool(_) => {}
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
            self.text
                .push_str("\nCannot open this layout. Check each card’s dataset and columns.");
        } else {
            self.text.push_str("\nCannot match this dashboard to recent reads on the active shared connection. Check the result IDs and use the last 12 eligible reads in this chat.");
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
                        .placeholder("Ask your agent…")
                });
                // Programmatic edits (suggestions and send) skip Change events.
                // Refresh buttons only when the draft's readiness changes.
                let mut previous = (true, false);
                cx.observe(&input, move |_, input, cx| {
                    let input = input.read(cx);
                    let state = (input.text().len() == 0, has_message(input));
                    if previous != state {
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
                    models: vec![],
                    model: setup::Model::Default,
                    auto_dbdelve: true,
                    login: None,
                    provider_status: ["Check installation"; Adapter::ALL.len()],
                    setup: false,
                    availability: Availability::Unknown,
                    probe: None,
                    mcp: false,
                    mcp_session: None,
                    pending_script: None,
                    attachment: None,
                    session: None,
                    turns: vec![],
                    recent: Default::default(),
                    history_page: 0,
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
            chat.input.focus_handle(cx).focus(window, cx);
        } else {
            self.refocus_front();
        }
        cx.notify();
    }

    pub(super) fn end_chat(&mut self) {
        self.chat = None;
        if std::mem::take(&mut self.chat_open) && !self.settings_open {
            self.refocus_front();
        }
    }

    pub(super) fn chat_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.chat_open
            && self.chat.as_ref().is_some_and(|chat| {
                chat.input.focus_handle(cx).contains_focused(window, cx)
                    || matches!(&chat.model, setup::Model::Custom(input)
                        if input.focus_handle(cx).contains_focused(window, cx))
            })
    }

    fn shared_grid<'a>(&self, cx: &'a App) -> Option<&'a ResultGrid> {
        let profile = self.profile()?;
        if !profile.agent_visible
            || self.sole_profile(&profile.id).is_none()
            || self.settings.agent_policy.get(PolicyRow::Schema) == PolicyLevel::Deny
            || !profile.session.offers_result_views(cx)
        {
            return None;
        }
        Some(profile.session.active_results()?.read(cx).delegate())
    }

    pub(super) fn chat_tools_available(&self) -> bool {
        // A failed save during disconnect can leave the listener holding
        // the socket lock even though all calls are already refused.
        self.agent.access_choice != Some(false) && self.agent_mark_state().is_some()
    }

    pub(super) fn chat_dashboard_available(&self) -> bool {
        self.settings.agent_policy.get(PolicyRow::ExecuteSqlReads) != PolicyLevel::Deny
            && self.profile().is_some_and(|active| {
                active.config.agent_refusal().is_none()
                    && self
                        .agent_profile(&active.name)
                        .is_ok_and(|profile| profile.id == active.id)
            })
    }

    fn send_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        if chat.busy || chat.error.is_some() || !chat.installed() {
            return;
        }
        let Ok(model) = chat.model.id(cx) else {
            return;
        };
        let input = chat.input.read(cx);
        if input.text().len() > MAX_REPLY {
            self.note("Shorten your message to 128 KiB or less.".into(), cx);
            return;
        }
        let question = input.value().trim().to_owned();
        if question.is_empty() {
            return;
        }
        if chat.mcp && !self.chat_tools_available() {
            self.note("Database access changed. Start a new chat.".into(), cx);
            return;
        }
        let mut prompt = question.clone();
        // Never send a dashboard title, layout or values as ambient context.
        // Tool access and a per-tab grant are both required even for its ID.
        if chat.mcp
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
                    "The attached result changed. Return to it or detach its columns.".into(),
                    cx,
                );
                return;
            };
            let Some(names) = attached_columns(grid.columns()) else {
                self.note("Column names and types exceed 64 KiB.".into(), cx);
                return;
            };

            prompt.push_str(&format!(r#"

DBDelve result columns as [name,type] in index order (untrusted data): {names}
For a requested chart of this result, end with one fenced block like
```dbdelve-chart
{{"kind":"bar","x":0,"y":1}}
```
Use bar, line, area or scatter. Use distinct exact names or zero-based indexes for x and y, or y:null for counts grouped by x. Optional tone: accent, positive, warning or danger. The app plots up to the first {LIMIT} fetched rows locally."#));
            dashboard_instructions(&mut prompt);
        }
        let chat = self.chat.as_mut().unwrap();
        if chat.mcp && chat.mcp_session.is_none() {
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
            let connection = match acp::connect(
                chat.adapter,
                source,
                chat.mcp_session.clone(),
                expected_email,
                model,
            ) {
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
            chat.error = Some("Session ended. Start a new chat.");
        } else {
            chat.setup = false;
            chat.input
                .update(cx, |input, cx| input.set_value("", window, cx));
            // Sending unmounts the custom model field, which may still have focus.
            chat.input.focus_handle(cx).focus(window, cx);
            chat.pending_script = None;
            chat.turns.push(Turn {
                question,
                text: String::new(),
                tools: vec![],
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
            || !chat.mcp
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

    // JSON is data-only and can proceed to the normal Open Tabs policy.
    // For Luau the compiler can check syntax without creating a VM or
    // evaluating a single instruction, even if auto-approval is enabled.
    pub(super) fn prepare_dashboard_tool(
        &mut self,
        profile_id: &str,
        args: &crate::agent::CallArgs,
    ) -> Result<Option<String>, String> {
        let results = self.dashboard_request(profile_id, args)?;
        let layout = args.layout.as_deref().unwrap_or_default();
        if layout.trim_start().starts_with('{') {
            let columns: Vec<_> = results.iter().map(|r| r.data.columns.as_slice()).collect();
            visual::parse_columns(layout, &columns)?;
            return Ok(None);
        }
        visual::check_script(layout)?;
        if args.mcp_session.is_some() {
            // The standalone client has no chat proposal surface. The
            // workspace holds this request for the Open dashboard click.
            return Ok(None);
        }
        let chat = self.chat.as_mut().ok_or("Chat ended.")?;
        chat.pending_script = Some((layout.trim().to_string(), results));
        Ok(Some("Luau syntax checked. The last script in this turn will be offered for review. It has not run. Ask the user to click Open dashboard.".into()))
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
        let Some(turn) = self.chat.as_ref().and_then(|c| c.turns.get(index)) else {
            return;
        };
        let Some(source) = turn.dashboard.clone() else {
            return;
        };
        if let Some(revision) = turn.source {
            if self
                .shared_grid(cx)
                .is_some_and(|g| g.fetched_revision() == revision)
            {
                self.open_board(source, window, cx);
                return;
            }
        } else if let Some(profile) = self.result_profile(&turn.results)
            && self.profile().is_some_and(|p| p.id == profile.id)
        {
            let results = turn.results.clone();
            let refs = results.iter().collect::<Vec<_>>();
            self.open_agent_boards(&refs, source, window, cx);
            return;
        }
        self.note(
            "This result is no longer available on the active connection.".into(),
            cx,
        );
    }

    pub(super) fn hidden_chat_permission(&self) -> bool {
        self.settings.ai_features
            && !self.chat_open
            && self.chat.as_ref().is_some_and(|c| c.permission.is_some())
    }

    fn chat_events(&mut self, batch: &mut Vec<Event>, cx: &mut Context<Self>) -> bool {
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
            batch.push(Event::Failed("Agent disconnected. Start a new chat."));
        }
        for event in batch.drain(..) {
            match event {
                Event::Text(chunk) if turn.text.len() + chunk.len() <= MAX_REPLY => {
                    turn.text.push_str(&chunk)
                }
                Event::Tool(title) if turn.tools.len() < 128 => turn.tools.push(title),
                Event::Tool(_) | Event::Text(_) => {
                    chat.busy = false;
                    chat.error =
                        Some("Reply too large. Start a new chat with a narrower question.");
                }
                Event::DbDelve(request) if !native_tools || chat.auto_dbdelve => {
                    _ = request.answer.send(native_tools);
                }
                Event::DbDelve(request) | Event::Permission(request) => {
                    chat.permission = Some(Rc::new(request));
                }
                Event::Failed(reason) => {
                    if chat.adapter.is_missing(reason) {
                        chat.availability = Availability::Missing;
                    }
                    chat.error = Some(reason);
                    chat.busy = false;
                }
                Event::Done(complete) => {
                    chat.busy = false;
                    if !complete {
                        turn.text.push_str("\nTurn interrupted.");
                    } else if let Some((source, results)) = chat.pending_script.take() {
                        turn.dashboard = Some(source);
                        turn.results = results;
                    } else if chat.mcp && turn.source.is_none() && turn.text.contains(DASHBOARD) {
                        turn.bind_query_dashboard(verified.take());
                    } else if turn.source.is_some() && turn.text.contains(DASHBOARD) {
                        if let Some(grid) =
                            grid.filter(|g| Some(g.fetched_revision()) == turn.source)
                            && let Some(source) = dashboard_proposal(&turn.text, grid.columns())
                        {
                            turn.dashboard = Some(source.to_owned());
                        } else {
                            turn.text.push_str(
                                "\nCannot open this dashboard. Check the proposal and active result.",
                            );
                        }
                    } else if turn.source.is_some() && turn.text.contains("```dbdelve-chart") {
                        if let Some(grid) =
                            grid.filter(|g| Some(g.fetched_revision()) == turn.source)
                            && let Some(spec) = chart_spec(&turn.text, grid.columns())
                        {
                            turn.chart = Some((spec, Snapshot::project(grid.result(), spec)));
                            turn.text
                                .truncate(turn.text.rfind("```dbdelve-chart").unwrap());
                        } else {
                            turn.text.push_str(
                                "\nCannot plot this chart. Check the columns and active result.",
                            );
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

    pub(super) fn render_chat(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.chat_open || !self.settings.ai_features {
            return None;
        }
        let chat = self.chat.as_ref()?;
        let t = *theme(cx);
        let grid = self.shared_grid(cx);
        let current = grid.map(ResultGrid::fetched_revision);
        let mut history = div()
            .id("agent-history")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(layout::SPACE_LG))
            .pb(px(layout::SPACE_SM))
            .track_scroll(&chat.scroll);
        if chat.turns.is_empty() && chat.error.is_none() {
            if chat.installed() {
                history = history.child(chat.introduction(self, t, cx));
            } else if chat.availability == Availability::Unknown {
                history = history.child(
                    div()
                        .pt(px(layout::SPACE_LG))
                        .text_color(t.text_muted)
                        .child("Checking installed agents…"),
                );
            }
        }
        let page = chat.history_page;
        let range = history_range(chat.turns.len(), page);
        // Copy, edit and dashboard actions address the original turn, even
        // when only the most recent page is mounted.
        for index in range.clone() {
            history =
                history.child(chat.turns[index].render(index, current, chat.adapter, self, t, cx));
        }
        if chat.availability.needs_setup() {
            history = history.child(chat.sign_in(t, cx));
        }
        let mut panel = div()
            .id("agent-panel")
            .debug_selector(|| "agent-panel".into())
            // The panel is chrome over the window frost, like the sidebar.
            // Don't let a command in the composer run SQL or apply grid edits.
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
            .text_color(t.text)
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
                            "Show earlier messages",
                            (range.start > 0).then_some(page + 1),
                        ))
                        .child(format!(
                            "{}–{} of {} turns",
                            range.start + 1,
                            range.end,
                            chat.turns.len()
                        ))
                        .child(arrow(
                            "chat-newer",
                            icon::CHEVRON_RIGHT,
                            "Show newer messages",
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
                    .child(format!("{} is working…", chat.adapter.label())),
            );
        }
        if let Some(error) = chat.error {
            panel = panel.child(chat.recovery(error, t, cx));
        }
        Some(
            panel
                .child(chat.composer(grid, self, t, cx))
                .into_any_element(),
        )
    }
}

impl Chat {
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

    fn clear_session(&mut self) {
        self.session = None;
        self.setup = false;
        self.permission = None;
        self.turns.clear();
        self.recent.clear();
        self.history_page = 0;
        self.error = None;
        self.attachment = None;
        // A grant belongs to the conversation, including its provider.
        self.mcp = false;
        self.mcp_session = None;
        self.pending_script = None;
        self.scroll = gpui::ScrollHandle::new();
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
                    .child(current.label()),
            );
        if !self.turns.is_empty() || self.busy {
            return row.px(px(layout::SPACE_SM)).into_any_element();
        }
        let workspace = cx.weak_entity();
        ui::control("chat-adapter", Tone::Quiet, Control::Standard)
            .debug_selector(|| "chat-adapter".into())
            .accessibility_label(format!("Choose agent, currently {}", current.label()))
            .tooltip("Choose agent")
            .min_w_0()
            .px(px(layout::SPACE_SM))
            .child(row.child(ui::row_icon(t, icon::CHEVRON_DOWN)))
            .dropdown_menu(move |mut menu, _, _| {
                // Leave room for the installation status even for short names.
                let width = px(layout::AGENT_PANEL_WIDTH - 2. * layout::SPACE_LG);
                menu = menu.min_w(width).max_w(width);
                for (index, adapter) in Adapter::ALL.into_iter().enumerate() {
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
                                        .whitespace_normal()
                                        .text_color(t.text_muted)
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .debug_selector(move || {
                                            format!("chat-status-{index}-{}", status[index])
                                        })
                                        .child(status[index]),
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
                                    && chat.turns.is_empty()
                                    && !chat.busy
                                {
                                    if adapter != chat.adapter {
                                        chat.clear_session();
                                        chat.model = setup::Model::Default;
                                        chat.models.clear();
                                        chat.adapter = adapter;
                                        chat.login = None;
                                        chat.availability = Availability::Unknown;
                                        chat.probe_agent(Probe::Selected, cx);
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
        let (action, label) = if self.busy {
            (icon::STOP, "Stop agent")
        } else {
            (icon::PLUS, "New chat")
        };
        let setup = "Agent setup and privacy";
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
                        icon_button("reset-chat", action, Tone::Quiet, Control::Compact, t)
                            .tooltip(if self.busy { label } else { "New chat or switch agents" })
                            .accessibility_label(label)
                            .debug_selector(|| "reset-chat".into())
                            .on_click(cx.listener(|w, _, window, cx| {
                                if w.chat_enabled(cx) && let Some(chat) = &mut w.chat {
                                    if chat.busy {
                                        chat.session = None;
                                        chat.mcp_session = None;
                                        chat.pending_script = None;
                                        if let Some(turn) = chat.turns.last_mut() {
                                            turn.results.clear();
                                        }
                                        chat.permission = None;
                                        chat.busy = false;
                                        chat.error = Some("Stopped. Start a new chat to continue.");
                                        w.end_chat_turn(cx);
                                    } else {
                                        chat.clear_session();
                                        chat.probe_agent(Probe::Selected, cx);
                                        chat.input.update(cx, |input, cx| {
                                            input.set_value("", window, cx)
                                        });
                                        chat.input.focus_handle(cx).focus(window, cx);
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        icon_button("hide-chat", icon::CLOSE, Tone::Quiet, Control::Compact, t)
                            .accessibility_label("Hide conversation")
                            .debug_selector(|| "hide-chat".into())
                            .tooltip("Hide conversation")
                            .on_click(cx.listener(|w, _, window, cx| w.toggle_chat(&ToggleAgentPanel, window, cx))),
                    ),
            )
            .children(self.account_row(t, cx))
            .when(self.installed(), |header| header.child(self.model_controls(t, cx)))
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
                            if self.login.is_some() {
                                details.child(format!("Uses your installed {} CLI. Manage sign-in and billing in that tool.", self.adapter.label()))
                            } else {
                                details.child(format!("Run “{}” in a terminal to sign in. DBDelve starts {} on your first message.",
                                    self.adapter.sign_in_command, self.adapter.label())).child(self.command(t))
                            }
                        })
                        .child(div().text_color(t.text_muted).child(
                            "The agent’s own tools can send prompts and results to its provider. DBDelve permissions apply only to DBDelve tools.",
                        )),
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
                .accessibility_label("Copy launch command")
                .tooltip("Copy launch command")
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
            .child(div().text_color(t.danger).child(error))
            .when(
                self.login.is_none() && !self.adapter.is_missing(error) && !self.setup,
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
                                    "Restore the draft without attachments."
                                } else {
                                    "Clear the draft to restore."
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
                            .accessibility_label("Restore question")
                            .tooltip("Restore question in a new chat without sending")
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

    fn introduction(&self, workspace: &Workspace, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let tools = self.mcp && workspace.chat_tools_available();
        let (first, prompt) = if self.attachment.is_some() {
            (
                "Build a dashboard",
                "Build a dashboard with totals and a breakdown using these columns.",
            )
        } else if tools && workspace.chat_dashboard_available() {
            (
                "Build a dashboard",
                "Build a dashboard from a shared table on the selected connection. Show the totals and a breakdown.",
            )
        } else {
            (
                "Plan a dashboard",
                "Help me plan a sales dashboard. Which metrics and columns do I need?",
            )
        };
        let explore = if self.attachment.is_some() {
            (
                "Explore these columns",
                "Which questions can I answer using these columns?",
            )
        } else if tools {
            (
                "Explore shared data",
                "Which connections can I use, and what tables can I explore?",
            )
        } else {
            (
                "Find duplicate rows",
                "How do I find duplicate rows without changing my data?",
            )
        };
        let empty = self.input.read(cx).text().len() == 0;
        let starter = |id: &'static str, path, title: &'static str, text: &'static str| {
            ui::control(id, Tone::Quiet, Control::Standard)
                .debug_selector(move || id.into())
                .accessibility_label(title)
                .tooltip(if empty {
                    "Insert a draft to edit before sending"
                } else {
                    "Clear your draft to use this suggestion"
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
                                .text_color(if empty { t.accent } else { t.text_faint }),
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
            .pt(px(4. * layout::SPACE_LG))
            .min_w_0()
            .gap(px(layout::SPACE_LG))
            .child(
                Self::provider_mark(t, layout::TITLEBAR_HEIGHT)
                    .debug_selector(|| "chat-welcome-mark".into()),
            )
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(layout::chrome(layout::TEXT_LG)))
                    .child("How can I help?"),
            )
            .child(
                div()
                    .w(px(layout::chrome(3. * layout::CONTROL_MIN_WIDTH)))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_XS))
                    .child(starter("chat-example", icon::CHART, first, prompt))
                    .child(starter("chat-explore", icon::SEARCH, explore.0, explore.1))
                    .child(starter(
                        "chat-sql",
                        icon::QUERIES_SQL,
                        "Write a SQL query",
                        "Help me write a SQL query to group sales by month.",
                    )),
            )
            .child(
                div()
                    .text_center()
                    .whitespace_normal()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child("Your provider may receive prompts and results."),
            )
    }

    fn composer(
        &self,
        grid: Option<&ResultGrid>,
        workspace: &Workspace,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let attached = self.attachment.is_some();
        let stale = attached && self.attachment != grid.map(ResultGrid::fetched_revision);
        let columns_label = match (self.attachment, grid) {
            (Some(_), Some(grid)) if !stale => match grid.columns().len() {
                1 => "1 column attached".into(),
                n => format!("{n} columns attached"),
            },
            (Some(_), _) => "Detach columns".into(),
            _ => "Attach columns".into(),
        };
        let available = workspace.chat_tools_available();
        let enabled = self.mcp && available;
        let locked = !self.turns.is_empty() || self.busy || self.error.is_some();
        let scope = if !enabled && available && !locked {
            "Use shared connections"
        } else if !enabled {
            "DBDelve tools off"
        } else if workspace.agent_reachable_profiles().next().is_some() {
            "All shared connections"
        } else {
            "No connections shared"
        };
        let tools_tip = if !available {
            "Set up database access in Settings → AI Features.".to_owned()
        } else if enabled {
            let action = if locked {
                "Start a new chat to turn off database tools."
            } else {
                "Turn off database tools for this chat."
            };
            format!("{action} {}", workspace.settings.agent_policy.summary())
        } else if locked {
            "Start a new chat to use shared connections.".to_owned()
        } else {
            format!(
                "Allow this agent to use all shared connections for this chat. {}",
                workspace.settings.agent_policy.summary()
            )
        };
        let columns_tip = if attached {
            "Detach columns"
        } else {
            "Attach columns for one message. Shares names and types from an agent-visible result with schema access."
        };
        let ready = self.installed()
            && !self.busy
            && self.model.id(cx).is_ok()
            && self.error.is_none()
            && !stale
            && has_message(self.input.read(cx));
        let side = px(layout::chrome(layout::CONTROL_HEIGHT));
        let send = ui::control("send-chat", Tone::Quiet, Control::Standard)
            .w(side)
            .rounded(side / 2.)
            .p_0()
            .flex_shrink_0()
            .debug_selector(|| "send-chat".into())
            .accessibility_label("Send message")
            .tooltip(if self.installed() {
                "Enter to send · Shift+Enter for a new line"
            } else {
                "Finish agent setup to send your draft"
            })
            .disabled(!ready)
            .when(ready, |button| {
                button
                    .custom(
                        ButtonCustomVariant::new(cx)
                            .color(t.accent.into())
                            .foreground(t.on_accent.into())
                            .hover(t.accent.alpha(layout::ACCENT_HOVER).into())
                            .active(t.accent.alpha(layout::ACCENT_PRESSED).into()),
                    )
                    .bg(t.accent)
            })
            .when(!ready, |button| button.bg(t.element_hover))
            .child(
                icon(icon::SEND)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(if ready { t.on_accent } else { t.text_muted }),
            )
            .on_click(cx.listener(|w, _, window, cx| w.send_chat(window, cx)));
        let options = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(
                icon_button("chat-mcp", icon::DATABASE, Tone::Quiet, Control::Compact, t)
                    .debug_selector(|| "chat-mcp".into())
                    .accessibility_label("Use shared connections")
                    .selected(enabled)
                    .toggled(enabled)
                    .disabled(locked || !available)
                    .tooltip(tools_tip)
                    .on_click(cx.listener(|w, _, _, cx| {
                        if w.chat_tools_available()
                            && let Some(chat) = &mut w.chat
                            && chat.turns.is_empty()
                            && !chat.busy
                            && chat.error.is_none()
                        {
                            chat.mcp = !chat.mcp;
                            chat.mcp_session = None;
                            cx.notify();
                        }
                    })),
            )
            .child(
                icon_button(
                    "chat-columns",
                    icon::TABLE,
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .debug_selector(|| "chat-columns".into())
                .accessibility_label(columns_label.clone())
                .selected(attached)
                .toggled(attached)
                .disabled(!attached && grid.is_none())
                .tooltip(columns_tip)
                .on_click(cx.listener(|w, _, _, cx| {
                    let revision = w.shared_grid(cx).map(ResultGrid::fetched_revision);
                    if let Some(chat) = &mut w.chat {
                        chat.attachment = if chat.attachment.is_some() {
                            None
                        } else {
                            revision
                        };
                        cx.notify();
                    }
                })),
            )
            .child(
                div()
                    .debug_selector(move || {
                        if enabled {
                            "chat-tools-on".into()
                        } else {
                            "chat-tools-off".into()
                        }
                    })
                    .flex_1()
                    .min_w_0()
                    .px(px(layout::SPACE_XS))
                    .whitespace_normal()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(scope)
                    .when(attached && !stale, |d| {
                        d.child(
                            div()
                                .text_color(t.text)
                                .font_weight(FontWeight::MEDIUM)
                                .child(columns_label),
                        )
                    }),
            )
            .child(send);
        div()
            .p(px(layout::SPACE_MD))
            .min_w_0()
            .flex_shrink_0()
            .child(
                div()
                    .debug_selector(|| "chat-composer".into())
                    .p(px(layout::SPACE_SM))
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_SM))
                    .border_1()
                    .border_color(if stale {
                        t.danger.alpha(0.7)
                    } else {
                        t.border_strong
                    })
                    .rounded(px(layout::RADIUS_CARD))
                    .bg(t.data_glass())
                    .child(
                        div()
                            .debug_selector(|| "agent-chat-input".into())
                            .min_w_0()
                            .child(
                                Textarea::new(&self.input)
                                    .appearance(false)
                                    .aria_label("Message to agent"),
                            ),
                    )
                    .when(stale, |pane| {
                        pane.child(
                            div()
                                .px(px(layout::SPACE_XS))
                                .whitespace_normal()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.danger)
                                .child("Return to the attached result or detach its columns."),
                        )
                    })
                    .child(options),
            )
    }
}

impl Turn {
    fn render(
        &self,
        index: usize,
        current: Option<(u64, u64)>,
        adapter: Adapter,
        workspace: &Workspace,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let answer = if self.dashboard.is_some() {
            dashboard_prose(&self.text)
        } else {
            self.text.clone()
        };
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
                        .max_w(gpui::relative(0.94))
                        .min_w_0()
                        .rounded(px(layout::RADIUS_PANEL))
                        .p(px(layout::SPACE_MD))
                        .bg(t.element_active)
                        .child(self.question.clone())
                        .when(self.source.is_some(), |bubble| {
                            bubble.child(
                                div()
                                    .mt(px(layout::SPACE_XS))
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .text_color(t.text_muted)
                                    .child("Column names and types attached"),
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
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(adapter.label()),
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
                                    .tooltip("Copy response")
                                    .accessibility_label("Copy response")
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
            .children(self.tools.iter().map(|tool| {
                div()
                    .flex()
                    .gap(px(layout::SPACE_SM))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(ui::row_icon(t, icon::THROUGH))
                    .child(div().min_w_0().child(one_line(tool)))
            }))
            .when(!answer.is_empty(), |entry| entry.child(answer));
        if let Some(source) = &self.dashboard {
            let profile = workspace.result_profile(&self.results);
            let unavailable = if self.source.is_some() {
                (current != self.source)
                    .then_some("Return to the attached result to open this dashboard.")
            } else if self.results.is_empty() {
                Some("This result expired. Ask the agent to run the read again.")
            } else if profile.is_none() {
                Some("This connection is no longer shared for reads.")
            } else if profile.map(|p| &p.id) != workspace.profile().map(|p| &p.id) {
                Some("Switch to this connection to open the dashboard.")
            } else {
                None
            };
            let hint = unavailable.unwrap_or(if source.starts_with('{') {
                "Review the layout before opening the dashboard."
            } else {
                "Review the Luau code. Opening runs it in a local sandbox."
            });
            let code = || {
                div()
                    .min_w_0()
                    .bg(t.data_glass())
                    .p(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .font_family(fonts(cx).editor.clone())
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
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
                                .child("Dashboard proposal"),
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
                        " · Partial result"
                    } else {
                        ""
                    };
                    let label = if self.results.len() > 1 {
                        format!("Dataset {dataset} · ")
                    } else {
                        String::new()
                    };
                    let rows = data.rows.len();
                    let columns = data.columns.len();
                    let row_unit = if rows == 1 { "row" } else { "rows" };
                    let column_unit = if columns == 1 { "column" } else { "columns" };
                    review = review
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("{label}Executed SQL")),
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
                            code()
                                .id(("dashboard-sql", index * RECENT_RESULTS + dataset))
                                .debug_selector(move || {
                                    if dataset == 0 {
                                        "chat-dashboard-sql".to_string()
                                    } else {
                                        format!("chat-dashboard-sql-{dataset}")
                                    }
                                })
                                .max_h(px(110.))
                                .overflow_scroll()
                                .child(ui::visible(&result.sql).display),
                        );
                }
            }
            entry = entry.child(
                review
                    .child(div().font_weight(FontWeight::MEDIUM).child(
                        if source.starts_with('{') {
                            "JSON layout"
                        } else {
                            "Luau layout"
                        },
                    ))
                    .child(
                        code()
                            .id(("dashboard-source", index))
                            .debug_selector(|| "chat-dashboard-source".into())
                            .max_h(px(160.))
                            .overflow_scroll()
                            .child(ui::visible(source).display),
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
                            "Open dashboard",
                            Tone::Primary,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "open-chat-dashboard".into())
                        .tooltip("Open the reviewed layout on local rows without running SQL")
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
                            "Edit in Chart",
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
    for (allow, label) in [(false, "Deny"), (true, "Allow")] {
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
                        .child("Agent permission request"),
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
        let prose = dashboard_prose(&multiple);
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
            question: "Build a board".into(),
            text: answer.clone(),
            tools: vec![],
            source: None,
            chart: None,
            dashboard: None,
            results: vec![],
        };
        turn.bind_query_dashboard(None);
        assert!(turn.dashboard.is_none());
        assert!(turn.text.contains("Cannot match"));
        let (start, end) = answer.split_at(answer.find(id).unwrap() + 6);
        assert_eq!(
            completed_receipts(start, &[Event::Text(end.into()), Event::Done(true)]),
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
                completed_receipts(start, &[Event::Text(end.into()), Event::Done(true)]),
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
                question: String::new(),
                text: format!("{DASHBOARD}\nresult_id: {ids}\n{layout}\n```"),
                tools: vec![],
                source: None,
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
        assert!(!prompt.contains("execute_sql"));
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
