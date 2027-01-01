//! Agent visibility, file grants and the bridge.
//!
//! One door, because the sweep of the agent calls still pending against a
//! profile has to run exactly when the profile is hidden, and a second writer
//! would be one more path to tell about it. Granting is the asymmetric half:
//! it needs the owner's confirmation, so it is refused unless the visibility
//! dialog is open for that very profile. The dedicated chat files profile
//! has its own file confirmation and uses the same locked save and sweep.
//!
//! The other half is the bridge: what an agent's call becomes once the socket
//! thread has handed it over. Everything a call does happens here, on the
//! foreground, reached only through [`Workspace::on_agent_message`].

mod samples;

use std::{
    collections::{HashMap, VecDeque},
    sync::mpsc::SyncSender,
    time::{Duration, Instant},
};

use super::agent_read::{self, AgentWork, Approved, Resolved, explain_statement};
use super::agent_workspace::PendingUiAction;
use super::agent_write;
use super::*;
use crate::{
    agent::{
        CallArgs, CallId, EXPIRY, Inbound, Reply, Status,
        policy::{
            PolicyLevel, PolicyRow, SqlPolicyDecision, resolve_sql, sql_class_denied_text,
            tool_denied_text,
        },
        result::Total,
        tools::Tool,
    },
    db::ConnectionConfig,
    sql::{AgentVerdict, ApprovalKind, agent_gate_for, approval_kind, creates_index_concurrently},
    ui::size_fact,
};

/// Changes read from the same snapshot as the visibility flags. A save
/// carries the file's shortcuts forward without changing the running keymap.
#[derive(Default)]
pub(super) struct SavedChoices {
    pub(super) hidden: Vec<String>,
    pub(super) keybindings: HashMap<String, String>,
    pub(super) removed_board_owners: HashSet<String>,
    pub(super) ambiguous_board_owner: bool,
}

/// Status of a local temporary profile during the locked settings read.
/// Ambiguous, unavailable and retargeted IDs have no entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileTarget {
    Vacant,
    Matching,
}

/// What the agent bridge holds while it is running.
#[derive(Default)]
pub(crate) struct AgentState {
    /// Exactly the data tabs offered when the visibility dialog opened.
    pub(super) visibility_files: Vec<(u64, String)>,
    pub(super) remember_files: bool,
    file_prompt: Option<(gpui::EntityId, bool, Vec<store::FileGrant>)>,
    saved_file_profiles: HashMap<String, FileTarget>,
    /// The socket and the task that drains it, or nothing when no bridge runs.
    /// Dropping it is what stops listening.
    pub(crate) bridge: Option<Bridge>,
    /// The presence connections open now: agents attached, whether or not they
    /// have asked anything.
    pub(crate) presence: Vec<crate::agent::ConnId>,
    /// The calls waiting on an answer from a person, found by their id and
    /// never by their place in this list. Reads are not here: they wait for
    /// nobody, and live in their [`agent_read::Lane`].
    pub(crate) calls: Vec<PendingCall>,
    /// Workspace-control calls ready to run that need `&mut Window`, drained
    /// via `window_handle.update` or the next render frame.
    pub(crate) pending_ui_actions: VecDeque<PendingUiAction>,
    /// What this window's own access action decided and no save has written
    /// yet: `true` from turning access on, `false` from the kill switch. Set
    /// by those two actions only, and cleared by the next save that writes
    /// the file, so it is the one way this window changes `agent_access`.
    pub(crate) access_choice: Option<bool>,
    /// The profiles, by id, whose `agent_visible` this window changed and no
    /// save has written yet; a failed write keeps them. Every other profile's
    /// flag is the file's: see
    /// [`Workspace::adopt_saved_visibility`].
    pub(crate) visibility_choices: HashSet<String>,
    /// The AI Features switch as this window set it, while no save has
    /// written it yet. Every read of the file takes on the file's switch and
    /// then this, so a change saved in another window reaches the one serving
    /// agents and a save here writes only what this window changed.
    pub(crate) ai_features_choice: Option<bool>,
    /// The policy rows this window set and no save has written yet, applied
    /// over the file's policy as [`Self::ai_features_choice`] is: one row
    /// changed here never writes back another window's other rows.
    pub(crate) policy_choices: Vec<(PolicyRow, PolicyLevel)>,
    /// Each profile's mode as the file held it at the last read, by id. An
    /// agent's call is judged under the lower of this and the window's own, so
    /// a mode lowered in another window holds here without reconnecting
    /// anything of the user's, and a save writes it back unless
    /// [`Self::mode_choices`] names the profile.
    pub(crate) saved_modes: HashMap<String, Mode>,
    /// The profiles, by id, whose mode this window set and no save has written
    /// yet.
    pub(crate) mode_choices: HashSet<String>,
    /// The calls that have ended, newest first, at most [`AUDIT_CAP`].
    pub(crate) log: VecDeque<LogEntry>,
    /// [`store::profiles_stamp`] as [`Workspace::adopt_saved_visibility`] last
    /// found it, taken before that read.
    pub(crate) visibility_stamp: Option<(std::time::SystemTime, u64)>,
    /// The agent's own connections, by profile id: never the user's.
    pub(crate) lanes: HashMap<String, agent_read::Lane>,
    /// Unfinished requests from the panel's current turn, including requests
    /// for approval and edits being validated off-thread. External MCP calls
    /// are independent of the panel.
    pub(super) chat_calls: HashSet<u64>,
    /// Per-call session tags, retained only until the call is recorded.
    pub(super) chat_reads: HashMap<u64, chat_result::Tag>,
    /// Recent replies awaiting confirmation from their socket writers.
    pub(super) pending_chat: VecDeque<(CallId, chat_result::Tag, chat_result::ResultSet)>,
    // Each shim can reuse only its own delivered previews. Session and
    // per-session limits are enforced together in chat_result::remember.
    pub(super) mcp_results: VecDeque<(String, chat_result::ResultSet)>,
    pub(super) dashboard_jobs: HashSet<String>,
    /// The sessions whose files the user approved, with the profile that
    /// holds them: they may open dashboards from those without a second ask.
    pub(super) file_dashboards: HashSet<(String, String)>,
    // Testing is cancellable like an approval but never appears in the queue.
    testing: Vec<PendingCall>,
    test_slots: std::sync::Arc<()>,
    pub(super) sample_reports: HashMap<u64, String>,
    /// What opens an agent's connection; `None` is the real open. Tests put
    /// one here to stand in for an open that never returns.
    pub(crate) opener: Option<agent_read::Opener>,
    /// Profiles, by id, whose live agent connection was found to hold `SUPER`,
    /// `ALL PRIVILEGES`, or superuser privileges.
    pub(crate) privileged_profiles: HashSet<String>,
    /// What runs an approved write; `None` is [`agent_write::open_for_write`].
    /// Tests put one here to hold a write running.
    pub(crate) write_runner: Option<agent_write::WriteRunner>,
    /// The approved writes running now, found by their id. Each holds no
    /// connection and no way to cancel it: see [`agent_write`].
    pub(crate) writes: Vec<agent_write::Writing>,
    /// The server version an agent connection to each profile reported, by
    /// profile id, with the config it was opened from: the gate dates the
    /// built-in list by it ([`crate::sql::agent_gate_on`]), and a config that
    /// has changed since is a server not yet asked.
    pub(crate) server_versions: HashMap<String, (ConnectionConfig, u32)>,
    /// The call whose Approve is live: the approval in front, once
    /// [`ARM_DELAY`] has passed since it was shown. At most one.
    pub(crate) armed: Option<CallId>,
    /// The approval [`Workspace::reveal_approval`] last started the arm for.
    pub(crate) revealed: Option<CallId>,
    /// The last call whose reveal asked the OS for the person's attention. Calls
    /// are shown oldest first and ids rise, so a call that never asked is one
    /// other than this.
    pub(crate) attended: Option<CallId>,
    /// The one-shot timer that sets `armed`. Replaced, and so cancelled, each
    /// time the dialog in front is revealed.
    _arming: Option<gpui::Task<()>>,
    /// Unix milliseconds when this window's bridge started, or 0 when none
    /// has: with a call's id, what pairs the lines of the audit file. A call's
    /// id is the counter of its connection, which starts again each run.
    pub(crate) session: u64,
    /// The file approved statements are recorded in.
    audit: store::AuditLog,
}

// ponytail: the wait between an approval being shown and its Approve working,
// a decision and not a setting: long enough that a click or keystroke already
// in flight when the dialog appeared cannot land on an Approve that did not
// exist when it began. The upgrade is a setting.
pub(crate) const ARM_DELAY: Duration = Duration::from_millis(1500);

/// What an approval that was approved is told when the line that says it is
/// about to run could not be written. Nothing was opened.
pub(super) const NOT_RECORDED: &str =
    "DBDelve could not record the statement before running it, so it was not run.";

pub(super) const AUDIT_WARNING: &str = "DBDelve could not save the outcome to the audit file.";

/// What an approval that was approved is told when the statement, the
/// connection or the profile's access level is not what it was when the person
/// was shown it. Nothing was opened.
pub(super) const CHANGED_SINCE_SHOWN: &str = "The statement, the connection or its access level changed after it was shown, so it was not run.";

// ponytail: the list the Agent activity dialog reads is this session's own and
// keeps the last five hundred calls, in memory only, because a longer list is
// not read. `agent-audit.jsonl` is what outlives the window.
pub(crate) const AUDIT_CAP: usize = 500;

/// How many characters of an agent's own statement an audit entry keeps.
pub(super) const AUDIT_SQL_CAP: usize = 4096;

/// What an entry's SQL ends with once it was cut at [`AUDIT_SQL_CAP`].
pub(super) const SQL_CLIPPED: &str = " [clipped]";

/// What was decided about a statement before it ran, as the audit says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AuditVerdict {
    /// The gate let it through and it ran on the agent's own connection.
    Run,
    /// The gate held it for a person: the lowest mode that lets it run, and the
    /// expiry text of a statement that schedules a removal.
    Approve { mode: Mode, expiry: Option<String> },
    /// The gate refused it, for this reason.
    Refuse(String),
}

impl AuditVerdict {
    /// On-disk audit records keep the original wording across display languages.
    fn audit_line(&self) -> String {
        match self {
            Self::Run => "Ran".into(),
            Self::Approve { mode, expiry } => {
                let mode = mode.audit_label();
                match expiry {
                    Some(expiry) => format!("Needs approval at {mode}. {expiry}"),
                    None => format!("Needs approval at {mode}"),
                }
            }
            Self::Refuse(reason) => format!("Refused: {reason}"),
        }
    }

    /// The line the Agent activity dialog shows for it.
    pub(crate) fn line(&self) -> String {
        match self {
            Self::Run => crate::i18n::t("agent.ran").to_string(),
            Self::Approve {
                mode,
                expiry: Some(expiry),
            } => crate::i18n::tf(
                "agent.needs_approval_at",
                &[("mode_label", &(mode.label())), ("expiry", &expiry)],
            ),
            Self::Approve { mode, expiry: None } => crate::i18n::tf(
                "agent.needs_approval_at_2",
                &[("mode_label", &(mode.label()))],
            ),
            Self::Refuse(reason) => crate::i18n::tf("agent.refused", &[("reason", &reason)]),
        }
    }

    /// What the audit says of a gate verdict that held or refused a statement;
    /// `None` for `Run`, which the read itself gives its verdict.
    pub(super) fn held_by(verdict: AgentVerdict) -> Option<Self> {
        match verdict {
            AgentVerdict::Run => None,
            AgentVerdict::Approve(verdict, expiry) => Some(Self::Approve {
                mode: verdict.mode,
                expiry: expiry.map(|expiry| expiry.to_string()),
            }),
            AgentVerdict::Refuse(reason) => Some(Self::Refuse(reason.to_string())),
        }
    }
}

/// What a call knew about itself at its end, beyond who made it and how it
/// ended. A call that has none of these, such as a catalog listing, takes the
/// default.
#[derive(Default)]
pub(crate) struct CallFacts {
    pub(crate) verdict: Option<AuditVerdict>,
    /// The statement exactly as the agent sent it.
    pub(crate) sql: Option<String>,
    /// How many rows went back to the agent, and how many there were.
    pub(crate) shown: Option<usize>,
    pub(crate) total: Option<Total>,
    /// Whole milliseconds from the call's arrival to its end.
    pub(crate) elapsed_ms: u64,
    /// What the server said of a call that failed, as [`audited_error`] keeps
    /// it, with any sentence of DBDelve's own after it.
    pub(crate) error: Option<String>,
    /// The caller hung up before the call ended.
    pub(crate) requester_gone: bool,
    /// What the person decided about a statement that waited for them. It also
    /// keeps the audit file's statement whole.
    pub(crate) decision: Option<Decision>,
    /// The engine of the profile the call was about, for the audit file.
    pub(crate) engine: Option<Engine>,
    /// The bridge session the call was accepted in, for a call that can
    /// outlive its bridge (an approved write); `None` is the current one.
    pub(crate) session: Option<u64>,
}

/// What a person did with a statement that waited for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Decision {
    Approved,
    /// The person's Deny.
    Rejected,
    Expired,
    /// DBDelve took the question back before the person answered: its profile
    /// was hidden from agents, or agent access was turned off.
    Withdrawn,
}

/// One line of `agent-audit.jsonl`, the record of every call an agent made. It
/// names the statement, who decided when a person did, and how the call ended, and
/// never a row value: what the database held does not belong in a file kept
/// for longer than a session. An error is kept as [`audited_error`] has it,
/// for that reason; a value a server writes unquoted in its own words is the
/// one kind the cut cannot tell apart. `v` leads so a later shape can be told
/// apart.
/// JSON escapes every newline, so text an agent sent cannot start a line.
#[derive(serde::Serialize)]
pub(super) struct AuditLine<'a> {
    v: u8,
    session: u64,
    id: u64,
    at: u64,
    /// `started` before a statement is sent, `outcome` once the call ended.
    phase: &'static str,
    tool: Tool,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<Decision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<Status>,
    requester_gone: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    shown: Option<usize>,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    /// The statement whole when a person approved it, and cut at
    /// [`AUDIT_SQL_CAP`] characters otherwise: clipping the record of what a
    /// person approved would defeat it.
    #[serde(skip_serializing_if = "Option::is_none")]
    sql: Option<&'a str>,
}

/// One call that ended: its names, its code, its time and what the agent sent.
/// Never a row: the audit shows that a read happened and how much came back,
/// not what was in it. Held in memory and gone with the window.
#[derive(Clone, Debug)]
pub(crate) struct LogEntry {
    /// Unix milliseconds when the call ended, as the palette's history keeps
    /// its own.
    pub(crate) at: u64,
    pub(crate) id: CallId,
    pub(crate) tool: Tool,
    /// The profile's own name, as it read when the call resolved to it.
    pub(crate) resolved: Option<String>,
    /// What the agent called a connection that resolved to nothing: cut to 64
    /// characters with control characters removed, and shown as the agent's
    /// words, never as DBDelve's.
    pub(crate) asked: Option<String>,
    pub(crate) status: Status,
    /// The answer could not be delivered, because its caller had already gone.
    pub(crate) requester_gone: bool,
    /// `None` for the tools that carry no statement.
    pub(crate) verdict: Option<AuditVerdict>,
    /// The agent's statement, cut at [`AUDIT_SQL_CAP`] characters.
    pub(crate) sql: Option<String>,
    pub(crate) shown: Option<usize>,
    pub(crate) total: Option<Total>,
    pub(crate) elapsed_ms: u64,
    /// The error of a call that failed, as [`CallFacts::error`] has it, cut at
    /// [`AUDIT_SQL_CAP`] characters. An audit warning can also appear here
    /// even when the call succeeded.
    pub(crate) error: Option<String>,
    /// What the person decided, for a call that waited for one.
    pub(crate) decision: Option<Decision>,
}

impl LogEntry {
    /// Whether the agent was given fewer rows than there were, or than the
    /// statement could have returned.
    pub(crate) fn capped(&self) -> bool {
        match (self.shown, self.total) {
            (_, Some(Total::AtLeast(_))) => true,
            (Some(shown), Some(Total::Exact(total))) => total > shown,
            _ => false,
        }
    }
}

/// How many characters of an agent's own text the log keeps.
const ASKED_CAP: usize = 64;

pub(crate) fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Whole milliseconds since `arrived`, truncated.
pub(crate) fn elapsed_ms(arrived: Instant) -> u64 {
    arrived.elapsed().as_millis() as u64
}

impl AgentState {
    /// Write one ended call at the front of the log. Called once per call, from
    /// the places that answer it. Entries are ordered by insertion and never by
    /// their time, so two calls that end in the same millisecond keep the order
    /// they ended in. Returns whether the persistent outcome was saved.
    pub(super) fn record(
        &mut self,
        id: CallId,
        tool: Tool,
        resolved: Option<String>,
        asked: Option<&str>,
        status: Status,
        facts: CallFacts,
    ) -> bool {
        self.sample_reports.remove(&id.0);
        self.chat_calls.remove(&id.0);
        self.chat_reads.remove(&id.0);
        // What the in-memory log keeps of the statement and of an error that
        // may echo it, cut so the dialog stays cheap to draw.
        let cut_sql = facts.sql.clone().map(clipped);
        let cut_error = facts.error.clone().map(clipped);
        // The one place an outcome line is written, so the file and the log say
        // the same of every call, whether it waited or not. A call that waited
        // for a person keeps its statement whole, since cutting the record of
        // what was approved would defeat it; a plain read keeps the cut.
        let waited = facts.decision.is_some();
        let line = AuditLine {
            v: 1,
            session: facts.session.unwrap_or(self.session),
            id: id.0,
            at: unix_millis(),
            phase: "outcome",
            tool,
            profile: resolved.as_deref(),
            engine: facts.engine.map(Engine::as_str),
            verdict: facts.verdict.as_ref().map(AuditVerdict::audit_line),
            decision: facts.decision,
            status: Some(status),
            requester_gone: facts.requester_gone,
            shown: facts.shown,
            elapsed_ms: facts.elapsed_ms,
            error: if waited {
                facts.error.as_deref()
            } else {
                cut_error.as_deref()
            },
            sql: if waited {
                facts.sql.as_deref()
            } else {
                cut_sql.as_deref()
            },
        };
        let saved = self.persist(&line).is_ok();
        // Keep the database result intact. A file error can name local paths,
        // so the activity log and caller get only the audit warning.
        let error = if saved {
            cut_error
        } else {
            tracing::warn!("could not save agent audit outcome");
            Some(match cut_error {
                Some(error) => format!("{error}\n{AUDIT_WARNING}"),
                None => AUDIT_WARNING.to_string(),
            })
        };
        self.log.push_front(LogEntry {
            at: unix_millis(),
            id,
            tool,
            resolved,
            asked: asked.map(|text| {
                text.chars()
                    .filter(|c| !c.is_control())
                    .take(ASKED_CAP)
                    .collect()
            }),
            status,
            requester_gone: facts.requester_gone,
            verdict: facts.verdict,
            sql: cut_sql,
            shown: facts.shown,
            total: facts.total,
            elapsed_ms: facts.elapsed_ms,
            error,
            decision: facts.decision,
        });
        self.log.truncate(AUDIT_CAP);
        saved
    }
}

impl AgentState {
    /// Write the `started` line of a call that is about to run on a lane and
    /// that no person approved (an approved one has its own, written before it
    /// was handed on). Not fail-closed: a read changes nothing, so one whose
    /// line could not be written still runs, and the failure names the file and
    /// never the statement.
    pub(super) fn note_started(
        &mut self,
        id: CallId,
        tool: Tool,
        profile: &str,
        engine: Engine,
        sql: Option<&str>,
        arrived: Instant,
    ) {
        let cut = sql.map(|sql| clipped(sql.to_string()));
        let line = AuditLine {
            v: 1,
            session: self.session,
            id: id.0,
            at: unix_millis(),
            phase: "started",
            tool,
            profile: Some(profile),
            engine: Some(engine.as_str()),
            verdict: sql.map(|_| AuditVerdict::Run.audit_line()),
            decision: None,
            status: None,
            requester_gone: false,
            shown: None,
            elapsed_ms: elapsed_ms(arrived),
            error: None,
            sql: cut.as_deref(),
        };
        if let Err(error) = self.persist(&line) {
            eprintln!("{error}");
        }
    }

    /// Write one line to the audit file. The one door to it, so the writes of
    /// the two phases cannot disagree about the file.
    pub(super) fn persist(&mut self, line: &AuditLine) -> Result<(), String> {
        let json = serde_json::to_string(line)
            .map_err(|error| format!("Could not encode the audit line: {error}"))?;
        self.audit.append(&json)
    }
}

/// `text` cut at [`AUDIT_SQL_CAP`] characters, on a character boundary: a
/// statement, or an error that may echo one. The dialog draws every entry on
/// every frame.
fn clipped(mut text: String) -> String {
    if let Some((cut, _)) = text.char_indices().nth(AUDIT_SQL_CAP) {
        text.truncate(cut);
        text.push_str(SQL_CLIPPED);
    }
    text
}

/// What the audit keeps of what a server said about a call that failed: its
/// first line, up to where it starts to quote or bracket something, with `…`
/// in place of the rest. That is where a server puts a value it names, and the
/// value may be a row's: Postgres's `DETAIL` (`Failing row contains (…)`) is a
/// later line, MySQL writes `Duplicate entry '…'`, SQL Server `(…)`, MongoDB
/// `{ … }`, and a read that casts a column quotes the column's value. A quote
/// between two letters is an apostrophe. `server_text` is already
/// [`agent_read::scrubbed`], so a host or a user written unquoted is gone too.
pub(crate) fn audited_error(server_text: &str) -> String {
    let line = server_text.lines().next().unwrap_or_default();
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let letter = |at: Option<&(usize, char)>| at.is_some_and(|(_, c)| c.is_alphabetic());
    let cut = chars.iter().enumerate().find_map(|(index, &(at, c))| {
        let opens = match c {
            // Not `[`: the scrubber's own `[hidden]` is written with it.
            '"' | '`' | '(' | '{' => true,
            '\'' => {
                !(letter(index.checked_sub(1).and_then(|before| chars.get(before)))
                    && letter(chars.get(index + 1)))
            }
            _ => false,
        };
        opens.then_some(at)
    });
    match cut {
        Some(at) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

/// A call that has been accepted and not yet finished. Dropping it without
/// replying closes the caller's connection with no answer.
pub(crate) struct PendingCall {
    pub(crate) id: CallId,
    pub(crate) tool: Tool,
    /// The profile the call's connection name resolved to when it arrived.
    /// `None` only for `list_connections`, which targets no single profile.
    pub(crate) profile_id: Option<String>,
    /// The profile's own name when the call resolved, kept so the log can name
    /// it after the profile is gone.
    pub(super) profile_name: Option<String>,
    pub(super) reply: std::sync::mpsc::SyncSender<Reply>,
    /// When the call reached [`Workspace::on_agent_message`].
    pub(super) arrived: Instant,
    /// What the person is asked to approve: either a SQL statement or a schema
    /// tool call held by an `Ask` policy row.
    pub(crate) approval: Approval,
    /// Ends the call as `expired` when it fires. Dropped with the call, which
    /// is what cancels it.
    pub(super) _expiry: gpui::Task<()>,
}

/// What a held call asks the human to approve.
#[allow(
    clippy::large_enum_variant,
    reason = "one per call waiting on the user, so a handful at most"
)]
pub(crate) enum Approval {
    Sql(SqlApproval),
    Tool(ToolApproval),
}

impl Approval {
    /// The statement as sent, for a SQL approval, or `None` for a non-SQL tool.
    pub(crate) fn sql(&self) -> Option<&str> {
        match self {
            Self::Sql(sql) => Some(&sql.sql),
            Self::Tool(tool) => tool.args.sql.as_deref(),
        }
    }

    pub(crate) fn engine(&self) -> Option<Engine> {
        match self {
            Self::Sql(sql) => Some(sql.config.engine()),
            Self::Tool(tool) => tool.config.as_ref().map(ConnectionConfig::engine),
        }
    }

    pub(crate) fn audit_verdict(&self) -> Option<AuditVerdict> {
        match self {
            Self::Sql(sql) => AuditVerdict::held_by(sql.verdict.clone()),
            Self::Tool(_) => None,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn gone(&self) -> &std::sync::Arc<std::sync::atomic::AtomicBool> {
        match self {
            Self::Sql(sql) => &sql.gone,
            Self::Tool(tool) => &tool.gone,
        }
    }

    #[cfg(test)]
    pub(crate) fn sql_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Sql(sql) => Some(&mut sql.sql),
            Self::Tool(tool) => tool.args.sql.as_mut(),
        }
    }
}

/// The statement a held `execute_sql` call asks to run, with what the gate and
/// the profile said of it when it arrived. `sql` is exactly what the agent
/// sent: what the dialog draws and what runs, never a copy that was cleaned
/// for the screen.
pub(crate) struct SqlApproval {
    pub(crate) sql: String,
    pub(super) larger_preview: Option<usize>,
    /// The gate's answer at arrival, which the re-gate at Approve must
    /// reproduce.
    pub(crate) verdict: AgentVerdict,
    /// The profile's config at arrival, compared with the current one at
    /// Approve.
    pub(crate) config: ConnectionConfig,
    /// Whether the statement holds the profile's SQLite file against the
    /// user's own readers and writers while it runs, read once when the call
    /// arrived.
    pub(crate) locks_the_file: bool,
    /// The server version `verdict` was given on, so the re-gate at Approve
    /// asks the same question.
    pub(crate) server_version: Option<u32>,
    /// Set by the socket's hangup watcher the moment the caller leaves, before
    /// the window hears of it. Read at Approve, so a click that lands in that
    /// gap starts nothing.
    pub(crate) gone: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// How many rows an `UPDATE` matches, counted while it waits. `None` for a
    /// statement that is not counted.
    pub(crate) matched: Option<Matched>,
    /// The agent's own sentence on why it sent the statement, as it sent it.
    pub(crate) reason: Option<String>,
    /// The agent's program, as it named itself: cut to 40 characters with
    /// control characters removed, since the name is the client's to choose.
    pub(crate) client: Option<String>,
    /// The count's work, stopped on the server when the call ends.
    _counting: Option<Counting>,
}

/// A running count of the rows a held `UPDATE` matches. Dropped with its call,
/// however that ends, and the drop stops the statement on the server too, so a
/// deny, an expiry or an approval never leaves a scan running beside the write.
struct Counting {
    _task: gpui::Task<()>,
    cancel: crate::db::CancelToken,
    /// The count's connection once it is open.
    connection: std::sync::Arc<std::sync::Mutex<Option<crate::db::Connection>>>,
}

impl Drop for Counting {
    fn drop(&mut self) {
        self.cancel.ask();
        let open = self.connection.lock().ok().and_then(|mut slot| slot.take());
        if let Some(connection) = open {
            let cancel = self.cancel.clone();
            // ponytail: a thread per stopped count, not the cancel pool, since
            // a drop has no executor at hand; counts are one per held UPDATE.
            std::thread::spawn(move || {
                if let Err(error) = connection.cancel(&cancel) {
                    tracing::debug!(%error, "stopping a row count failed");
                }
            });
        }
    }
}

/// How many rows a held `UPDATE` would change, as far as is known yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Matched {
    Counting,
    Rows(u64),
    /// The count failed or ran out of time.
    Unknown,
}

impl Matched {
    /// The dialog's line for it.
    pub(crate) fn fact(self) -> String {
        match self {
            Self::Counting => crate::i18n::t("agent.counting_the_rows_it_matches").to_string(),
            Self::Rows(0) => {
                crate::i18n::t("agent.matches_no_rows_now_check_its_where").to_string()
            }
            Self::Rows(1) => crate::i18n::t("agent.matches_1_row_now").to_string(),
            Self::Rows(rows) => crate::i18n::tf("agent.matches_rows_now", &[("rows", &rows)]),
            Self::Unknown => crate::i18n::t("agent.the_rows_it_matches_could_not_be").to_string(),
        }
    }
}

/// A non-`execute_sql` tool call held because its policy row is `Ask`.
pub(crate) struct ToolApproval {
    pub(crate) args: CallArgs,
    pub(crate) config: Option<ConnectionConfig>,
    pub(crate) server_version: Option<u32>,
    pub(crate) gone: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The `(label, value)` argument rows shown in the approval dialog for a
/// non-`execute_sql` tool.
pub(crate) fn tool_approval_args(tool: Tool, args: &CallArgs) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(database) = &args.database {
        rows.push(("database", database.clone()));
    }
    if let Some(schema) = &args.schema {
        rows.push(("schema", schema.clone()));
    }
    if let Some(table) = &args.table {
        rows.push(("table", table.clone()));
    }
    if let Some(routine) = &args.routine {
        rows.push(("routine", routine.clone()));
    }
    if let Some(tab_id) = &args.tab_id {
        rows.push(("tab_id", tab_id.clone()));
    }
    if let Some(query) = &args.query {
        rows.push(("query", query.clone()));
    }
    if let Some(sql) = &args.sql {
        rows.push(("sql", sql.clone()));
    }
    if tool == Tool::ExplainQuery {
        rows.push(("analyze", args.analyze.unwrap_or(false).to_string()));
    }
    if tool == Tool::DescribeTable && args.ddl == Some(true) {
        rows.push(("ddl", "true".to_string()));
    }
    if tool == Tool::RenderDashboard {
        if let Some(ids) = &args.result_ids {
            rows.push(("result_ids", ids.join(" ")));
        }
        if let Some(layout) = &args.layout {
            rows.push(("layout", layout.clone()));
        }
    }
    rows.extend(
        args.paths
            .iter()
            .flatten()
            .map(|path| ("file", path.clone())),
    );
    if tool == Tool::OpenTable {
        rows.push(("view", args.view.unwrap_or_default().name().to_string()));
    }
    rows
}

/// Deterministic source key recorded when a tool approval dialog is drawn and
/// compared byte-for-byte at Approve, matching `SqlApproval`'s check.
pub(crate) fn tool_approval_source(tool: Tool, args: &CallArgs) -> String {
    let mut out = format!("tool:{}", tool.name());
    for (label, value) in tool_approval_args(tool, args) {
        out.push('\0');
        out.push_str(label);
        out.push('=');
        out.push_str(&value);
    }
    out
}

// A successful execution after approval still need not be a plain read.
fn snapshot_refusal(engine: Engine, sql: &str, verdict: &AgentVerdict) -> Option<&'static str> {
    match verdict {
        AgentVerdict::Run => None,
        AgentVerdict::Approve(held, _) => Some(match approval_kind(engine, sql, held) {
            ApprovalKind::EgressRead => "reads outside the database cannot supply a snapshot",
            ApprovalKind::UnlistedCall => "the engine could not verify a function as built-in",
            ApprovalKind::Write => "writes cannot supply a snapshot",
        }),
        AgentVerdict::Refuse(_) => Some("read refused"),
    }
}

fn schema_tool_work(tool: Tool, args: CallArgs) -> AgentWork {
    match tool {
        Tool::ListDatabases => AgentWork::Databases,
        Tool::DescribeTable => AgentWork::Structure {
            schema: args.schema.unwrap_or_default(),
            table: args.table.unwrap_or_default(),
            ddl: args.ddl.unwrap_or(false),
        },
        Tool::ListTables => AgentWork::Catalog {
            schema: Some(args.schema.unwrap_or_default()),
        },
        Tool::SearchSchema => AgentWork::Search {
            query: args.query.unwrap_or_default(),
        },
        Tool::DescribeRoutine => AgentWork::Routine {
            schema: args.schema.unwrap_or_default(),
            routine: args.routine.unwrap_or_default(),
        },
        _ => AgentWork::Catalog { schema: None },
    }
}

/// What a pending call is told when the kill switch ends it.
pub(super) const TURNED_OFF: &str = "Agent access was turned off in DBDelve.";

/// What every call waiting on a profile is told when it is hidden or removed.
/// One sentence for both, so the agent cannot tell which happened.
pub(super) const NO_LONGER_AVAILABLE: &str = "The connection is no longer available to agents.";

/// What an unanswered approval is told. The wait it names is [`EXPIRY`] itself.
fn expired_text() -> String {
    format!(
        "Nobody answered the approval in DBDelve within {} minutes; the statement was not run. \
         Ask the user before sending it again.",
        EXPIRY.as_secs() / 60
    )
}

/// What a denied call is told: the person read the statement and said no, and
/// nothing ran.
const DENIED: &str = "The statement was denied in DBDelve and was not run. Don't send it \
     again; ask the user what they want instead.";

/// A running bridge. Neither field is read: holding them is the point.
pub(crate) struct Bridge {
    _listener: crate::agent::Listener,
    _pump: gpui::Task<()>,
}

/// Why a profile name did not resolve for an agent. Two answers only, and
/// neither echoes the name asked for: the text goes back to the agent as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentLookup {
    /// No agent-visible profile has that name. A hidden profile, a missing one,
    /// one this build cannot open and a near-miss all come back as this, so the
    /// answer says nothing about which of them it was.
    NotAvailable,
    /// More than one agent-visible profile has that name. Counts visible
    /// profiles only, so it discloses nothing about hidden ones.
    Ambiguous,
}

impl std::fmt::Display for AgentLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotAvailable => "no agent-visible connection has that name",
            Self::Ambiguous => "more than one agent-visible connection has that name",
        })
    }
}

/// What `agent_access` holds in the file right now; see
/// [`Workspace::saved_agent_access`].
fn saved_agent_access(plugins: &[&'static crate::db::Plugin]) -> Option<bool> {
    store::peek_profiles(plugins)
        .and_then(|list| list.settings)
        .and_then(|settings| settings.agent_access)
}

/// What `ai_features` holds in the file right now; defaults to `false`.
fn saved_ai_features(plugins: &[&'static crate::db::Plugin]) -> bool {
    store::peek_profiles(plugins)
        .and_then(|list| list.settings)
        .and_then(|settings| settings.ai_features)
        .unwrap_or(false)
}

/// Warning shown when an agent-visible profile logs in as `root` or holds
/// `SUPER` / `ALL PRIVILEGES`. Advisory only; never blocks agent access.
pub(crate) fn privileged_account_warning() -> &'static str {
    crate::i18n::t("agent.privileged_account_warning")
}

/// What the visibility dialog tells the owner about this engine and mode, one
/// entry per sentence. A pure function of the two, so opening the dialog asks
/// no server anything: the hold is what the engine is built to do while the
/// profile is Read-only, not what a live role allows. The sentence about a call
/// to a function DBDelve does not list is what `agent_gate` answers such a call
/// in that mode, and is left out where the gate refuses it. `read_can_block_commits`
/// is [`db::ConnectionConfig::agent_read_can_block_commits`], read by the caller
/// so this stays pure.
pub(crate) fn visibility_facts(
    engine: Engine,
    held: bool,
    mode: Mode,
    read_can_block_commits: Option<bool>,
    privileged_account: bool,
) -> Vec<String> {
    let mut facts = vec![
        crate::i18n::tf("agent.access_level", &[("mode", &mode.label())]),
        engine.read_only_hold().to_string(),
        crate::i18n::t("agent.rows_the_agent_reads_leave_this_machine").to_string(),
    ];
    if privileged_account {
        facts.push(privileged_account_warning().to_string());
    }
    // MongoDB and Redis have no function call to ask about, and Generic at
    // Read-only refuses one, so neither sentence is true there.
    let read_write = mode >= Mode::ReadWrite;
    if engine.syntax() == db::Syntax::Sql && (read_write || !engine.reads_only_listed_calls()) {
        facts.push(
            if read_write || !held {
                crate::i18n::t("agent.calls_to_functions_dbdelve_does_not_list")
            } else {
                crate::i18n::t("agent.calls_to_functions_dbdelve_does_not_list_2")
            }
            .to_string(),
        );
    }
    match read_can_block_commits {
        Some(true) => facts.push(commit_wait().to_string()),
        // WAL as read when the dialog opened; a journal switched back later
        // brings the wait with it, so that is said too.
        Some(false) => facts.push(commit_wait_if_journaled().to_string()),
        None => {}
    }
    facts
}

/// What the visibility dialog says of a SQLite file in a rollback journal.
fn commit_wait() -> &'static str {
    crate::i18n::t("agent.commit_wait")
}

/// What it says of one in WAL mode when the dialog opened.
fn commit_wait_if_journaled() -> &'static str {
    crate::i18n::t("agent.commit_wait_if_journaled")
}

/// What the approval says of where the statement runs.
/// What the approval says of a concurrent index build.
pub(crate) fn invalid_index() -> &'static str {
    crate::i18n::t("agent.invalid_index")
}
fn locks_the_file_warning() -> &'static str {
    crate::i18n::t("agent.locks_the_file")
}
/// What the approval says of a read that runs where the database holds the
/// agent's connection to reads, and of one where nothing does.
pub(crate) fn held_to_reads() -> &'static str {
    crate::i18n::t("agent.held_to_reads")
}
pub(crate) fn not_held_to_reads() -> &'static str {
    crate::i18n::t("agent.not_held_to_reads")
}

/// What DBDelve itself says of a statement it holds for approval, ahead of the
/// statement: the access level the profile has and the one the statement needs,
/// what kind of statement it is, any expiry it schedules or invalid index it
/// can leave, whose connection it runs on, and its size. Pure, so opening the
/// dialog asks no server anything, and every sentence is DBDelve's: the
/// statement is never formatted into one, because the agent wrote it.
/// `locks_the_file` is [`Approval::locks_the_file`], and `reads_held`
/// [`ConnectionConfig::agent_reads_are_held`] of the profile: a read the gate
/// holds runs on the agent's read connection, and what holds that connection
/// to reads is the engine's.
pub(crate) fn approval_facts(
    engine: Engine,
    verdict: &AgentVerdict,
    sql: &str,
    locks_the_file: bool,
    reads_held: bool,
) -> Vec<String> {
    match verdict {
        // Only what the statement itself does not show: what it reads from,
        // what holds it, and what approving it costs.
        AgentVerdict::Run => vec![
            crate::i18n::t("agent.it_reads_data").to_string(),
            if reads_held {
                held_to_reads()
            } else {
                not_held_to_reads()
            }
            .to_string(),
            size_fact(sql),
        ],
        AgentVerdict::Approve(held, expiry) => {
            let kind = approval_kind(engine, sql, held);
            let mut facts = Vec::new();
            facts.extend(
                match kind {
                    ApprovalKind::Write => None,
                    ApprovalKind::EgressRead => {
                        Some(crate::i18n::t("agent.it_reads_a_file_a_url_or"))
                    }
                    ApprovalKind::UnlistedCall => {
                        Some(crate::i18n::t("agent.it_calls_a_function_dbdelve_does_not"))
                    }
                }
                .map(str::to_string),
            );
            if kind != ApprovalKind::Write {
                facts.push(
                    if reads_held {
                        held_to_reads()
                    } else {
                        not_held_to_reads()
                    }
                    .to_string(),
                );
            }
            facts.extend(expiry.map(|expiry| expiry.to_string()));
            if creates_index_concurrently(engine, sql) {
                facts.push(invalid_index().to_string());
            }
            if locks_the_file && kind == ApprovalKind::Write {
                facts.push(locks_the_file_warning().to_string());
            }
            facts.push(size_fact(sql));
            facts
        }
        AgentVerdict::Refuse(_) => Vec::new(),
    }
}

impl Workspace {
    /// Advisory warning when `profile` logs in as `root` or was observed to
    /// hold `SUPER` / `ALL PRIVILEGES`.
    pub(crate) fn agent_privileged_warning(&self, profile: &Profile) -> Option<&'static str> {
        (profile.config.logs_in_as_root() || self.agent.privileged_profiles.contains(&profile.id))
            .then_some(privileged_account_warning())
    }

    pub(super) fn file_target_matches(&self, id: &str, new: bool) -> bool {
        let expected = if new {
            FileTarget::Vacant
        } else {
            FileTarget::Matching
        };
        self.agent.saved_file_profiles.get(id) == Some(&expected)
    }

    /// Put up the dialog that makes a profile visible to agents. Changes no
    /// flag: only [`Workspace::confirm_agent_visibility`] does. The index is
    /// resolved to the profile's id here, once, because the dialog outlives
    /// whatever the list does meanwhile.
    pub(crate) fn open_agent_visibility(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.get(index) else {
            return;
        };
        if !profile.agent_session_available() {
            self.confirm(
                crate::i18n::t("agent.connect_to_the_ssh_file_before_sharing").into(),
                cx,
            );
            return;
        }
        self.agent.remember_files = false;
        self.agent.file_prompt = profile.config.lives_with_its_connection().then(|| {
            (
                profile.session.explorer_filter.entity_id(),
                profile.agent_visible,
                profile.file_grants.clone(),
            )
        });
        self.agent.visibility_files = profile
            .session
            .queries
            .iter()
            .filter_map(|tab| Some((tab.id, tab.data_file()?.stamp.clone())))
            .collect();
        self.agent_visibility_blocks_commits = profile.config.commit_wait_on_file();
        self.agent_visibility_prompt = Some(profile.id.clone());
        cx.notify();
    }

    /// The dialog's `Make visible`. Closes the dialog whether or not the
    /// profile it was open for is still there; the grant itself is
    /// [`Workspace::set_agent_visible`]'s, which refuses a profile that is gone.
    pub(crate) fn confirm_agent_visibility(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.agent_visibility_prompt.clone() else {
            return;
        };
        self.set_agent_visible(&id, true, cx);
        self.agent_visibility_prompt = None;
        self.refocus_front();
        cx.notify();
    }

    /// Close the dialog without granting anything. Answers whether a dialog was
    /// drawn, so `escape` is only spent on one that was: a prompt left over a
    /// profile that has since been removed draws nothing.
    pub(crate) fn cancel_agent_visibility(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.agent_visibility_prompt.take() else {
            return false;
        };
        let drawn = self.profiles.iter().any(|profile| profile.id == id);
        if drawn {
            self.refocus_front();
            cx.notify();
        }
        drawn
    }

    /// Put up the `Agent activity` dialog. Changes nothing but what is drawn.
    pub(crate) fn show_agent_activity(&mut self, cx: &mut Context<Self>) {
        self.agent_audit_open = true;
        cx.notify();
    }

    /// Close the dialog and hand the keyboard back. Answers whether it was
    /// open, so `escape` is only spent on a dialog that was drawn.
    pub(crate) fn close_agent_audit(&mut self, cx: &mut Context<Self>) -> bool {
        if !std::mem::take(&mut self.agent_audit_open) {
            return false;
        }
        self.refocus_front();
        cx.notify();
        true
    }

    /// Make a profile visible to agents or hide it. Keyed by id, never by
    /// index: ids can repeat in a hand-edited file, and the first one wins as
    /// everywhere else in `profiles.rs`.
    ///
    /// Asked for `true` this changes nothing unless
    /// [`Workspace::agent_visibility_prompt`] holds the profile's id, and takes
    /// the prompt when it grants. Asked for `false` it hides at once, because
    /// narrowing needs no confirmation.
    pub(crate) fn set_agent_visible(&mut self, id: &str, visible: bool, cx: &mut Context<Self>) {
        if !visible {
            if self.withdraw_agent_visibility(id, cx) {
                self.remember_profiles(cx);
                cx.notify();
            }
            return;
        }
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return;
        };
        if self.agent_visibility_prompt.as_deref() != Some(id) {
            return;
        }
        self.agent_visibility_prompt = None;
        if !profile.agent_session_available() {
            return;
        }
        if profile.config.lives_with_its_connection() {
            let requested = std::mem::take(&mut self.agent.visibility_files);
            let remember = self.agent.remember_files;
            let prompt = self.agent.file_prompt.take();
            let mut backup = None;
            let result = self.remember_profiles_after(
                |w, _| {
                    if w.store_unreadable || w.sole_profile(id).is_none() {
                        return Err(crate::i18n::t("agent.unable_to_save_file_access").into());
                    }
                    let matches = w.file_target_matches(id, false);
                    let p = w.profiles.iter_mut().find(|p| p.id == id).unwrap();
                    if !matches
                        || prompt
                            != Some((
                                p.session.explorer_filter.entity_id(),
                                p.agent_visible,
                                p.file_grants.clone(),
                            ))
                    {
                        return Err(crate::i18n::t(
                            "agent.file_access_changed_review_the_files_and",
                        )
                        .into());
                    }
                    backup = Some((
                        p.agent_visible,
                        p.file_grants.clone(),
                        p.session
                            .queries
                            .iter()
                            .map(|t| t.file_shared)
                            .collect::<Vec<_>>(),
                    ));
                    p.agent_visible = true;
                    for (tab_id, stamp) in requested {
                        if let Some(tab) = p.session.query_tab_mut(tab_id)
                            && let Some(file) = tab.data_file()
                            && file.stamp == stamp
                        {
                            if remember && file.path().to_str().is_some() {
                                let grant = store::FileGrant {
                                    path: file.path().to_owned(),
                                    stamp,
                                    tab: Some(tab_id),
                                };
                                p.file_grants.retain(|g| g.tab != Some(tab_id));
                                p.file_grants.push(grant);
                            } else if !tab.file_shared {
                                // A newly reconnected tab can still have an old
                                // grant pending removal on the next profile save.
                                p.file_grants.retain(|g| g.tab != Some(tab_id));
                            }
                            tab.file_shared = true;
                        }
                    }
                    Ok(())
                },
                cx,
            );
            if let Err(message) = result {
                if let Some((visible, grants, shared)) = backup
                    && let Some(p) = self.profiles.iter_mut().find(|p| p.id == id)
                {
                    p.agent_visible = visible;
                    p.file_grants = grants;
                    for (tab, was_shared) in p.session.queries.iter_mut().zip(shared) {
                        tab.file_shared = was_shared;
                    }
                }
                self.note(message, cx);
            }
            self.reject_calls_for(id, cx);
            cx.notify();
            return;
        }
        profile.agent_visible = true;
        self.agent.visibility_choices.insert(id.to_string());
        self.remember_profiles(cx);
        cx.notify();
    }

    pub(crate) fn remove_attached_file(
        &mut self,
        id: &str,
        path: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        let result = self.remember_profiles_after(
            |w, _| {
                if w.store_unreadable
                    || w.sole_profile(id).is_none()
                    || !w.file_target_matches(id, false)
                {
                    return Err(crate::i18n::t("agent.unable_to_save_file_access").into());
                }
                let p = w.profiles.iter_mut().find(|p| p.id == id).unwrap();
                p.attached_files.retain(|file| file.path() != path);
                p.file_grants.retain(|g| g.path != path);
                for tab in &mut p.session.queries {
                    if tab.data_file_hint() == Some(path) {
                        tab.file_shared = false;
                    }
                }
                Ok(())
            },
            cx,
        );
        if let Err(message) = result {
            // A failed revocation must still stop local reads, including
            // those through a second tab for the same file.
            self.withdraw_agent_visibility(id, cx);
            self.note(
                crate::i18n::tf(
                    "agent.file_access_disabled_in_this_window",
                    &[("message", &message)],
                ),
                cx,
            );
        }
        self.reject_calls_for(id, cx);
        cx.notify();
    }

    pub(super) fn expire_ssh_visibility(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(profile) = self.profiles.get(index)
            && profile.config.session_only_visibility()
            && (profile.agent_visible || self.agent_visibility_prompt.as_ref() == Some(&profile.id))
        {
            self.withdraw_agent_visibility(&profile.id.clone(), cx);
        }
    }

    /// The hide of [`Self::set_agent_visible`] without its save, for a caller
    /// that saves next: the flag goes down, the hide is this window's pending
    /// choice, so the save writes it whatever the file holds, and the
    /// profile's calls are rejected. A visibility prompt open for the profile
    /// goes with it: it was raised for what the profile was, and answering it
    /// would grant what it is now. False when no profile has the id.
    pub(crate) fn withdraw_agent_visibility(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return false;
        };
        if self.agent_visibility_prompt.as_deref() == Some(id) {
            self.agent_visibility_prompt = None;
        }
        profile.agent_visible = false;
        profile.clear_file_grants();
        self.agent.visibility_choices.insert(id.to_string());
        self.reject_calls_for(id, cx);
        true
    }

    /// Answer every call waiting on this profile `rejected`, oldest first, each
    /// once, and end its reads, running and waiting, and drop its agent
    /// connection. Calls on any other profile are left as they are, and so is
    /// an approved write already running on this one: it finishes and is
    /// audited (D-16).
    pub(crate) fn reject_calls_for(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        self.revoke_dashboard_access(Some(profile_id));
        let waiting: Vec<CallId> = self
            .agent
            .calls
            .iter()
            .chain(&self.agent.testing)
            .filter(|call| call.profile_id.as_deref() == Some(profile_id))
            .map(|call| call.id)
            .collect();
        for id in waiting {
            self.finish_call(id, Status::Rejected, NO_LONGER_AVAILABLE.to_string(), cx);
        }
        let queued: Vec<CallId> = self
            .agent
            .pending_ui_actions
            .iter()
            .filter(|action| action.profile_id == profile_id)
            .map(|action| action.id)
            .collect();
        for id in queued {
            self.finish_call(id, Status::Rejected, NO_LONGER_AVAILABLE.to_string(), cx);
        }
        self.end_lane(profile_id, Status::Rejected, NO_LONGER_AVAILABLE, cx);
    }

    /// The call the approval dialog is about: the oldest one whose profile is still
    /// in the list (or `list_connections`, which targets no single profile).
    pub(crate) fn front_approval(&self) -> Option<&PendingCall> {
        self.agent.calls.iter().find(|call| match &call.profile_id {
            None => true,
            Some(id) => self.profiles.iter().any(|profile| profile.id == *id),
        })
    }

    /// The dialog's Deny, for a call named by id: the one rejection that is
    /// the person's own decision.
    pub(crate) fn deny_call(&mut self, id: CallId, cx: &mut Context<Self>) {
        self.end_call(
            id,
            Status::Rejected,
            DENIED.to_string(),
            Some(Decision::Rejected),
            cx,
        );
    }

    /// The call the dialog in front is about.
    pub(crate) fn front_approval_id(&self) -> Option<CallId> {
        self.front_approval().map(|call| call.id)
    }

    /// Count the rows the held `UPDATE` `id` matches, with `count`, on a
    /// connection of its own held read-only as an agent's reads are, and put
    /// the answer on the call if it is still waiting.
    fn count_matched(
        &self,
        id: CallId,
        resolved: &Resolved,
        count: String,
        cx: &mut Context<Self>,
    ) -> Counting {
        let opening = agent_read::open_agent(
            cx.background_executor(),
            resolved.config.clone(),
            resolved.id.clone(),
        );
        let cancel = crate::db::CancelToken::default();
        let connection = std::sync::Arc::new(std::sync::Mutex::new(None));
        let task = cx.spawn({
            let (cancel, slot) = (cancel.clone(), connection.clone());
            async move |workspace, cx| {
                let matched = match opening.await {
                    Ok((connection, _)) if !cancel.is_asked() => {
                        if let Ok(mut held) = slot.lock() {
                            *held = Some(connection.clone());
                        }
                        let counted = spawn_blocking(cx.background_executor(), move || {
                            // A call that ended between the open and here drops
                            // the count unsent: Postgres reads no token itself.
                            let wanted = || !cancel.is_asked();
                            connection.query(
                                &count,
                                &cancel,
                                crate::db::Fetch {
                                    limit: Some(1),
                                    skip_edit_target: true,
                                    held: Some(&wanted),
                                    ..crate::db::Fetch::default()
                                },
                            )
                        })
                        .await;
                        counted
                            .ok()
                            .and_then(|result| result.rows.first()?.get(0)?.parse().ok())
                            .map_or(Matched::Unknown, Matched::Rows)
                    }
                    _ => Matched::Unknown,
                };
                _ = workspace.update(cx, |workspace, cx| {
                    let held = workspace.agent.calls.iter_mut().find(|call| call.id == id);
                    if let Some(PendingCall {
                        approval: Approval::Sql(approval),
                        ..
                    }) = held
                    {
                        approval.matched = Some(matched);
                        cx.notify();
                    }
                });
            }
        });
        Counting {
            _task: task,
            cancel,
            connection,
        }
    }

    /// The timer that ends a call nobody answered as `expired`. Dropping it
    /// with the call is what cancels it.
    pub(super) fn expiry_of(&self, id: CallId, cx: &mut Context<Self>) -> gpui::Task<()> {
        cx.spawn(async move |workspace, cx| {
            cx.background_executor().timer(EXPIRY).await;
            _ = workspace.update(cx, |workspace, cx| {
                workspace.finish_call(id, Status::Expired, expired_text(), cx)
            });
        })
    }

    /// The approval in front has just been drawn, as the dialog in front: its
    /// Approve is dead until [`ARM_DELAY`] has passed from now. Called one frame
    /// after the dialog is raised or the front call changes, so it counts from
    /// what the person can see and never from the call's arrival.
    ///
    /// The first time a call is revealed it also asks the OS to draw the
    /// person's attention to the window, once. That is a request and nothing
    /// more: it never takes focus from another application and never raises
    /// the window (PITFALLS P-09). On Wayland it does nothing, and the agent
    /// mark's waiting count is the signal.
    pub(crate) fn reveal_approval(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.front_approval_id() else {
            return;
        };
        self.agent.revealed = Some(id);
        self.agent.armed = None;
        if self.agent.attended != Some(id) {
            self.agent.attended = Some(id);
            window.request_attention();
        }
        // Replacing the old timer cancels it.
        self.agent._arming = Some(cx.spawn(async move |workspace, cx| {
            cx.background_executor().timer(ARM_DELAY).await;
            _ = workspace.update(cx, |workspace, cx| {
                // Only while the approval is what the person is looking at: a
                // dialog or the palette over it that they are reading is not
                // the approval being shown, and it is revealed again when that
                // closes.
                if workspace.front_approval_id() == Some(id)
                    && workspace.dialog_in_front.get() == Some("agent-approval")
                    && workspace.palette.is_none()
                    && !workspace.agent_popover_open
                {
                    workspace.agent.armed = Some(id);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// The dialog's Approve for a held statement. Does nothing until the call is
    /// armed. Then the call is taken out of the waiting list, and ended as
    /// `cancelled`, unrun and unrecorded as started, when its caller has already
    /// left, even if the window has not heard so. Otherwise it is checked in
    /// this order: its profile, found by id and still visible to agents
    /// (`rejected` otherwise); the statement, which must be byte for byte the
    /// source the dialog was last drawn from for this call, so a call never
    /// drawn is refused; and the gate's judgment of it now,
    /// which must come out as it did when it arrived, on the config it arrived
    /// with. A difference in the last two answers `refused_by_gate`. Only then
    /// is the `started` line written and the write started, on a connection of
    /// its own, with the very `String` the dialog was drawn from.
    pub(crate) fn approve_call(&mut self, id: CallId, cx: &mut Context<Self>) {
        self.approve_with_preview(id, true, cx);
    }

    pub(super) fn ask_for_aggregation(&mut self, id: CallId, cx: &mut Context<Self>) {
        if self.front_approval_id() == Some(id) && self.agent.armed == Some(id) {
            self.end_call(
                id,
                Status::Rejected,
                crate::i18n::t("agent.the_user_chose_sql_aggregation_the_statement").into(),
                Some(Decision::Rejected),
                cx,
            );
        }
    }

    pub(super) fn approve_with_preview(
        &mut self,
        id: CallId,
        allow_more: bool,
        cx: &mut Context<Self>,
    ) {
        if self.agent.armed != Some(id) {
            return;
        }
        // A hide saved by another window since this call arrived: the answer
        // is this call's own rejection, found below as no call at all.
        self.adopt_saved_visibility_for_read(cx);
        let Some(index) = self.agent.calls.iter().position(|call| call.id == id) else {
            return;
        };
        let was_in_front = self.front_approval().is_some_and(|front| front.id == id);
        // Dropping the call's expiry with the rest of it.
        let call = self.agent.calls.remove(index);
        let PendingCall {
            tool,
            profile_id,
            profile_name,
            reply,
            arrived,
            approval,
            ..
        } = call;
        match approval {
            Approval::Sql(approval) => {
                let engine = approval.config.engine();
                // The grant travels with just this request through the read lane.
                // Nothing is persisted on a profile, conversation or refresh.
                if let Some(rows) = approval.larger_preview
                    && let Some(tag) = self.agent.chat_reads.get_mut(&id.0)
                {
                    tag.kept_default = !allow_more;
                    if allow_more {
                        tag.limit = rows;
                    }
                }
                let profile_id = profile_id.unwrap_or_default();
                let profile_name = profile_name.unwrap_or_default();
                if approval.gone.load(std::sync::atomic::Ordering::Acquire) {
                    self.agent.record(
                        id,
                        Tool::ExecuteSql,
                        Some(profile_name),
                        None,
                        Status::Cancelled,
                        CallFacts {
                            verdict: AuditVerdict::held_by(approval.verdict),
                            sql: Some(approval.sql),
                            elapsed_ms: elapsed_ms(arrived),
                            requester_gone: true,
                            decision: Some(Decision::Approved),
                            engine: Some(engine),
                            ..CallFacts::default()
                        },
                    );
                    drop(reply);
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                let profile = self
                    .profiles
                    .iter()
                    .find(|profile| profile.id == profile_id && profile.agent_accessible());
                let held = AuditVerdict::held_by(approval.verdict.clone());
                let policy_decision = resolve_sql(&self.settings.agent_policy, &approval.verdict);
                let (status, text, error) = match profile {
                    None => (Status::Rejected, NO_LONGER_AVAILABLE.to_string(), None),
                    Some(_)
                        if !self
                            .approval_shown
                            .borrow()
                            .as_ref()
                            .is_some_and(|(shown, sql)| *shown == id && *sql == approval.sql) =>
                    {
                        (Status::RefusedByGate, CHANGED_SINCE_SHOWN.to_string(), None)
                    }
                    Some(profile)
                        if agent_gate_for(
                            &profile.config,
                            approval.server_version,
                            &approval.sql,
                            self.agent_mode(profile),
                        ) != approval.verdict
                            || profile.config != approval.config =>
                    {
                        (Status::RefusedByGate, CHANGED_SINCE_SHOWN.to_string(), None)
                    }
                    Some(_) if matches!(policy_decision, SqlPolicyDecision::RefuseByPolicy(_)) => {
                        let SqlPolicyDecision::RefuseByPolicy(row) = policy_decision else {
                            unreachable!()
                        };
                        (Status::RefusedByPolicy, sql_class_denied_text(row), None)
                    }
                    Some(_) => {
                        let started = AuditLine {
                            v: 1,
                            session: self.agent.session,
                            id: id.0,
                            at: unix_millis(),
                            phase: "started",
                            tool: Tool::ExecuteSql,
                            profile: Some(&profile_name),
                            engine: Some(engine.as_str()),
                            verdict: held
                                .as_ref()
                                .map(AuditVerdict::audit_line)
                                .or_else(|| Some(AuditVerdict::Run.audit_line())),
                            decision: Some(Decision::Approved),
                            status: None,
                            requester_gone: false,
                            shown: None,
                            elapsed_ms: elapsed_ms(arrived),
                            error: None,
                            sql: Some(&approval.sql),
                        };
                        match self.agent.persist(&started) {
                            Err(error) => (Status::Failed, NOT_RECORDED.to_string(), Some(error)),
                            Ok(()) => {
                                match held {
                                    None => self.run_agent_work(
                                        id,
                                        Resolved {
                                            id: profile_id,
                                            name: profile_name,
                                            config: approval.config,
                                        },
                                        AgentWork::Query {
                                            sql: approval.sql,
                                            approved: Some(Approved {
                                                verdict: AuditVerdict::Run,
                                                engine,
                                                server_version: approval.server_version,
                                            }),
                                        },
                                        reply,
                                        arrived,
                                        cx,
                                    ),
                                    Some(
                                        verdict @ AuditVerdict::Approve {
                                            mode: Mode::ReadOnly,
                                            ..
                                        },
                                    ) => self.run_agent_work(
                                        id,
                                        Resolved {
                                            id: profile_id,
                                            name: profile_name,
                                            config: approval.config,
                                        },
                                        AgentWork::Query {
                                            sql: approval.sql,
                                            approved: Some(Approved {
                                                verdict,
                                                engine,
                                                server_version: approval.server_version,
                                            }),
                                        },
                                        reply,
                                        arrived,
                                        cx,
                                    ),
                                    held => self.start_write(
                                        id,
                                        profile_id,
                                        profile_name,
                                        approval.config,
                                        approval.sql,
                                        held,
                                        Some(Decision::Approved),
                                        reply,
                                        arrived,
                                        approval.gone,
                                        cx,
                                    ),
                                }
                                self.finish_approval(was_in_front, cx);
                                return;
                            }
                        }
                    }
                };
                let decision = (status != Status::Failed).then_some(Decision::Approved);
                self.agent_answered(
                    id,
                    Tool::ExecuteSql,
                    Some(profile_name),
                    None,
                    &reply,
                    Reply { status, text },
                    CallFacts {
                        verdict: held,
                        sql: Some(approval.sql),
                        elapsed_ms: elapsed_ms(arrived),
                        error,
                        decision,
                        engine: Some(engine),
                        ..CallFacts::default()
                    },
                );
                self.finish_approval(was_in_front, cx);
            }
            Approval::Tool(approval) => {
                let engine = approval.config.as_ref().map(ConnectionConfig::engine);
                if approval.gone.load(std::sync::atomic::Ordering::Acquire) {
                    self.agent.record(
                        id,
                        tool,
                        profile_name,
                        None,
                        Status::Cancelled,
                        CallFacts {
                            sql: approval.args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            requester_gone: true,
                            decision: Some(Decision::Approved),
                            engine,
                            ..CallFacts::default()
                        },
                    );
                    drop(reply);
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                let expected_source = tool_approval_source(tool, &approval.args);
                if !self
                    .approval_shown
                    .borrow()
                    .as_ref()
                    .is_some_and(|(shown, src)| *shown == id && *src == expected_source)
                {
                    self.agent_answered(
                        id,
                        tool,
                        profile_name,
                        None,
                        &reply,
                        Reply {
                            status: Status::RefusedByGate,
                            text: CHANGED_SINCE_SHOWN.to_string(),
                        },
                        CallFacts {
                            sql: approval.args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            decision: Some(Decision::Approved),
                            engine,
                            ..CallFacts::default()
                        },
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                if self.settings.agent_policy.tool_level(tool) == Some(PolicyLevel::Deny) {
                    self.agent_answered(
                        id,
                        tool,
                        profile_name,
                        None,
                        &reply,
                        Reply {
                            status: Status::RefusedByPolicy,
                            text: tool_denied_text(tool),
                        },
                        CallFacts {
                            sql: approval.args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            decision: Some(Decision::Approved),
                            engine,
                            ..CallFacts::default()
                        },
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                if matches!(tool, Tool::ListConnections | Tool::GetTheme) {
                    self.adopt_saved_visibility(cx);
                    let answer = self.agent_metadata(tool, &approval.args, cx);
                    self.agent_answered(
                        id,
                        tool,
                        None,
                        None,
                        &reply,
                        answer,
                        CallFacts {
                            elapsed_ms: elapsed_ms(arrived),
                            decision: Some(Decision::Approved),
                            ..CallFacts::default()
                        },
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                if tool == Tool::OpenFiles {
                    self.open_approved_files(
                        super::open_files::FilesCall {
                            id,
                            args: approval.args,
                            reply,
                            arrived,
                            gone: approval.gone,
                        },
                        Some(Decision::Approved),
                        cx,
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                let Some(profile_id) = profile_id else {
                    self.finish_approval(was_in_front, cx);
                    return;
                };
                let profile_name = profile_name.unwrap_or_default();
                let profile = self
                    .profiles
                    .iter()
                    .find(|profile| profile.id == profile_id && profile.agent_accessible());
                let Some(profile) = profile else {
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
                            sql: approval.args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            decision: Some(Decision::Approved),
                            engine,
                            ..CallFacts::default()
                        },
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                };
                let Some(config) = approval.config else {
                    self.finish_approval(was_in_front, cx);
                    return;
                };
                if profile.config != config {
                    self.agent_answered(
                        id,
                        tool,
                        Some(profile_name),
                        None,
                        &reply,
                        Reply {
                            status: Status::RefusedByGate,
                            text: CHANGED_SINCE_SHOWN.to_string(),
                        },
                        CallFacts {
                            sql: approval.args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            decision: Some(Decision::Approved),
                            engine,
                            ..CallFacts::default()
                        },
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                if tool.is_workspace() {
                    self.run_workspace_tool(
                        id,
                        tool,
                        Some(profile_id),
                        Some(profile_name),
                        Some(config),
                        approval.args,
                        reply,
                        arrived,
                        Some(Decision::Approved),
                        approval.gone,
                        cx,
                    );
                    self.finish_approval(was_in_front, cx);
                    return;
                }
                let work = if tool == Tool::ExplainQuery {
                    let sql = approval.args.sql.unwrap_or_default();
                    match explain_statement(
                        config.engine(),
                        config.agent_reads_are_held(),
                        approval.server_version,
                        &sql,
                        approval.args.analyze.unwrap_or(false),
                        self.agent_mode(profile),
                    ) {
                        Ok(statement) => AgentWork::Explain { statement },
                        Err(declined) => {
                            self.agent_answered(
                                id,
                                Tool::ExplainQuery,
                                Some(profile_name),
                                None,
                                &reply,
                                Reply {
                                    status: declined.status,
                                    text: declined.text,
                                },
                                CallFacts {
                                    verdict: declined.verdict.and_then(AuditVerdict::held_by),
                                    sql: declined.sql,
                                    elapsed_ms: elapsed_ms(arrived),
                                    decision: Some(Decision::Approved),
                                    engine,
                                    ..CallFacts::default()
                                },
                            );
                            self.finish_approval(was_in_front, cx);
                            return;
                        }
                    }
                } else {
                    schema_tool_work(tool, approval.args)
                };
                self.run_agent_work(
                    id,
                    Resolved {
                        id: profile_id,
                        name: profile_name,
                        config,
                    },
                    work,
                    reply,
                    arrived,
                    cx,
                );
                self.finish_approval(was_in_front, cx);
            }
        }
    }

    /// What every end of an approval does after the call left the list: the
    /// arm is spent, and the keyboard goes back if the dialog that took it went.
    fn finish_approval(&mut self, was_in_front: bool, cx: &mut Context<Self>) {
        self.agent.armed = None;
        if was_in_front {
            self.refocus_front();
        }
        cx.notify();
    }

    /// Deny whichever call the dialog in front is about. Answers whether there
    /// was one, so `escape` is only spent on a dialog that was drawn.
    pub(crate) fn deny_front_approval(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.front_approval().map(|call| call.id) else {
            return false;
        };
        self.deny_call(id, cx);
        true
    }

    /// Start answering agents on the socket at `path`. Answers `Ok` when a
    /// bridge already runs.
    ///
    /// The socket's threads hand each message to a channel, and a foreground
    /// task drains it into [`Workspace::on_agent_message`]. That task only ever
    /// awaits the channel: nothing here needs a reactor, which GPUI's executor
    /// does not have.
    pub(crate) fn start_bridge_at(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.start_bridge_if(path, || true, cx)
    }

    /// [`Self::start_bridge_at`] only if `permitted` still holds once the
    /// serving lock is taken. A withdrawn permission is no failure: nothing
    /// listens, as the saved choice now says, and nothing is said.
    fn start_bridge_if(
        &mut self,
        path: PathBuf,
        permitted: impl FnOnce() -> bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.agent.bridge.is_some() {
            return Ok(());
        }
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let listener = match crate::agent::listen_if(&path, sender, permitted) {
            Ok(listener) => listener,
            Err(crate::agent::Declined::Withdrawn) => return Ok(()),
            Err(crate::agent::Declined::ServedElsewhere) => {
                return Err(crate::i18n::t(
                    "agent.another_dbdelve_window_is_already_serving_agents",
                )
                .to_string());
            }
            Err(crate::agent::Declined::Failed(text)) => return Err(text),
        };
        let pump = cx.spawn(async move |workspace, cx| {
            while let Some(message) = receiver.recv().await {
                if workspace
                    .update(cx, |workspace, cx| workspace.on_agent_message(message, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        self.agent.session = unix_millis();
        self.agent.bridge = Some(Bridge {
            _listener: listener,
            _pump: pump,
        });
        Ok(())
    }

    /// Start answering agents on this build's own socket.
    pub(crate) fn listen_for_agents(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        self.start_bridge_at(crate::agent::socket_path()?, cx)
    }

    /// [`Self::listen_for_agents`] for a launch that read `agent_access =
    /// true`: the file is read again under the serving lock, and only a
    /// `true` there binds. A kill switch saves `false` before it lets go of
    /// the lock, so a value read at launch cannot outlive it.
    pub(crate) fn listen_for_agents_at_launch(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let plugins = self.plugins.clone();
        self.start_bridge_if(
            crate::agent::socket_path()?,
            move || saved_ai_features(&plugins) && saved_agent_access(&plugins) == Some(true),
            cx,
        )
    }

    /// What `agent_access` holds in the file right now, `None` when it holds
    /// nothing or the file cannot be read, which both read as off.
    fn saved_agent_access(&self) -> Option<bool> {
        saved_agent_access(&self.plugins)
    }

    /// The `agent_access` the next save writes: this window's own choice when
    /// one of its two access actions made one, else whatever the file holds at
    /// this moment. Settings are written whole by whichever window saves, so a
    /// value remembered from launch would put back `true` over another
    /// window's kill switch, or `false` over its turn-on. The choice is read,
    /// not taken: the save clears it only once the file holds it, so a failed
    /// write leaves it for the next save.
    /// The save holds [`store::lock_profiles`] from this read to its write.
    pub(crate) fn agent_access_to_save(&self) -> Option<bool> {
        self.agent
            .access_choice
            .or_else(|| self.saved_agent_access())
    }

    /// Take on each profile's `agent_visible` as the file holds it now, except
    /// where this window made a choice no save has written yet. Profiles are
    /// written whole by whichever window saves, so a flag remembered from
    /// launch would put a hidden profile back in front of agents, with no
    /// dialog, over another window's hide, or drop another window's grant.
    /// And the window serving agents must answer with the hide made in
    /// another one. A profile hidden this way has its waiting calls rejected,
    /// as a hide here does.
    /// The save holds [`store::lock_profiles`] from this read to its write.
    ///
    /// Returns whether access was found turned off in another window, which
    /// stopped this one serving. Every read checks, the save's included: a
    /// read records the file's stamp, and the next one skips a file it has seen.
    pub(crate) fn adopt_saved_visibility(&mut self, cx: &mut Context<Self>) -> bool {
        let choices = self.read_saved_choices().unwrap_or_default();
        self.apply_visibility_changes(choices.hidden, cx)
    }

    pub(super) fn apply_visibility_changes(
        &mut self,
        hidden: Vec<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        for id in hidden {
            self.reject_calls_for(&id, cx);
        }
        // Turned off in another window: this one stops serving as if its own
        // switch were used, without writing what the file already says.
        let turned_off = (!self.settings.ai_features && self.chat.is_some())
            || (self.agent.bridge.is_some()
                && self.agent.access_choice.is_none()
                && (!self.settings.ai_features || self.saved_agent_access() == Some(false)));
        if turned_off {
            self.stop_serving(cx);
        }
        turned_off
    }

    /// Take on the file's choices and return the ids it hid, whose calls
    /// the caller rejects, and the shortcuts to carry into the next write.
    pub(super) fn read_saved_choices(&mut self) -> Result<SavedChoices, String> {
        // Sampled before the read, so a save landing during it reads as a
        // change, and kept only once the read has worked: a file that could
        // not be read is read again on the next call.
        let stamp = store::profiles_stamp();
        let saved = store::peek_profiles(&self.plugins)
            .ok_or_else(|| "Could not read profiles.toml before saving.".to_string())?;
        self.agent.visibility_stamp = stamp;
        let settings = saved.settings.as_ref();
        self.settings.ai_features = self.agent.ai_features_choice.unwrap_or_else(|| {
            settings
                .and_then(|settings| settings.ai_features)
                .unwrap_or(false)
        });
        let open_tabs = self.settings.agent_policy.get(PolicyRow::OpenTabs);
        self.settings.agent_policy = crate::agent::policy::AgentPolicy::from_stored(
            settings.and_then(|settings| settings.agent_policy.as_ref()),
        );
        for (row, level) in &self.agent.policy_choices {
            self.settings.agent_policy.set(*row, *level);
        }
        if self.settings.agent_policy.get(PolicyRow::OpenTabs) != open_tabs {
            self.agent.file_dashboards.clear();
        }
        if !self.live_policy_allows_editing() {
            self.revoke_dashboard_permissions();
        }
        self.settings.csv_export = self.csv_export_choice.clone().unwrap_or_else(|| {
            super::read_csv_export(settings.and_then(|settings| settings.csv_export.as_ref())).0
        });
        self.agent.saved_modes = saved
            .profiles
            .iter()
            .map(|stored| (stored.id.clone(), profiles::stored_mode(stored)))
            .collect();
        let mut by_id = HashMap::with_capacity(saved.profiles.len());
        for entry in &saved.profiles {
            by_id
                .entry(entry.id.as_str())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(entry));
        }
        for unavailable in &saved.unavailable {
            by_id.insert(unavailable.id.as_str(), None);
        }
        self.agent.saved_file_profiles.clear();
        let mut hidden = Vec::new();
        let mut removed_board_owners = HashSet::new();
        let mut ambiguous_board_owner = false;
        for profile in &mut self.profiles {
            // Opening Files leaves the old dashboard on its own connection.
            // A later tab or quit save must not write its deleted owner back.
            // An intentional connection edit can change the target before it
            // closes the old boards, so only check the ID here.
            let sole = by_id.get(profile.id.as_str()).copied().flatten();
            if profile.board_owner_removed
                || (sole.is_none()
                    && profile
                        .session
                        .objects
                        .iter()
                        .any(|tab| matches!(tab.body, ObjectBody::Board(_))))
            {
                if by_id.contains_key(profile.id.as_str()) {
                    // A connection recreated under this ID is another owner.
                    ambiguous_board_owner = true;
                } else {
                    profile.board_owner_removed = true;
                    removed_board_owners.insert(profile.id.clone());
                }
            }
            if self.agent.visibility_choices.contains(&profile.id) {
                continue;
            }
            // Only an id the file holds once: a repeated one cannot say which
            // entry granted what, so neither is taken on. A profile the file
            // no longer holds was removed in another window: it stays in this
            // one's list, but nothing granted it any more. A grant is for the
            // target it was given on, so one saved for a target this window's
            // copy does not reach is not taken on either.
            let matching = sole.filter(|stored| {
                profiles::stored_target(stored, &self.plugins)
                    .is_some_and(|target| !profile.config.retargets(&target))
            });
            if profile.config.lives_with_its_connection() {
                if matching.is_some() {
                    self.agent
                        .saved_file_profiles
                        .insert(profile.id.clone(), FileTarget::Matching);
                } else if !by_id.contains_key(profile.id.as_str()) {
                    self.agent
                        .saved_file_profiles
                        .insert(profile.id.clone(), FileTarget::Vacant);
                }
            }
            let visible = matching.is_some_and(|stored| {
                if profile.config.session_only_visibility() {
                    profile.agent_accessible()
                } else {
                    stored.agent_visible
                }
            });
            if profile.agent_visible && !visible {
                profile.clear_file_grants();
                hidden.push(profile.id.clone());
            } else if visible && profile.config.lives_with_its_connection() {
                let saved = &sole.unwrap().file_grants;
                // Another window can revoke a file while leaving this profile
                // visible. Adopt narrowing immediately. A new grant still
                // requires local verification before it can become live.
                if profile.file_grants != *saved {
                    for revoked in profile.file_grants.iter().filter(|g| !saved.contains(g)) {
                        if let Some(tab) = revoked.tab {
                            if let Some(tab) = profile.session.query_tab_mut(tab) {
                                tab.file_shared = false;
                            }
                        } else {
                            profile.attached_files.retain(|f| f.stamp != revoked.stamp);
                        }
                    }
                    hidden.push(profile.id.clone());
                    profile.file_grants.clone_from(saved);
                }
            }
            profile.agent_visible = visible;
        }
        Ok(SavedChoices {
            hidden,
            removed_board_owners,
            ambiguous_board_owner,
            keybindings: saved
                .settings
                .and_then(|s| s.custom_keybindings)
                .unwrap_or_default(),
        })
    }

    /// [`Workspace::adopt_saved_visibility`] for a call that runs a statement
    /// or reads a catalog, which can come many at once: the file is read and
    /// parsed again only when its modified time or length moved, so a hide
    /// saved by another window is never missed and an unchanged file costs one
    /// `stat` on the window's thread.
    ///
    /// ponytail: a save that keeps the length within the file system's time
    /// resolution reads as unchanged; that resolution is nanoseconds on APFS
    /// and ext4 and 100 ns on NTFS, and a visibility flip changes the length.
    ///
    /// Returns whether access was found turned off in another window, which
    /// stopped this one serving.
    pub(super) fn adopt_saved_visibility_for_read(&mut self, cx: &mut Context<Self>) -> bool {
        let stamp = store::profiles_stamp();
        if stamp.is_some() && stamp == self.agent.visibility_stamp {
            return false;
        }
        self.adopt_saved_visibility(cx)
    }

    // Write refusals also apply to profiles configured for writes. Keep the
    // configured mode for the SQL gate's stricter checks on unlisted calls.
    pub(super) fn agent_access_mode(&self, profile: &Profile) -> Mode {
        if profile.config.agent_write_refusal().is_some() {
            Mode::ReadOnly
        } else {
            self.agent_mode(profile)
        }
    }

    /// File grants are always read-only. Otherwise take the lower of the
    /// window's mode and the one the file held at the last read.
    pub(crate) fn agent_mode(&self, profile: &Profile) -> Mode {
        if profile.config.lives_with_its_connection() {
            return Mode::ReadOnly;
        }
        let mode = profile.effective_mode();
        self.agent
            .saved_modes
            .get(&profile.id)
            .map_or(mode, |saved| mode.min(*saved))
    }

    /// Open the socket and, only once that has worked, save that access is on.
    /// A refusal is shown as it is and changes nothing saved, so a window that
    /// found another one serving can be asked again later.
    pub(crate) fn turn_on_agent_access(&mut self, cx: &mut Context<Self>) {
        if self.agent.bridge.is_some() {
            if !self.settings.ai_features {
                self.settings.ai_features = true;
                self.agent.ai_features_choice = Some(true);
                self.remember_profiles(cx);
                cx.notify();
            }
            return;
        }
        match self.listen_for_agents(cx) {
            Ok(()) => {
                self.settings.ai_features = true;
                self.agent.ai_features_choice = Some(true);
                self.agent.access_choice = Some(true);
                self.remember_profiles(cx);
                cx.notify();
            }
            Err(text) => self.note(text, cx),
        }
    }

    /// Turn the AI Features master switch on or off. Turning it off stops the
    /// MCP server exactly like the kill switch and closes the popover.
    pub(crate) fn set_ai_features(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.settings.ai_features == on {
            return;
        }
        self.settings.ai_features = on;
        self.agent.ai_features_choice = Some(on);
        if on {
            self.remember_profiles(cx);
            cx.notify();
            return;
        }
        self.agent_popover_open = false;
        self.agent_writes_auto_prompt = false;
        let had_access = self.agent.bridge.is_some() || self.saved_agent_access() == Some(true);
        self.disconnect_agents(cx);
        if !had_access {
            self.remember_profiles(cx);
            cx.notify();
        }
    }

    /// Change one row of the AI Features policy. Setting `execute_sql` writes
    /// to Auto opens a confirmation dialog first; every other valid change
    /// applies and saves at once.
    pub(crate) fn set_agent_policy(
        &mut self,
        row: PolicyRow,
        level: PolicyLevel,
        cx: &mut Context<Self>,
    ) {
        if !row.allows(level) || self.settings.agent_policy.get(row) == level {
            return;
        }
        if row == PolicyRow::ExecuteSqlWrites && level == PolicyLevel::Auto {
            self.agent_popover_open = false;
            self.agent_writes_auto_prompt = true;
            cx.notify();
            return;
        }
        self.choose_agent_policy(row, level);
        if row == PolicyRow::OpenTabs {
            // Set to Ask, it asks, whatever was approved with files before.
            self.agent.file_dashboards.clear();
        }
        if !self.live_policy_allows_editing() {
            self.revoke_dashboard_permissions();
        }
        self.remember_profiles(cx);
        cx.notify();
    }

    /// Confirm setting `execute_sql` writes to Auto from its dialog.
    pub(crate) fn confirm_agent_writes_auto(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.agent_writes_auto_prompt) {
            return;
        }
        self.choose_agent_policy(PolicyRow::ExecuteSqlWrites, PolicyLevel::Auto);
        self.remember_profiles(cx);
        self.refocus_front();
        cx.notify();
    }

    fn choose_agent_policy(&mut self, row: PolicyRow, level: PolicyLevel) {
        self.settings.agent_policy.set(row, level);
        self.agent
            .policy_choices
            .retain(|(chosen, _)| *chosen != row);
        self.agent.policy_choices.push((row, level));
    }

    /// Close the Writes-Auto confirmation dialog without changing the policy.
    pub(crate) fn cancel_agent_writes_auto(&mut self, cx: &mut Context<Self>) -> bool {
        if !std::mem::take(&mut self.agent_writes_auto_prompt) {
            return false;
        }
        self.refocus_front();
        cx.notify();
        true
    }

    pub(crate) fn toggle_agent_popover(&mut self, cx: &mut Context<Self>) {
        if self.agent_popover_open {
            self.close_agent_popover(cx);
        } else if self.agent_mark_state().is_some() {
            self.agent_popover_open = true;
            cx.notify();
        }
    }

    pub(crate) fn close_agent_popover(&mut self, cx: &mut Context<Self>) -> bool {
        if !std::mem::take(&mut self.agent_popover_open) {
            return false;
        }
        self.refocus_front();
        cx.notify();
        true
    }

    pub(crate) fn open_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_popover_open = false;
        self.set_settings_tab(crate::settings_panel::SettingsTab::AiFeatures, window, cx);
        self.show_settings(window, cx);
    }

    /// The registration command or config snippet for the selected agent client.
    pub(crate) fn agent_registration_command(&self) -> Option<String> {
        let executable = std::env::current_exe().ok()?;
        let appimage = crate::agent::shim::appimage_path();
        let variant = std::env::var("DBDELVE_VARIANT").ok();
        crate::agent::shim::registration_snippet(
            self.agent_client,
            &executable,
            appimage.as_deref(),
            variant.as_deref(),
        )
    }

    pub(crate) fn set_agent_client(
        &mut self,
        client: crate::agent::shim::AgentClient,
        cx: &mut Context<Self>,
    ) {
        if self.agent_client != client {
            self.agent_client = client;
            cx.notify();
        }
    }

    /// Copy the selected agent client's registration snippet to the clipboard.
    pub(crate) fn copy_agent_registration(&mut self, cx: &mut Context<Self>) {
        match self.agent_registration_command() {
            Some(line) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(line));
                let label = match self.agent_client {
                    crate::agent::shim::AgentClient::AntigravityApp => {
                        crate::i18n::t("agent.copied_mcp_config")
                    }
                    _ => crate::i18n::t("agent.copied_mcp_command"),
                };
                self.note(label.to_string(), cx);
            }
            None => self.note(
                crate::i18n::t("agent.could_not_build_the_registration_command_for").to_string(),
                cx,
            ),
        }
    }

    /// Stop listening and forget who was attached. Dropping the bridge stops
    /// the listener, removes the socket file and shuts every presence
    /// connection; it leaves the saved choice alone, so quitting keeps it.
    ///
    // ponytail: quitting while an approved write runs does not wait for it and
    // asks nothing, so the write may be cut off with the process. Its `started`
    // line is already in the audit file with no `outcome` line, which is the
    // trace an interrupted call leaves. The upgrade is a confirmation on quit,
    // which the owner declined (D-31).
    pub(crate) fn drop_bridge(&mut self) {
        self.end_chat();
        self.revoke_dashboard_access(None);
        self.agent.chat_calls.clear();
        self.agent.chat_reads.clear();
        self.agent.pending_chat.clear();
        self.agent.bridge = None;
        self.agent.presence.clear();
    }

    /// The kill switch: nothing an agent started stays open, and nothing
    /// listens until the user turns access on again. In order:
    ///
    /// 1. Every pending call and every read, running or waiting, is answered
    ///    `rejected` and every agent connection is dropped. An approved write
    ///    already running is not among them: it finishes and is audited, as
    ///    nothing but its own result ends it (D-16). This comes first and runs
    ///    with or without a bridge, because dropping the bridge never closes a
    ///    call's connection: each call's writer thread sends its frame and then
    ///    closes its own socket, so a waiting client reads a whole answer and
    ///    not a bare end of file.
    /// 2. `agent_access = false` is saved when this window was serving or when
    ///    the file says `true`. It is the user's own action, so no later launch
    ///    of the variant listens, even if this window never did. With neither,
    ///    nothing is written.
    /// 3. The bridge is dropped, if there is one. After the save, so the
    ///    serving lock goes only once the file says `false`.
    /// 4. In a window that was not serving, while another window of the
    ///    variant is, the notice says that window's agents stay connected. This
    ///    window cannot reach them, because Phase 4 has no frame that tells
    ///    another window to stop; what it can do is save the choice and say
    ///    that. The notice repeats on every press, since it stays true.
    pub(crate) fn disconnect_agents(&mut self, cx: &mut Context<Self>) {
        self.end_chat();
        self.revoke_dashboard_access(None);
        self.reject_every_call(cx);
        let was_serving = self.agent.bridge.is_some();
        // Saved while the bridge still holds the serving lock: a launch that
        // takes the lock next reads `false` under it (see
        // [`Self::listen_for_agents_at_launch`]). A save that fails keeps the
        // lock, so no launch binds over a file still saying `true`; the
        // pending `false` refuses every call meanwhile (see
        // [`Self::on_agent_message`]), and pressing again retries the save.
        if was_serving || self.saved_agent_access() == Some(true) {
            self.agent.access_choice = Some(false);
            if let Err(error) = self.remember_profiles_or_fail(cx) {
                if was_serving {
                    self.note(
                        crate::i18n::tf("agent.not_turned_off", &[("error", &error)]),
                        cx,
                    );
                } else {
                    self.note(error, cx);
                }
                cx.notify();
                return;
            }
        }
        self.drop_bridge();
        if !was_serving && crate::agent::socket_is_live() {
            self.note(
                crate::i18n::t("agent.still_served_elsewhere").to_string(),
                cx,
            );
        }
        cx.notify();
    }

    /// Every waiting call and queued action answered as turned off, and every
    /// agent connection closed.
    fn reject_every_call(&mut self, cx: &mut Context<Self>) {
        let pending: Vec<CallId> = self
            .agent
            .calls
            .iter()
            .chain(&self.agent.testing)
            .map(|call| call.id)
            .collect();
        for id in pending {
            self.finish_call(id, Status::Rejected, TURNED_OFF.to_string(), cx);
        }
        let queued: Vec<CallId> = self
            .agent
            .pending_ui_actions
            .iter()
            .map(|action| action.id)
            .collect();
        for id in queued {
            self.finish_call(id, Status::Rejected, TURNED_OFF.to_string(), cx);
        }
        let lanes: Vec<String> = self.agent.lanes.keys().cloned().collect();
        for profile_id in lanes {
            self.end_lane(&profile_id, Status::Rejected, TURNED_OFF, cx);
        }
    }

    /// Stop serving because the file says access is off: what
    /// [`Self::disconnect_agents`] does, less the save.
    fn stop_serving(&mut self, cx: &mut Context<Self>) {
        self.reject_every_call(cx);
        self.drop_bridge();
        cx.notify();
    }

    /// What the titlebar's agent mark shows: nothing while AI Features is off
    /// or no bridge runs, the dim mark while one listens alone, and the lit
    /// mark, with the count of calls waiting, while an agent is attached or a
    /// call waits.
    pub(crate) fn agent_mark_state(&self) -> Option<ui::AgentMark> {
        if !self.settings.ai_features {
            return None;
        }
        self.agent.bridge.as_ref()?;
        // A read or an approved write in flight is an agent attached, though
        // nobody is asked.
        let attached = !self.agent.presence.is_empty()
            || !self.agent.calls.is_empty()
            || !self.agent.writes.is_empty()
            || self.agent.lanes.values().any(|lane| lane.running.is_some());
        Some(if attached {
            ui::AgentMark::Connected {
                waiting: self.agent.calls.len(),
            }
        } else {
            ui::AgentMark::Listening
        })
    }

    fn agent_metadata(&self, tool: Tool, args: &CallArgs, cx: &App) -> Reply {
        if tool == Tool::ListConnections {
            return Reply {
                status: Status::Executed,
                text: self.connections_json(args),
            };
        }
        if !self.dashboard_session_matches(args) {
            return Reply {
                status: Status::RefusedByGate,
                text: "This tool requires an active DBDelve agent session.".into(),
            };
        }
        let t = crate::theme::theme(cx);
        Reply {
            status: Status::Executed,
            text: serde_json::json!({
                "active":t.name, "appearance":t.appearance.name(), "glass":t.is_glass,
                "follow_system":self.settings.match_system_appearance,
                "light":self.settings.light_theme, "dark":self.settings.dark_theme,
                "tones":["accent","positive","warning","danger"]
            })
            .to_string(),
        }
    }

    fn track_chat_call(&mut self, id: CallId, args: &CallArgs) {
        if args.chat_session.is_some() {
            self.agent.chat_calls.insert(id.0);
        }
    }

    /// A stopped or completed turn can no longer authorize a queued request.
    /// Withdraw the waiting calls first, since cancelling a running read
    /// advances its queue. Writes already sent keep their normal audit path.
    pub(super) fn end_chat_turn(&mut self, cx: &mut Context<Self>) {
        let mut calls: Vec<_> = self.agent.chat_calls.drain().map(CallId).collect();
        calls.sort_unstable_by_key(|id| {
            self.agent
                .lanes
                .values()
                .any(|lane| lane.running.as_ref().is_some_and(|read| read.id == *id))
        });
        for id in calls {
            self.finish_call(id, Status::Rejected, "This chat turn has ended.".into(), cx);
        }
    }

    /// What an agent asked for. Opens no connection and starts no database
    /// work: the answer is read from the profile list as it stands.
    pub(crate) fn on_agent_message(&mut self, message: Inbound, cx: &mut Context<Self>) {
        let arrived = Instant::now();
        // A call is judged under what the file says now: the policy saved in
        // another window, and its switch. One that finds access turned off
        // there is answered so, not run or held on a bridge that is gone.
        let turned_off_elsewhere =
            matches!(message, Inbound::Call { .. }) && self.adopt_saved_visibility_for_read(cx);
        // The kill switch was used and its save has not landed, or access was
        // turned off in another window: the socket is kept only so the lock
        // is, and nothing it hears is taken on.
        if (self.agent.access_choice == Some(false) || turned_off_elsewhere)
            && let Inbound::Call {
                id, tool, reply, ..
            } = &message
        {
            self.agent_answered(
                *id,
                *tool,
                None,
                None,
                reply,
                Reply {
                    status: Status::Rejected,
                    text: TURNED_OFF.to_string(),
                },
                CallFacts {
                    elapsed_ms: elapsed_ms(arrived),
                    ..CallFacts::default()
                },
            );
            return;
        }
        if let Inbound::Call {
            id,
            tool,
            connection,
            args,
            reply,
            ..
        } = &message
        {
            // Check the requested name before any tool can enqueue work or
            // reveal whether a connection outside this chat exists.
            let expired =
                (args.chat_session.is_some() || tool.is_dashboard() || args.preview == Some(true))
                    && !self.dashboard_session_matches(args);
            let outside = args.chat_session.is_some()
                && connection.as_deref().is_some_and(|name| {
                    !self
                        .agent_profile(name)
                        .is_ok_and(|p| self.in_chat_scope(args, &p.id))
                });
            if expired || outside {
                self.agent_answered(
                    *id,
                    *tool,
                    None,
                    None,
                    reply,
                    Reply {
                        status: Status::RefusedByGate,
                        text: if expired {
                            "This tool requires an active DBDelve agent session.".into()
                        } else {
                            AgentLookup::NotAvailable.to_string()
                        },
                    },
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        ..CallFacts::default()
                    },
                );
                return;
            }
            self.track_chat_call(*id, args);
        }
        match message {
            Inbound::PresenceOpened { conn } => {
                self.agent.presence.push(conn);
                cx.notify();
            }
            Inbound::PresenceClosed { conn } => {
                self.agent.presence.retain(|open| *open != conn);
                cx.notify();
            }
            Inbound::Call {
                tool: tool @ (Tool::ListConnections | Tool::GetTheme),
                args,
                id,
                reply,
                gone,
                ..
            } => {
                match self.settings.agent_policy.get(PolicyRow::Schema) {
                    PolicyLevel::Deny => {
                        self.agent_answered(
                            id,
                            tool,
                            None,
                            None,
                            &reply,
                            Reply {
                                status: Status::RefusedByPolicy,
                                text: tool_denied_text(tool),
                            },
                            CallFacts {
                                elapsed_ms: elapsed_ms(arrived),
                                ..CallFacts::default()
                            },
                        );
                        return;
                    }
                    PolicyLevel::Ask => {
                        let expiry = self.expiry_of(id, cx);
                        self.agent.calls.push(PendingCall {
                            id,
                            tool,
                            profile_id: None,
                            profile_name: None,
                            reply,
                            arrived,
                            approval: Approval::Tool(ToolApproval {
                                args,
                                config: None,
                                server_version: None,
                                gone,
                            }),
                            _expiry: expiry,
                        });
                        cx.notify();
                        return;
                    }
                    PolicyLevel::Auto => {}
                }
                self.adopt_saved_visibility(cx);
                let answer = self.agent_metadata(tool, &args, cx);
                self.agent_answered(
                    id,
                    tool,
                    None,
                    None,
                    &reply,
                    answer,
                    CallFacts {
                        elapsed_ms: elapsed_ms(arrived),
                        ..CallFacts::default()
                    },
                );
            }
            Inbound::Call {
                tool: Tool::ExecuteSql,
                id,
                connection,
                args,
                reply,
                gone,
            } => {
                let found = match connection.as_deref() {
                    Some(name) => self
                        .agent_profile(name)
                        .map(|profile| (Resolved::of(profile), self.agent_mode(profile))),
                    None => Err(AgentLookup::NotAvailable),
                };
                let (resolved, mode) = match found {
                    Ok(found) => found,
                    Err(lookup) => {
                        self.agent_answered(
                            id,
                            Tool::ExecuteSql,
                            None,
                            connection.as_deref(),
                            &reply,
                            Reply {
                                status: Status::RefusedByGate,
                                text: lookup.to_string(),
                            },
                            CallFacts {
                                elapsed_ms: elapsed_ms(arrived),
                                ..CallFacts::default()
                            },
                        );
                        return;
                    }
                };
                // The schema requires a statement, so only an injected call
                // has none; it is the empty statement.
                let standalone = args.mcp_session.is_some() && args.preview == Some(true);
                let capture = standalone || self.chat_session_matches(&args);
                let reason = args.reason.filter(|reason| !reason.trim().is_empty());
                let client = args.client.map(|client| {
                    client
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(40)
                        .collect::<String>()
                });
                let sql = args.sql.unwrap_or_default();
                let engine = resolved.config.engine();
                let server_version = self.known_server_version(&resolved.id, &resolved.config);
                let verdict = agent_gate_for(&resolved.config, server_version, &sql, mode);
                // Only ordinary reads may supply local chat data. Policy still
                // decides whether they run automatically, wait or are denied.
                if capture
                    && let Some(session) = args.chat_session.or(args.mcp_session)
                    && let Some(mut tag) = self.chat_read_tag(
                        session,
                        standalone,
                        &resolved.id,
                        snapshot_refusal(engine, &sql, &verdict),
                        args.preview == Some(true),
                    )
                {
                    if let Some(rows) = args.preview_rows {
                        tag.limit = rows.min(board_data::LIMIT);
                    }
                    self.agent.chat_reads.insert(id.0, tag);
                }
                let mut decision = resolve_sql(&self.settings.agent_policy, &verdict);
                let larger_preview = args.preview_rows.filter(|&n| n > board_data::LIMIT);
                if args.preview_rows.is_some()
                    && !matches!(
                        decision,
                        SqlPolicyDecision::RefuseByGate(_) | SqlPolicyDecision::RefuseByPolicy(_)
                    )
                {
                    // A size request must never turn into a write or a read on a
                    // transport that cannot enforce the local byte budget.
                    let eligible = self.agent.chat_reads.get(&id.0).is_some_and(|tag| {
                        tag.preview && self.chat_read_issue(tag, &resolved.id).is_none()
                    }) && resolved.config.supports_dashboard_preview()
                        && crate::sql::stoppable(engine, &sql)
                        && crate::sql::agent_snapshot_read(&resolved.config, &sql).is_ok();
                    if !eligible {
                        self.agent_answered(id, Tool::ExecuteSql, Some(resolved.name), None, &reply,
                            Reply { status: Status::RefusedByGate, text: "Only eligible local dashboard reads support preview_rows. Aggregate in SQL and use the default preview.".into() },
                            CallFacts { elapsed_ms: elapsed_ms(arrived), engine: Some(engine), sql: Some(sql), ..CallFacts::default() });
                        return;
                    }
                    if larger_preview.is_some() && decision == SqlPolicyDecision::RunRead {
                        decision = SqlPolicyDecision::Ask {
                            row: PolicyRow::ExecuteSqlReads,
                            is_write: false,
                        };
                    }
                }
                let (status, refused, audited) = match decision {
                    SqlPolicyDecision::RunRead => {
                        self.run_agent_sql(id, resolved, sql, reply, arrived, cx);
                        return;
                    }
                    SqlPolicyDecision::RefuseByGate(reason) => (
                        Status::RefusedByGate,
                        reason.to_string(),
                        AuditVerdict::held_by(verdict),
                    ),
                    SqlPolicyDecision::RefuseByPolicy(row) => (
                        Status::RefusedByPolicy,
                        sql_class_denied_text(row),
                        AuditVerdict::held_by(verdict),
                    ),
                    SqlPolicyDecision::Ask { is_write, .. } => {
                        let refusal = self
                            .sole_profile(&resolved.id)
                            .and_then(Profile::checked_agent_refusal)
                            .or_else(|| resolved.config.agent_write_refusal().filter(|_| is_write));
                        match refusal {
                            Some(refusal) => (
                                Status::RefusedByGate,
                                refusal.to_string(),
                                Some(AuditVerdict::Refuse(refusal.to_string())),
                            ),
                            None => {
                                let expiry = self.expiry_of(id, cx);
                                // The count is a read the agent did not send, so it
                                // runs only where the user lets reads run unasked,
                                // and never on a file whose readers hold up its
                                // writers: there it would make the approved write
                                // wait for it.
                                let counting = (self
                                    .settings
                                    .agent_policy
                                    .get(PolicyRow::ExecuteSqlReads)
                                    == PolicyLevel::Auto
                                    && !resolved.config.agent_read_can_block_commits())
                                .then(|| crate::sql::matched_rows_sql(engine, server_version, &sql))
                                .flatten()
                                .map(|count| self.count_matched(id, &resolved, count, cx));
                                self.agent.calls.push(PendingCall {
                                    id,
                                    tool: Tool::ExecuteSql,
                                    profile_id: Some(resolved.id),
                                    profile_name: Some(resolved.name),
                                    reply,
                                    arrived,
                                    approval: Approval::Sql(SqlApproval {
                                        sql,
                                        larger_preview,
                                        verdict,
                                        locks_the_file: resolved
                                            .config
                                            .agent_read_can_block_commits(),
                                        config: resolved.config,
                                        server_version,
                                        gone,
                                        matched: counting.as_ref().map(|_| Matched::Counting),
                                        reason: reason.clone(),
                                        client: client.clone(),
                                        _counting: counting,
                                    }),
                                    _expiry: expiry,
                                });
                                cx.notify();
                                return;
                            }
                        }
                    }
                    SqlPolicyDecision::RunWrite => {
                        let refusal = resolved.config.agent_write_refusal();
                        if let Some(refusal) = refusal {
                            (
                                Status::RefusedByGate,
                                refusal.to_string(),
                                Some(AuditVerdict::Refuse(refusal.to_string())),
                            )
                        } else {
                            // Re-check against the profile's current mode and
                            // config, matching the check an approved write gets.
                            let held = AuditVerdict::held_by(verdict.clone());
                            let current_ok = self
                                .profiles
                                .iter()
                                .find(|profile| {
                                    profile.id == resolved.id && profile.agent_accessible()
                                })
                                .is_some_and(|profile| {
                                    profile.config == resolved.config
                                        && agent_gate_for(
                                            &profile.config,
                                            server_version,
                                            &sql,
                                            self.agent_mode(profile),
                                        ) == verdict
                                });
                            if !current_ok {
                                (Status::RefusedByGate, CHANGED_SINCE_SHOWN.to_string(), held)
                            } else {
                                let started = AuditLine {
                                    v: 1,
                                    session: self.agent.session,
                                    id: id.0,
                                    at: unix_millis(),
                                    phase: "started",
                                    tool: Tool::ExecuteSql,
                                    profile: Some(&resolved.name),
                                    engine: Some(engine.as_str()),
                                    verdict: held.as_ref().map(AuditVerdict::audit_line),
                                    decision: None,
                                    status: None,
                                    requester_gone: false,
                                    shown: None,
                                    elapsed_ms: elapsed_ms(arrived),
                                    error: None,
                                    sql: Some(&sql),
                                };
                                match self.agent.persist(&started) {
                                    Err(error) => {
                                        self.agent_answered(
                                            id,
                                            Tool::ExecuteSql,
                                            Some(resolved.name),
                                            None,
                                            &reply,
                                            Reply {
                                                status: Status::Failed,
                                                text: NOT_RECORDED.to_string(),
                                            },
                                            CallFacts {
                                                verdict: held,
                                                sql: Some(sql),
                                                elapsed_ms: elapsed_ms(arrived),
                                                error: Some(error),
                                                engine: Some(engine),
                                                ..CallFacts::default()
                                            },
                                        );
                                        return;
                                    }
                                    Ok(()) => {
                                        self.start_write(
                                            id,
                                            resolved.id,
                                            resolved.name,
                                            resolved.config,
                                            sql,
                                            held,
                                            None,
                                            reply,
                                            arrived,
                                            gone,
                                            cx,
                                        );
                                        return;
                                    }
                                }
                            }
                        }
                    }
                };
                self.agent_answered(
                    id,
                    Tool::ExecuteSql,
                    Some(resolved.name),
                    None,
                    &reply,
                    Reply {
                        status,
                        text: refused,
                    },
                    CallFacts {
                        verdict: audited,
                        sql: Some(sql),
                        elapsed_ms: elapsed_ms(arrived),
                        engine: Some(engine),
                        ..CallFacts::default()
                    },
                );
            }
            Inbound::Call {
                tool: Tool::OpenFiles,
                id,
                args,
                reply,
                gone,
                ..
            } => self.request_files(
                super::open_files::FilesCall {
                    id,
                    args,
                    reply,
                    arrived,
                    gone,
                },
                cx,
            ),
            Inbound::Call {
                tool: Tool::ExplainQuery,
                id,
                connection,
                args,
                reply,
                gone,
            } => {
                let policy = self.settings.agent_policy.get(PolicyRow::Schema);
                if policy == PolicyLevel::Deny {
                    self.agent_answered(
                        id,
                        Tool::ExplainQuery,
                        None,
                        connection.as_deref(),
                        &reply,
                        Reply {
                            status: Status::RefusedByPolicy,
                            text: tool_denied_text(Tool::ExplainQuery),
                        },
                        CallFacts {
                            sql: args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            ..CallFacts::default()
                        },
                    );
                    return;
                }
                let found = match connection.as_deref() {
                    Some(name) => self
                        .agent_profile(name)
                        .map(|profile| (Resolved::of(profile), self.agent_mode(profile))),
                    None => Err(AgentLookup::NotAvailable),
                };
                let (resolved, mode) = match found {
                    Ok(found) => found,
                    Err(lookup) => {
                        self.agent_answered(
                            id,
                            Tool::ExplainQuery,
                            None,
                            connection.as_deref(),
                            &reply,
                            Reply {
                                status: Status::RefusedByGate,
                                text: lookup.to_string(),
                            },
                            CallFacts {
                                elapsed_ms: elapsed_ms(arrived),
                                ..CallFacts::default()
                            },
                        );
                        return;
                    }
                };
                // The schema requires a statement, so only an injected call
                // has none; it is the empty statement.
                let sql = args.sql.clone().unwrap_or_default();
                let engine = resolved.config.engine();
                let server_version = self.known_server_version(&resolved.id, &resolved.config);
                match explain_statement(
                    engine,
                    resolved.config.agent_reads_are_held(),
                    server_version,
                    &sql,
                    args.analyze.unwrap_or(false),
                    mode,
                ) {
                    Ok(statement) => {
                        if policy == PolicyLevel::Ask {
                            let expiry = self.expiry_of(id, cx);
                            self.agent.calls.push(PendingCall {
                                id,
                                tool: Tool::ExplainQuery,
                                profile_id: Some(resolved.id),
                                profile_name: Some(resolved.name),
                                reply,
                                arrived,
                                approval: Approval::Tool(ToolApproval {
                                    args,
                                    config: Some(resolved.config),
                                    server_version,
                                    gone,
                                }),
                                _expiry: expiry,
                            });
                            cx.notify();
                        } else {
                            self.run_agent_work(
                                id,
                                resolved,
                                AgentWork::Explain { statement },
                                reply,
                                arrived,
                                cx,
                            );
                        }
                    }
                    Err(declined) => self.agent_answered(
                        id,
                        Tool::ExplainQuery,
                        Some(resolved.name),
                        None,
                        &reply,
                        Reply {
                            status: declined.status,
                            text: declined.text,
                        },
                        CallFacts {
                            verdict: declined.verdict.and_then(AuditVerdict::held_by),
                            sql: declined.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            ..CallFacts::default()
                        },
                    ),
                }
            }
            Inbound::Call {
                tool:
                    tool @ (Tool::SearchSchema
                    | Tool::ListDatabases
                    | Tool::ListSchemas
                    | Tool::ListTables
                    | Tool::DescribeTable
                    | Tool::DescribeRoutine),
                id,
                connection,
                args,
                reply,
                gone,
            } => {
                let policy = self
                    .settings
                    .agent_policy
                    .tool_level(tool)
                    .unwrap_or(PolicyLevel::Auto);
                if policy == PolicyLevel::Deny {
                    self.agent_answered(
                        id,
                        tool,
                        None,
                        connection.as_deref(),
                        &reply,
                        Reply {
                            status: Status::RefusedByPolicy,
                            text: tool_denied_text(tool),
                        },
                        CallFacts {
                            elapsed_ms: elapsed_ms(arrived),
                            ..CallFacts::default()
                        },
                    );
                    return;
                }
                let resolved = match connection.as_deref() {
                    Some(name) => self.agent_profile(name).map(Resolved::of),
                    None => Err(AgentLookup::NotAvailable),
                };
                let resolved = match resolved {
                    Ok(resolved) => resolved,
                    Err(lookup) => {
                        self.agent_answered(
                            id,
                            tool,
                            None,
                            connection.as_deref(),
                            &reply,
                            Reply {
                                status: Status::RefusedByGate,
                                text: lookup.to_string(),
                            },
                            CallFacts {
                                elapsed_ms: elapsed_ms(arrived),
                                ..CallFacts::default()
                            },
                        );
                        return;
                    }
                };
                if policy == PolicyLevel::Ask {
                    let expiry = self.expiry_of(id, cx);
                    self.agent.calls.push(PendingCall {
                        id,
                        tool,
                        profile_id: Some(resolved.id),
                        profile_name: Some(resolved.name),
                        reply,
                        arrived,
                        approval: Approval::Tool(ToolApproval {
                            args,
                            config: Some(resolved.config),
                            server_version: None,
                            gone,
                        }),
                        _expiry: expiry,
                    });
                    cx.notify();
                    return;
                }
                let work = schema_tool_work(tool, args);
                self.run_agent_work(id, resolved, work, reply, arrived, cx);
            }
            Inbound::Call {
                tool: tool @ (Tool::ListDashboards | Tool::InspectDashboard | Tool::UpdateDashboard),
                id,
                connection,
                args,
                reply,
                gone,
            } => {
                self.handle_dashboard_call(
                    dashboard_agent::Call {
                        session: self.agent.session,
                        id,
                        tool,
                        connection,
                        args,
                        reply,
                        gone,
                        arrived,
                    },
                    cx,
                );
            }
            Inbound::Call {
                tool:
                    tool @ (Tool::ListTabs
                    | Tool::ReadQueryTab
                    | Tool::OpenQueryTab
                    | Tool::OpenTable
                    | Tool::RenderDashboard),
                id,
                connection,
                args,
                reply,
                gone,
            } => {
                let policy = self
                    .settings
                    .agent_policy
                    .tool_level(tool)
                    .unwrap_or(PolicyLevel::Ask);
                if policy == PolicyLevel::Deny {
                    self.agent_answered(
                        id,
                        tool,
                        None,
                        connection.as_deref(),
                        &reply,
                        Reply {
                            status: Status::RefusedByPolicy,
                            text: tool_denied_text(tool),
                        },
                        CallFacts {
                            sql: args.sql,
                            elapsed_ms: elapsed_ms(arrived),
                            ..CallFacts::default()
                        },
                    );
                    return;
                }
                let resolved = match connection.as_deref() {
                    Some(name) => self.agent_profile(name).map(Resolved::of),
                    None => Err(AgentLookup::NotAvailable),
                };
                let resolved = match resolved {
                    Ok(resolved) => resolved,
                    Err(lookup) => {
                        self.agent_answered(
                            id,
                            tool,
                            None,
                            connection.as_deref(),
                            &reply,
                            Reply {
                                status: Status::RefusedByGate,
                                text: lookup.to_string(),
                            },
                            CallFacts {
                                sql: args.sql,
                                elapsed_ms: elapsed_ms(arrived),
                                ..CallFacts::default()
                            },
                        );
                        return;
                    }
                };
                // A restored buffer can still contain a generated path,
                // and object previews would execute on the user's instance.
                if resolved.config.lives_with_its_connection()
                    && matches!(tool, Tool::ListTabs | Tool::ReadQueryTab | Tool::OpenTable)
                {
                    let text = "Tabs and editor SQL are private here. Use list_tables and execute_sql on shared files.";
                    self.agent_answered(
                        id,
                        tool,
                        Some(resolved.name),
                        None,
                        &reply,
                        Reply {
                            status: Status::RefusedByGate,
                            text: text.into(),
                        },
                        CallFacts {
                            elapsed_ms: elapsed_ms(arrived),
                            ..Default::default()
                        },
                    );
                    return;
                }
                if tool == Tool::RenderDashboard {
                    match self.prepare_dashboard_tool(&resolved.id, &args) {
                        Ok(None) => {}
                        Ok(Some(inputs)) => {
                            let call = PendingCall {
                                id,
                                tool,
                                profile_id: Some(resolved.id),
                                profile_name: Some(resolved.name),
                                reply,
                                arrived,
                                _expiry: self.expiry_of(id, cx),
                                approval: Approval::Tool(ToolApproval {
                                    args,
                                    config: Some(resolved.config),
                                    server_version: None,
                                    gone,
                                }),
                            };
                            self.test_dashboard(call, inputs, cx);
                            return;
                        }
                        Err(text) => {
                            self.agent_answered(
                                id,
                                tool,
                                Some(resolved.name),
                                None,
                                &reply,
                                Reply {
                                    status: Status::Failed,
                                    text,
                                },
                                CallFacts {
                                    elapsed_ms: elapsed_ms(arrived),
                                    ..Default::default()
                                },
                            );
                            return;
                        }
                    }
                }
                // A script never gets here unasked: it was handed to
                // `test_dashboard` above, whose approval nothing stands in for.
                let approved_with_files =
                    tool == Tool::RenderDashboard && self.approved_with_files(&args, &resolved.id);
                if policy == PolicyLevel::Ask && !approved_with_files {
                    let expiry = self.expiry_of(id, cx);
                    self.agent.calls.push(PendingCall {
                        id,
                        tool,
                        profile_id: Some(resolved.id),
                        profile_name: Some(resolved.name),
                        reply,
                        arrived,
                        approval: Approval::Tool(ToolApproval {
                            args,
                            config: Some(resolved.config),
                            server_version: None,
                            gone,
                        }),
                        _expiry: expiry,
                    });
                    cx.notify();
                    return;
                }
                self.run_workspace_tool(
                    id,
                    tool,
                    Some(resolved.id),
                    Some(resolved.name),
                    Some(resolved.config),
                    args,
                    reply,
                    arrived,
                    approved_with_files.then_some(Decision::Approved),
                    gone,
                    cx,
                );
            }
            Inbound::Hangup { id } => {
                self.finish_call(id, Status::Cancelled, String::new(), cx);
            }
            Inbound::ChatDelivered { id } => self.finish_chat_delivery(id, true),
            Inbound::Undelivered { id } => {
                self.finish_chat_delivery(id, false);
                // Only the in-memory entry: the audit file is append-only and an
                // outcome line already written is not rewritten. A write's own
                // line says the caller was gone from the socket's flag, known
                // before it was written.
                if let Some(entry) = self.agent.log.iter_mut().find(|entry| entry.id == id) {
                    entry.requester_gone = true;
                    cx.notify();
                }
            }
        }
    }

    /// Answer a read call at once and log it: the end of a call that never
    /// waits for anyone. `resolved` is the profile's own name, `asked` what the
    /// agent called a connection that resolved to nothing.
    #[allow(
        clippy::too_many_arguments,
        reason = "the call's identity, its two names, both halves of the answer and its facts are each one thing; a struct of them would be built once per call to be taken apart at once"
    )]
    pub(super) fn agent_answered(
        &mut self,
        id: CallId,
        tool: Tool,
        resolved: Option<String>,
        asked: Option<&str>,
        reply: &SyncSender<Reply>,
        answer: Reply,
        facts: CallFacts,
    ) {
        let status = answer.status;
        // The caller may have hung up, and then nobody reads this.
        let _ = reply.send(self.with_sample_report(id, answer));
        self.agent.record(id, tool, resolved, asked, status, facts);
    }

    /// The server version the gate dates `profile_id`'s built-in list by: what
    /// an agent connection to it reported, else what the user's own
    /// connection did, either only while the profile's config is still
    /// `config`. `None` when neither has said, which the gate reads as the
    /// oldest release.
    pub(crate) fn known_server_version(
        &self,
        profile_id: &str,
        config: &ConnectionConfig,
    ) -> Option<u32> {
        if let Some((opened_from, version)) = self.agent.server_versions.get(profile_id)
            && opened_from == config
        {
            return Some(*version);
        }
        self.profiles
            .iter()
            .find(|profile| profile.id == profile_id && profile.config == *config)?
            .connection()?
            .server_version()
    }

    /// The one door every call ends through: answered, expired or hung up.
    /// It removes the call by id before it replies, so two things ending the
    /// same call at once produce one outcome and at most one reply. It looks
    /// among the calls waiting on a person first (held statements),
    /// then among the approved writes running, which a hangup is noted on and
    /// nothing else ends, and last among the reads of every lane
    /// ([`Workspace::finish_read`]), where a running read is cancelled on the
    /// server. Answers whether there was such a call.
    ///
    /// A `Cancelled` call is dropped without a reply, because its caller has
    /// gone and nobody would read one.
    pub(crate) fn finish_call(
        &mut self,
        id: CallId,
        status: Status,
        text: String,
        cx: &mut Context<Self>,
    ) -> bool {
        // A hangup is no decision of anyone's: its caller left. A rejection
        // that comes here is DBDelve's own; the person's Deny is
        // [`Self::deny_call`].
        let decision = match status {
            Status::Rejected => Some(Decision::Withdrawn),
            Status::Expired => Some(Decision::Expired),
            _ => None,
        };
        self.end_call(id, status, text, decision, cx)
    }

    /// [`Self::finish_call`], with what is recorded as decided about a held
    /// statement.
    fn end_call(
        &mut self,
        id: CallId,
        status: Status,
        text: String,
        decision: Option<Decision>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(i) = self.agent.testing.iter().position(|c| c.id == id) {
            let call = self.agent.testing.swap_remove(i);
            self.finish_test(call, Reply { status, text });
            return true;
        }
        let Some(index) = self.agent.calls.iter().position(|call| call.id == id) else {
            if let Some(pos) = self
                .agent
                .pending_ui_actions
                .iter()
                .position(|action| action.id == id)
                && let Some(action) = self.agent.pending_ui_actions.remove(pos)
            {
                if status != Status::Cancelled {
                    let _ = action
                        .reply
                        .send(self.with_sample_report(id, Reply { status, text }));
                }
                self.agent.record(
                    id,
                    action.tool,
                    Some(action.profile_name),
                    None,
                    status,
                    CallFacts {
                        sql: action.args.sql,
                        elapsed_ms: elapsed_ms(action.arrived),
                        requester_gone: status == Status::Cancelled,
                        decision: decision.or(action.decision),
                        engine: Some(action.expected_config.engine()),
                        ..CallFacts::default()
                    },
                );
                return true;
            }
            // A running write ends by its own result alone: a hangup is noted
            // for the audit and nothing else reaches it.
            // Only a write of this bridge: one that outlived an earlier one
            // may carry the same id.
            let session = self.agent.session;
            if let Some(write) = self
                .agent
                .writes
                .iter_mut()
                .find(|write| write.id == id && write.session == session)
            {
                write.requester_gone |= status == Status::Cancelled;
                return true;
            }
            return self.finish_read(id, status, text, true, Default::default(), cx);
        };
        let was_in_front = self.front_approval().is_some_and(|front| front.id == id);
        let call = self.agent.calls.remove(index);
        if status != Status::Cancelled {
            // The caller may have hung up, and then nobody reads this.
            let _ = call
                .reply
                .send(self.with_sample_report(id, Reply { status, text }));
        }
        let approval = call.approval;
        let engine = approval.engine();
        let verdict = approval.audit_verdict();
        let sql = approval.sql().map(str::to_string);
        // Past the early return above, so a hangup that arrives after the call
        // ended adds nothing: one entry per call, written here.
        self.agent.record(
            id,
            call.tool,
            call.profile_name,
            None,
            status,
            CallFacts {
                verdict,
                sql,
                elapsed_ms: elapsed_ms(call.arrived),
                // Only a hangup ends a call `Cancelled`.
                requester_gone: status == Status::Cancelled,
                decision,
                engine,
                ..CallFacts::default()
            },
        );
        if self.agent.armed == Some(id) {
            self.agent.armed = None;
        }
        if was_in_front {
            // The dialog took the keyboard when it went up and goes away with
            // the call, by whichever route the call ended.
            self.refocus_front();
        }
        cx.notify();
        true
    }

    /// The agent-visible profile called `name`.
    ///
    /// Filters to visible profiles before it compares names, so a hidden
    /// profile of the same name cannot change the answer, and names are not
    /// unique: the connection form accepts any non-empty one. The comparison is
    /// on bytes, with no case folding, trimming or normalisation, so what an
    /// agent was told is the only spelling that works. A profile this build
    /// cannot open is never in `self.profiles`, so it is never a candidate,
    /// and neither is one whose id another profile shares (see
    /// [`Self::agent_reachable_profiles`]).
    pub(crate) fn agent_profile(&self, name: &str) -> Result<&Profile, AgentLookup> {
        let mut matches = self
            .agent_reachable_profiles()
            .filter(|profile| profile.name == name);
        match (matches.next(), matches.next()) {
            (Some(profile), None) => Ok(profile),
            (Some(_), Some(_)) => Err(AgentLookup::Ambiguous),
            (None, _) => Err(AgentLookup::NotAvailable),
        }
    }

    /// The profiles an agent may reach: visible, and no other profile has
    /// their id. Calls, lanes and the approval are all found by id, and an id
    /// repeated in a hand-edited file would let a lookup land on the other
    /// entry, hidden or pointed somewhere else, so neither is offered. The ids
    /// are counted once per call, not once per profile.
    pub(crate) fn agent_reachable_profiles(&self) -> impl Iterator<Item = &Profile> {
        let mut ids: HashMap<&str, usize> = HashMap::new();
        for profile in &self.profiles {
            *ids.entry(profile.id.as_str()).or_default() += 1;
        }
        for missing in &self.unavailable {
            *ids.entry(missing.id.as_str()).or_default() += 1;
        }
        self.profiles.iter().filter(move |profile| {
            profile.agent_visible
                && profile.agent_session_available()
                && ids[profile.id.as_str()] == 1
        })
    }

    /// Keep unavailable entries discoverable without ever offering a
    /// hidden profile or guessing which of two equal names a caller meant.
    pub(super) fn agent_choices(&self) -> Vec<(&Profile, Option<&'static str>)> {
        let profiles: Vec<_> = self.agent_reachable_profiles().collect();
        let mut names = HashMap::new();
        for profile in &profiles {
            *names.entry(profile.name.as_str()).or_insert(0) += 1;
        }
        profiles
            .into_iter()
            .map(|p| {
                let reason = if names[p.name.as_str()] > 1 {
                    Some(crate::i18n::t(
                        "agent.more_than_one_shared_connection_has_this",
                    ))
                } else {
                    p.agent_refusal()
                };
                (p, reason)
            })
            .collect()
    }

    /// The profile with this id, when exactly one has it.
    pub(crate) fn sole_profile(&self, id: &str) -> Option<&Profile> {
        if self.unavailable.iter().any(|entry| entry.id == id) {
            return None;
        }
        let mut same = self.profiles.iter().filter(|profile| profile.id == id);
        match (same.next(), same.next()) {
            (Some(profile), None) => Some(profile),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::sql::agent_gate;

    use super::*;

    fn corpus() -> [&'static str; 6] {
        [
            "UPDATE t SET a = 'Approve me'",
            "SELECT my_udf('Approve me')",
            "SELECT * FROM 'Approve me.csv'",
            "CREATE INDEX CONCURRENTLY approve_me ON t (a)",
            "SET k v EX 10",
            "SELECT pg_read_file('Approve me')",
        ]
    }

    #[test]
    fn the_approval_facts_are_dbdelves_own() {
        use crate::sql::{ApprovalKind, approval_kind};

        let mut seen = 0;
        for engine in Engine::ALL {
            for mode in crate::sql::Mode::ALL {
                for sql in corpus() {
                    let verdict = agent_gate(engine, sql, mode);
                    let AgentVerdict::Approve(held, _) = &verdict else {
                        continue;
                    };
                    seen += 1;
                    let facts = approval_facts(engine, &verdict, sql, true, true);
                    let at = format!("{engine:?} {mode:?} {sql}");
                    let count = |fact: &str| facts.iter().filter(|each| *each == fact).count();
                    assert_eq!(count(&crate::ui::size_fact(sql)), 1, "{at}: {facts:?}");
                    let kinds = [
                        (
                            ApprovalKind::EgressRead,
                            "It reads a file, a URL or another server.",
                        ),
                        (
                            ApprovalKind::UnlistedCall,
                            "It calls a function DBDelve does not list.",
                        ),
                    ];
                    let kind = approval_kind(engine, sql, held);
                    for (each, sentence) in kinds {
                        assert_eq!(
                            count(sentence),
                            usize::from(each == kind),
                            "{at}: {facts:?}"
                        );
                    }
                    for fact in &facts {
                        for own in ["Approve me", "approve_me"] {
                            assert!(!fact.contains(own), "{at}: {fact}");
                        }
                        let lower = fact.to_lowercase();
                        for word in ["yet", "phase", "mcp", "try", "should", "upgrade"] {
                            assert!(!lower.contains(word), "{at}: {fact} says {word}");
                        }
                    }
                }
            }
        }
        assert!(seen > 20, "the corpus reached the approval {seen} times");
    }

    #[test]
    fn the_approval_facts_add_only_what_the_statement_carries() {
        use crate::sql::{Expiry, Mode};

        let facts = |engine, sql: &str, locks| {
            let verdict = agent_gate(engine, sql, Mode::ReadWrite);
            assert!(matches!(verdict, AgentVerdict::Approve(..)), "{sql}");
            approval_facts(engine, &verdict, sql, locks, true)
        };
        let count =
            |facts: &[String], fact: &str| facts.iter().filter(|each| *each == fact).count();

        let plain = facts(Engine::Postgres, "UPDATE t SET a = 1", false);
        assert_eq!(count(&plain, &Expiry::Key.to_string()), 0, "{plain:?}");
        assert_eq!(count(&plain, &Expiry::Field.to_string()), 0, "{plain:?}");
        assert_eq!(count(&plain, invalid_index()), 0, "{plain:?}");
        assert_eq!(count(&plain, "1 line, 18 bytes"), 1, "{plain:?}");

        let index = facts(
            Engine::Postgres,
            "CREATE INDEX CONCURRENTLY i ON t (a)",
            false,
        );
        assert_eq!(count(&index, invalid_index()), 1, "{index:?}");

        let expiring = facts(Engine::Redis, "SET k v EX 10", false);
        assert_eq!(
            count(&expiring, &Expiry::Key.to_string()),
            1,
            "{expiring:?}"
        );

        let lock = "While it runs it locks the file, and your own reads and writes on it wait.";
        let write = facts(Engine::Sqlite, "UPDATE t SET a = 1", true);
        assert_eq!(count(&write, lock), 1, "{write:?}");
        let unlocked = facts(Engine::Sqlite, "UPDATE t SET a = 1", false);
        assert_eq!(count(&unlocked, lock), 0, "{unlocked:?}");
        let read = facts(Engine::DuckDb, "SELECT * FROM 'a.csv'", true);
        assert_eq!(count(&read, lock), 0, "a read is no write: {read:?}");
    }

    #[test]
    fn an_audited_error_keeps_the_servers_words_and_never_the_value_they_name() {
        for (server, kept) in [
            (
                "duplicate key value violates unique constraint \"users_email_key\"\nKey (email)=(alice@example.com) already exists.",
                "duplicate key value violates unique constraint …",
            ),
            (
                "new row for relation \"t\" violates check constraint \"c\"\nFailing row contains (7, alice, s3cret).",
                "new row for relation …",
            ),
            // A read that casts a column: the value is the row's.
            (
                "invalid input syntax for type integer: \"s3cret\"",
                "invalid input syntax for type integer: …",
            ),
            (
                "Duplicate entry 'alice@example.com' for key 'users.email'",
                "Duplicate entry …",
            ),
            (
                "Truncated incorrect DOUBLE value: 's3cret'",
                "Truncated incorrect DOUBLE value: …",
            ),
            (
                "Violation of UNIQUE KEY constraint 'UQ_email'. The duplicate key value is (alice@example.com).",
                "Violation of UNIQUE KEY constraint …",
            ),
            (
                "E11000 duplicate key error collection: app.users index: email_1 dup key: { email: \"alice@example.com\" }",
                "E11000 duplicate key error collection: app.users index: email_1 dup key: …",
            ),
            (
                "WRONGTYPE Operation against a key holding the wrong kind of value",
                "WRONGTYPE Operation against a key holding the wrong kind of value",
            ),
            // An apostrophe is not a quote.
            (
                "Can't connect to server on 'db.internal'",
                "Can't connect to server on …",
            ),
            ("", ""),
        ] {
            assert_eq!(audited_error(server), kept, "{server}");
        }
    }

    #[test]
    fn snapshot_reasons_distinguish_unknown_functions_from_external_reads() {
        for (engine, sql, reason) in [
            (Engine::Postgres, "SELECT least(1, 2)", None),
            (Engine::Postgres, "SELECT my_udf(1)", Some("function")),
            (Engine::DuckDb, "SELECT * FROM 'a.csv'", Some("outside")),
        ] {
            let verdict = agent_gate(engine, sql, Mode::ReadWrite);
            let actual = snapshot_refusal(engine, sql, &verdict);
            assert_eq!(actual.is_some(), reason.is_some(), "{sql}");
            if let Some(reason) = reason {
                assert!(actual.unwrap().contains(reason), "{sql}: {actual:?}");
            }
        }
    }

    #[test]
    fn an_approved_read_says_whether_the_database_holds_it_to_reads() {
        for (engine, sql) in [
            (Engine::SqlServer, "SELECT dbo.my_udf(1)"),
            (Engine::Postgres, "SELECT my_udf(1)"),
            (Engine::DuckDb, "SELECT * FROM 'a.csv'"),
        ] {
            let verdict = agent_gate(engine, sql, Mode::ReadWrite);
            assert!(
                matches!(verdict, AgentVerdict::Approve(..)),
                "{engine:?} {sql}"
            );
            for held in [true, false] {
                let facts = approval_facts(engine, &verdict, sql, false, held);
                let says = |fact: &str| facts.iter().any(|each| each == fact);
                assert_eq!(says(held_to_reads()), held, "{engine:?} {held}: {facts:?}");
                assert_eq!(
                    says(not_held_to_reads()),
                    !held,
                    "{engine:?} {held}: {facts:?}"
                );
            }
        }
        let verdict = agent_gate(Engine::SqlServer, "UPDATE t SET a = 1", Mode::ReadWrite);
        let write = approval_facts(
            Engine::SqlServer,
            &verdict,
            "UPDATE t SET a = 1",
            false,
            false,
        );
        assert!(
            !write
                .iter()
                .any(|fact| fact == held_to_reads() || fact == not_held_to_reads()),
            "a write is not said to be held to reads: {write:?}"
        );
    }

    #[test]
    fn an_audit_entry_keeps_a_cut_of_a_long_error_as_it_does_of_a_long_statement() {
        // `record` appends to the audit file, so it goes to a test home and
        // never to the user's own.
        crate::store::tests::with_home(|| {
            let mut state = AgentState::default();
            let long = "e".repeat(AUDIT_SQL_CAP * 3);
            state.record(
                CallId(1),
                Tool::ExecuteSql,
                None,
                None,
                Status::Failed,
                CallFacts {
                    sql: Some(long.clone()),
                    error: Some(long),
                    ..CallFacts::default()
                },
            );
            let entry = state.log.front().expect("the call is logged");
            for kept in [entry.sql.as_deref(), entry.error.as_deref()] {
                let kept = kept.expect("kept");
                assert_eq!(kept.chars().count(), AUDIT_SQL_CAP + SQL_CLIPPED.len());
                assert!(kept.ends_with(SQL_CLIPPED));
            }
        });
    }

    #[test]
    fn an_outcome_names_the_session_its_call_was_accepted_in() {
        crate::store::tests::with_home(|| {
            let mut state = AgentState {
                session: 2,
                ..AgentState::default()
            };
            for session in [Some(1), None] {
                state.record(
                    CallId(0),
                    Tool::ExecuteSql,
                    None,
                    None,
                    Status::Executed,
                    CallFacts {
                        session,
                        ..CallFacts::default()
                    },
                );
            }
            let path = crate::store::dbdelve_directory()
                .expect("the test home has a data directory")
                .join(crate::store::AGENT_AUDIT_FILE);
            let text = std::fs::read_to_string(path).expect("the audit is readable");
            let sessions: Vec<u64> = text
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).expect("a JSON line")["session"]
                        .as_u64()
                        .expect("a session")
                })
                .collect();
            assert_eq!(sessions, [1, 2]);
        });
    }

    #[test]
    fn the_dialog_states_the_engines_hold_and_that_rows_leave_the_machine() {
        for engine in Engine::ALL {
            for mode in Mode::ALL {
                let facts =
                    visibility_facts(engine, engine.agent_reads_are_held(), mode, None, false);
                assert!(facts.iter().any(|fact| fact == engine.read_only_hold()));
                assert!(
                    facts
                        .iter()
                        .any(|fact| fact == "Rows the agent reads leave this machine.")
                );
                assert!(facts.iter().any(|fact| fact.contains(mode.label())));
                assert!(
                    !facts
                        .iter()
                        .any(|fact| fact == privileged_account_warning())
                );
                for fact in &facts {
                    for word in ["yet", "Phase", "MCP", "try", "should", "upgrade"] {
                        assert!(!fact.contains(word), "{engine:?} {mode:?}: {fact}");
                    }
                }
                let warned =
                    visibility_facts(engine, engine.agent_reads_are_held(), mode, None, true);
                assert!(
                    warned
                        .iter()
                        .any(|fact| fact == privileged_account_warning())
                );
            }
        }
    }

    #[test]
    fn the_dialog_says_whether_a_call_to_an_unlisted_function_waits() {
        use crate::sql::{AgentVerdict, agent_gate};

        const RUNS: &str = "Calls to functions DBDelve does not list run without approval.";
        const WAITS: &str = "Calls to functions DBDelve does not list wait for your approval.";
        for engine in Engine::ALL {
            for mode in Mode::ALL {
                // The sentence comes from what the gate answers, so the dialog
                // cannot state an answer the gate contradicts.
                let (stated, other) = match agent_gate(engine, "SELECT my_udf(a) FROM t", mode) {
                    AgentVerdict::Run => (Some(RUNS), WAITS),
                    AgentVerdict::Approve(..) => (Some(WAITS), RUNS),
                    AgentVerdict::Refuse(_) => (None, ""),
                };
                let facts =
                    visibility_facts(engine, engine.agent_reads_are_held(), mode, None, false);
                let count = |sentence: &str| facts.iter().filter(|fact| *fact == sentence).count();
                match stated {
                    Some(stated) => {
                        assert_eq!(count(stated), 1, "{engine:?} {mode:?}: {facts:?}");
                        assert_eq!(count(other), 0, "{engine:?} {mode:?}: {facts:?}");
                    }
                    None => {
                        assert_eq!(
                            count(RUNS) + count(WAITS),
                            0,
                            "{engine:?} {mode:?}: {facts:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_dialog_states_the_commit_wait_only_when_a_read_can_block_it() {
        for engine in Engine::ALL {
            for mode in Mode::ALL {
                let count = |facts: &[String], said: &str| {
                    facts.iter().filter(|fact| *fact == said).count()
                };
                let blocked = visibility_facts(
                    engine,
                    engine.agent_reads_are_held(),
                    mode,
                    Some(true),
                    false,
                );
                assert_eq!(
                    count(&blocked, commit_wait()),
                    1,
                    "{engine:?} {mode:?}: {blocked:?}"
                );
                // A WAL file is still told what a journal switched back brings.
                let wal = visibility_facts(
                    engine,
                    engine.agent_reads_are_held(),
                    mode,
                    Some(false),
                    false,
                );
                assert_eq!(
                    count(&wal, commit_wait()),
                    0,
                    "{engine:?} {mode:?}: {wal:?}"
                );
                assert_eq!(
                    count(&wal, commit_wait_if_journaled()),
                    1,
                    "{engine:?} {mode:?}: {wal:?}"
                );
                let free =
                    visibility_facts(engine, engine.agent_reads_are_held(), mode, None, false);
                assert_eq!(
                    count(&free, commit_wait()),
                    0,
                    "{engine:?} {mode:?}: {free:?}"
                );
                assert_eq!(count(&free, commit_wait_if_journaled()), 0);
                for fact in blocked.iter().chain(&wal).chain(&free) {
                    for word in ["yet", "Phase", "MCP", "try", "should", "upgrade"] {
                        assert!(!fact.contains(word), "{engine:?} {mode:?}: {fact}");
                    }
                }
            }
        }
    }

    #[test]
    fn switching_languages_only_translates_the_display_verdict() {
        use crate::i18n::{Language, set_language};
        let verdict = AuditVerdict::Approve {
            mode: Mode::ReadWrite,
            expiry: None,
        };
        set_language(Language::ZhCn);
        let display = verdict.line();
        let stored = verdict.audit_line();
        set_language(Language::En);
        assert!(display.contains("读写"));
        assert_eq!(stored, "Needs approval at Read-write");
        assert_eq!(stored, verdict.audit_line());
    }

    #[test]
    fn an_approval_with_an_expiry_is_audited_with_its_text() {
        use crate::sql::{Expiry, Verdict};

        let verdict = Verdict {
            mode: Mode::ReadWrite,
            destructive: Vec::new(),
        };
        assert_eq!(
            AuditVerdict::held_by(AgentVerdict::Approve(verdict.clone(), Some(Expiry::Key))),
            Some(AuditVerdict::Approve {
                mode: Mode::ReadWrite,
                expiry: Some(Expiry::Key.to_string()),
            })
        );
        assert_eq!(
            AuditVerdict::held_by(AgentVerdict::Approve(verdict, None)),
            Some(AuditVerdict::Approve {
                mode: Mode::ReadWrite,
                expiry: None,
            })
        );
        assert_eq!(AuditVerdict::held_by(AgentVerdict::Run), None);
    }

    #[test]
    fn the_approval_texts_say_the_statement_was_not_run() {
        for text in [DENIED.to_string(), expired_text()] {
            assert!(text.contains("statement"), "{text}");
            assert!(text.contains("not run"), "{text}");
            assert!(text.contains("DBDelve"), "{text}");
        }
        assert!(
            expired_text().contains(&format!("{} minutes", EXPIRY.as_secs() / 60)),
            "{}",
            expired_text()
        );
    }
}
