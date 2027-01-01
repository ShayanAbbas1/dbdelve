//! Native CLI and ACP sessions over stdio. Installed agents own sign-in and
//! tool execution. Dropping the UI receiver stops even a stalled handshake.

mod claude;
pub(super) mod codex;
mod custom;
pub(super) use custom::Custom;
pub(super) mod discovery;

use crate::agent::tools::{Tool, dashboard_payload};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
    time::timeout,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Adapter {
    label: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    missing: &'static str,
    pub(super) guide: &'static str,
    pub(super) sign_in_command: &'static str,
    sign_in: &'static str,
}

impl Default for Adapter {
    fn default() -> Self {
        Self::ALL[0]
    }
}

impl Adapter {
    // Only built-ins participate in discovery and automatic selection.
    pub(super) const ALL: [Self; 6] = [
        Self {
            label: "Codex",
            program: "codex-acp",
            guide: "https://developers.openai.com/codex/cli/",
            args: &[],
            missing: "DBDelve couldn’t find Codex. Follow the setup steps and check again.",
            sign_in_command: "codex-acp cli login",
            sign_in: "Sign in to Codex with “codex-acp cli login” in a terminal, then start a new chat.",
        },
        Self {
            label: "Claude Code",
            program: "claude-agent-acp",
            guide: "https://code.claude.com/docs/en/setup",
            args: &[],
            missing: "DBDelve couldn’t find Claude Code. Follow the setup steps and check again.",
            sign_in_command: "claude-agent-acp --cli auth login",
            sign_in: "Sign in to Claude Code with “claude-agent-acp --cli auth login” in a terminal, then start a new chat.",
        },
        Self {
            label: "OpenCode",
            program: "opencode",
            guide: "https://opencode.ai/docs/",
            args: &["acp"],
            missing: "DBDelve couldn’t find OpenCode. Follow the setup steps and check again.",
            sign_in_command: "opencode auth login",
            sign_in: "Run “opencode auth login” in a terminal to connect OpenCode to a provider, then start a new chat.",
        },
        Self {
            label: "Antigravity",
            program: "agy",
            guide: "https://antigravity.google/docs/cli/overview",
            args: &["acp", "--process-per-session"],
            missing: "DBDelve couldn’t find the Antigravity CLI. Follow the setup steps and check again.",
            sign_in_command: "agy acp --login",
            sign_in: "Sign in to Antigravity with “agy acp --login” in a terminal, then start a new chat.",
        },
        Self {
            label: "Cursor",
            program: "cursor-agent",
            guide: "https://cursor.com/docs/cli/installation",
            args: &["--trust", "acp"],
            missing: "DBDelve couldn’t find the Cursor CLI. Follow the setup steps and check again.",
            sign_in_command: "cursor-agent login",
            sign_in: "Sign in to Cursor with “cursor-agent login” in a terminal, then start a new chat.",
        },
        Self {
            label: "GitHub Copilot",
            program: "copilot",
            guide: "https://docs.github.com/en/copilot/how-tos/copilot-cli/install-copilot-cli",
            args: &["--acp"],
            missing: "DBDelve couldn’t find GitHub Copilot CLI. Follow the setup steps and check again.",
            sign_in_command: "copilot login",
            sign_in: "Sign in to GitHub Copilot with “copilot login” in a terminal, then start a new chat.",
        },
    ];

    pub(super) fn command_label(self) -> String {
        let mut label = self.program.to_owned();
        for arg in self.args {
            label.push(' ');
            label.push_str(arg);
        }
        label
    }

    // ACP discovery only checks installed binaries. Never run an agent here.
    pub(super) fn available(self) -> Option<Source> {
        self.command_in(&search_dirs())
            .ok()
            .map(|_| Source::External)
    }

    pub(super) fn is_missing(self, message: &str) -> bool {
        message == self.missing
    }

    fn command_in(self, dirs: &[PathBuf]) -> Reply<Command> {
        let mut command = self.native_command(self.program, dirs)?;
        command.args(self.args);
        Ok(command)
    }

    pub(super) fn label(self) -> &'static str {
        self.label
    }

    fn launch_error(self, kind: std::io::ErrorKind) -> &'static str {
        match kind {
            std::io::ErrorKind::NotFound => self.missing,
            std::io::ErrorKind::PermissionDenied => {
                crate::i18n::t("acp.dbdelve_cannot_run_the_adapter_check_its")
            }
            _ => crate::i18n::t("acp.could_not_start_the_adapter_check_that"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Codex,
    CodexApiKey,
    Claude,
    ClaudeApiKey,
    External,
}

fn search_dirs() -> Vec<PathBuf> {
    let mut extra = Vec::new();
    // A desktop launch often omits the user's shell startup files. Don't
    // source them or run a login shell to discover executables.
    if cfg!(target_os = "macos") {
        extra.push(PathBuf::from("/opt/homebrew/bin"));
        extra.push(PathBuf::from("/usr/local/bin"));
    }
    if cfg!(unix)
        && let Ok(home) = crate::store::home()
        && home.is_absolute()
        && home.parent().is_some()
    {
        for path in [".local/bin", ".volta/bin", ".opencode/bin"] {
            extra.push(home.join(path));
        }
        // nvm's `current` symlink is optional. Prefer the newest installed
        // Node version when nothing else supplies it.
        if let Ok(versions) = home.join(".nvm/versions/node").read_dir() {
            let mut bins: Vec<_> = versions
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name();
                    let mut version = name.to_str()?.strip_prefix('v')?.split('.');
                    let major = version.next()?.parse::<u32>().ok()?;
                    let minor = version.next()?.parse::<u32>().ok()?;
                    let patch = version.next()?.parse::<u32>().ok()?;
                    (major >= 22 && version.next().is_none())
                        .then(|| ((major, minor, patch), entry.path().join("bin")))
                })
                .collect();
            bins.sort_unstable();
            extra.extend(bins.into_iter().rev().map(|(_, path)| path));
        }
    }
    if cfg!(windows) {
        if let Ok(home) = crate::store::home() {
            extra.push(home.join(".local/bin"));
            extra.push(home.join(".opencode/bin"));
        }
        if let Some(home) = env::var_os("LOCALAPPDATA") {
            let home = PathBuf::from(home);
            extra.push(home.join("agy/bin"));
            extra.push(home.join("cursor-agent"));
        }
        if let Some(home) = env::var_os("APPDATA") {
            extra.push(PathBuf::from(home).join("npm"));
        }
        if let Some(programs) = env::var_os("ProgramFiles") {
            extra.push(PathBuf::from(programs).join("nodejs"));
        }
    }
    absolute_dirs(&env::var_os("PATH").unwrap_or_default(), extra)
}

fn absolute_dirs(inherited: &OsStr, extra: Vec<PathBuf>) -> Vec<PathBuf> {
    // Never search the working directory, which changes for each chat.
    env::split_paths(inherited)
        .chain(extra)
        .filter(|dir| dir.is_absolute())
        .collect()
}

fn executable(file: &Path) -> bool {
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

pub(super) struct Permission {
    pub scope: String,
    pub details: String,
    pub answer: oneshot::Sender<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ModelInfo {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) is_default: bool,
}

pub(super) enum Event {
    Model(String),
    Text(String),
    Tool(String),
    // Only the two native transports can identify our private MCP shim.
    // A third-party ACP tool's title or reported server name is insufficient.
    DbDelve(Permission),
    Permission(Permission),
    Done(bool),
    Failed(&'static str),
}

pub(super) struct Connection {
    pub prompts: mpsc::Sender<String>,
    pub events: mpsc::Receiver<Event>,
}

pub(super) fn session_key() -> Reply<String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut key = [0u8; 16];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| crate::i18n::t("acp.cannot_create_a_private_mcp_session"))?;
    Ok(hex::encode(key))
}

pub(super) fn valid_model(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+:/[]".contains(&b))
}

pub(super) struct Launch {
    pub adapter: Adapter,
    pub custom: Option<Custom>,
    pub source: Source,
    pub mcp: Option<String>,
    pub expected_email: Option<String>,
    pub model: Option<String>,
}

pub(super) fn connect(launch: Launch) -> Reply<Connection> {
    if launch.model.as_deref().is_some_and(|id| !valid_model(id)) {
        return Err(crate::i18n::t("acp.invalid_model_id_choose_another_model"));
    }
    let (prompts, requests) = mpsc::channel(1);
    let (events, rx) = mpsc::channel(32);
    std::thread::Builder::new()
        .name("acp".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                _ = events.blocking_send(Event::Failed(crate::i18n::t(
                    "acp.could_not_start_the_acp_runtime",
                )));
                return;
            };
            runtime.block_on(async {
                let stop = async {
                    events.closed().await;
                    Ok(())
                };
                if let Err(reason) = run(launch, requests, &events, stop).await {
                    _ = events.send(Event::Failed(reason)).await;
                }
            });
        })
        .map_err(|_| crate::i18n::t("acp.could_not_start_the_acp_worker"))?;
    Ok(Connection {
        prompts,
        events: rx,
    })
}

fn ended_message() -> &'static str {
    crate::i18n::t("acp.adapter_stopped_check_its_installation_and_sign")
}
fn invalid_message() -> &'static str {
    crate::i18n::t("acp.invalid_or_oversized_agent_message")
}
const IO_LIMIT: Duration = Duration::from_secs(5 * 60);
fn stalled_read_message() -> &'static str {
    crate::i18n::t("acp.no_complete_agent_message_arrived_for_five")
}
fn stalled_write_message() -> &'static str {
    crate::i18n::t("acp.the_adapter_stopped_accepting_messages_for_five")
}
type Reply<T> = Result<T, &'static str>;

// The adapter can leave a CLI and an MCP shim holding pipes open. Keep the
// leader unreaped until cleanup, so its process group cannot be recycled.
#[cfg(unix)]
struct Group(libc::pid_t);

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: the child is the leader of a fresh group with this positive
        // PID. The guard is dropped before the child, even on cancellation.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

#[cfg(windows)]
fn process_job(child: &tokio::process::Child) -> Reply<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::BorrowedHandle;
    let handle = child.raw_handle().ok_or(ended_message())?;
    // SAFETY: child owns the handle until we wait on it. The borrowed handle
    // lives only for the assignment and the job owns its own handle.
    let process = unsafe { BorrowedHandle::borrow_raw(handle) };
    crate::db::kill_on_close_job(&process)
        .map_err(|_| crate::i18n::t("acp.could_not_supervise_the_agent_process"))
}

fn private_directory() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("dbdelve-acp-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
}

fn working_directory() -> Reply<tempfile::TempDir> {
    private_directory()
        .tempdir()
        .map_err(|_| crate::i18n::t("acp.cannot_create_a_private_working_directory"))
}

async fn run(
    launch: Launch,
    requests: mpsc::Receiver<String>,
    events: &mpsc::Sender<Event>,
    stop: impl Future<Output = Reply<()>>,
) -> Reply<()> {
    // Keep ownership across cancellation. The process group or job guard
    // drops first, then reap the leader before this worker's runtime exits.
    let mut child = None;
    let result = tokio::select! {
        biased;
        result = stop => result,
        result = run_agent(launch, requests, events, &mut child) => result,
    };
    if let Some(mut child) = child {
        _ = timeout(Duration::from_secs(1), child.kill()).await;
    }
    result
}

async fn run_agent(
    launch: Launch,
    requests: mpsc::Receiver<String>,
    events: &mpsc::Sender<Event>,
    leader: &mut Option<tokio::process::Child>,
) -> Reply<()> {
    let Launch {
        adapter,
        custom,
        source,
        mcp,
        expected_email,
        model,
    } = launch;
    let dir = working_directory()?;
    let cwd = dir.path().canonicalize().map_err(|_| ended_message())?;
    let dirs = search_dirs();
    let mut command = match source {
        Source::Codex | Source::CodexApiKey => adapter.codex_command(&dirs)?,
        Source::Claude | Source::ClaudeApiKey => claude::configure(
            adapter.claude_command(&dirs)?,
            mcp.is_some(),
            model.as_deref(),
        ),
        Source::External if adapter == Adapter::CUSTOM => {
            custom.ok_or(adapter.missing)?.command(&dirs)?
        }
        Source::External => adapter.command_in(&dirs)?,
    };
    #[cfg(unix)]
    command.process_group(0);
    let child = leader.insert(
        command
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| adapter.launch_error(error.kind()))?,
    );
    #[cfg(windows)]
    let _job = process_job(child)?;
    #[cfg(unix)]
    let _group = Group(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 1)
            .ok_or(ended_message())?,
    );
    let mut peer = Peer::new(
        adapter,
        child.stdin.take().ok_or(ended_message())?,
        BufReader::new(child.stdout.take().ok_or(ended_message())?),
        events,
    );
    peer.model = model;
    match source {
        Source::Codex | Source::CodexApiKey => {
            peer.codex(
                &cwd,
                mcp.as_deref(),
                source,
                expected_email.as_deref(),
                requests,
            )
            .await
        }
        Source::Claude | Source::ClaudeApiKey => {
            peer.claude(
                &cwd,
                mcp.as_deref(),
                source,
                expected_email.as_deref(),
                requests,
            )
            .await
        }
        Source::External => peer.converse(&cwd, mcp.as_deref(), requests).await,
    }
}

fn session_params(cwd: &std::path::Path, mcp: Option<&str>) -> Reply<Value> {
    let mut servers = vec![];
    if let Some(session) = mcp {
        let exe = crate::agent::shim::appimage_path()
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
            .ok_or(ended_message())?;
        // Some harnesses filter inherited environment variables. Pass only
        // this shim's session key and the app data location used by store.
        // Neither the agent process environment nor a prompt needs the key.
        let mut env = vec![json!({"name":"DBDELVE_CHAT_SESSION","value":session})];
        for name in [
            "DBDELVE_VARIANT",
            #[cfg(not(windows))]
            "HOME",
            #[cfg(not(any(target_os = "macos", windows)))]
            "XDG_DATA_HOME",
            #[cfg(windows)]
            "APPDATA",
            #[cfg(windows)]
            "USERPROFILE",
        ] {
            if let Some(value) = std::env::var_os(name).filter(|v| !v.is_empty()) {
                let value = value
                    .to_str()
                    .ok_or(crate::i18n::t("acp.mcp_requires_utf_8_data_paths"))?;
                env.push(json!({"name":name,"value":value}));
            }
        }
        servers.push(
            json!({"name":"dbdelve","command":exe.to_str().ok_or(ended_message())?,"args":["mcp"],"env":env}),
        );
    }
    Ok(json!({"cwd":cwd.to_str().ok_or(ended_message())?,"mcpServers":servers}))
}

// Codex ACP can ask for MCP approval with only the tool call ID. Retain
// complete descriptions from this prompt's own session, never a "last tool"
// guess. A changed, repeated or already reviewed ID cannot reuse a grant.
#[derive(Default)]
struct AnnouncedTools(std::collections::HashMap<String, Option<String>>);

const REVIEW_LIMIT: usize = 16 * 1024;

// Limit the envelope as before. Only an identified DBDelve dashboard may
// use extra space for its escaped layout. External ACP still asks every time.
fn review_limit(tool: &Value, mcp: bool) -> usize {
    let raw = &tool["rawInput"];
    if mcp
        && raw["server"] == "dbdelve"
        && raw["tool"]
            .as_str()
            .and_then(Tool::from_name)
            .is_some_and(Tool::has_dashboard_layout)
    {
        REVIEW_LIMIT + dashboard_payload(raw["arguments"]["layout"].as_str())
    } else {
        REVIEW_LIMIT
    }
}

fn tool_details(tool: &Value, mcp: bool) -> Option<String> {
    let title = tool["title"].as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    // A partial MCP override invalidates the announcement. Don't let its
    // title alone become an approval for arguments the user can't inspect.
    let raw = &tool["rawInput"];
    if mcp
        && (!raw["arguments"].is_object()
            || !["server", "tool"]
                .iter()
                .all(|field| raw[*field].as_str().is_some_and(|s| !s.trim().is_empty())))
    {
        return None;
    }
    let input = if raw.is_null() { &tool["content"] } else { raw };
    Some(if input.is_null() {
        title.to_owned()
    } else {
        format!("{title}\n{input}")
    })
}

impl AnnouncedTools {
    fn observe(&mut self, update: &Value) {
        let Some(id) = update["toolCallId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            return;
        };
        if let Some(details) = self.0.get_mut(id) {
            *details = None;
            return;
        }
        if self.0.len() >= 128 {
            return;
        }
        let details = if update["sessionUpdate"] == "tool_call"
            && update["_meta"]["is_mcp_tool_call"] == true
            && update["kind"] == "execute"
            && update["status"] == "in_progress"
        {
            tool_details(update, true).filter(|s| {
                s.len() <= review_limit(update, true)
                    && s.len() + self.0.values().flatten().map(String::len).sum::<usize>()
                        <= 128 * REVIEW_LIMIT
            })
        } else {
            None
        };
        self.0.insert(id.to_owned(), details);
    }

    fn take(&mut self, params: &Value) -> Option<String> {
        let tool = &params["toolCall"];
        let details = self.0.get_mut(tool["toolCallId"].as_str()?)?.take()?;
        (params["_meta"]["is_mcp_tool_approval"] == true
            && tool["kind"] == "execute"
            && tool["status"] == "pending"
            && tool.get("title").is_none()
            && tool.get("rawInput").is_none()
            && tool.get("content").is_none())
        .then_some(details)
    }
}

fn model_rejected_message() -> &'static str {
    crate::i18n::t("acp.the_agent_couldn_t_select_that_model")
}

fn model_option(setup: &Value) -> Option<&Value> {
    setup["configOptions"].as_array()?.iter().find(|option| {
        (option["category"] == "model" || (option["category"].is_null() && option["id"] == "model"))
            && option["type"] == "select"
    })
}

// Prefer the standard ACP select option. Older adapters advertise only
// session/set_model. Never send the question on an unsupported selection.
fn model_request(setup: &Value, session: &str, model: &str) -> Reply<(&'static str, Value)> {
    if let Some(config) = model_option(setup) {
        let id = config["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(model_rejected_message())?;
        let offered = config["options"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["value"] == model
                    || item["options"]
                        .as_array()
                        .is_some_and(|group| group.iter().any(|entry| entry["value"] == model))
            })
        });
        if offered {
            return Ok((
                "session/set_config_option",
                json!({
                    "sessionId":session, "configId":id, "value":model
                }),
            ));
        }
    } else if setup["models"]["availableModels"]
        .as_array()
        .is_some_and(|options| options.iter().any(|item| item["modelId"] == model))
    {
        return Ok((
            "session/set_model",
            json!({"sessionId":session, "modelId":model}),
        ));
    }
    Err(model_rejected_message())
}

struct Peer<'a, W, R> {
    adapter: Adapter,
    model: Option<String>,
    io_limit: Duration,
    input: W,
    output: R,
    events: &'a mpsc::Sender<Event>,
}

impl<'a, W: AsyncWrite + Unpin, R: AsyncBufRead + Unpin> Peer<'a, W, R> {
    fn new(adapter: Adapter, input: W, output: R, events: &'a mpsc::Sender<Event>) -> Self {
        Self {
            adapter,
            model: None,
            io_limit: IO_LIMIT,
            input,
            output,
            events,
        }
    }

    async fn converse(
        &mut self,
        cwd: &std::path::Path,
        mcp: Option<&str>,
        mut requests: mpsc::Receiver<String>,
    ) -> Reply<()> {
        let setup = timeout(Duration::from_secs(60), async {
            // Copilot classifies third-party clients as automation unless
            // they identify user-driven chats. Keep permission prompts on.
            let capabilities = if self.adapter.program == "copilot" {
                json!({"_meta":{"github.com/copilot":{"interactive":true}}})
            } else {
                json!({})
            };
            let init = self
                .call(
                    1,
                    "initialize",
                    json!({"protocolVersion":1,"clientCapabilities":capabilities}),
                )
                .await?;
            if init["protocolVersion"] != 1 {
                return Err(crate::i18n::t(
                    "acp.this_adapter_needs_a_different_acp_protocol",
                ));
            }
            self.call(2, "session/new", session_params(cwd, mcp)?).await
        })
        .await
        .map_err(|_| crate::i18n::t("acp.adapter_did_not_start_within_a_minute"))??;
        let session = setup["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(invalid_message())?;
        let mut id = 2;
        if let Some(model) = self.model.take() {
            id += 1;
            let (method, params) = model_request(&setup, session, &model)?;
            let response = self.call(id, method, params).await?;
            if method == "session/set_config_option"
                && model_option(&response).is_none_or(|config| config["currentValue"] != model)
            {
                return Err(model_rejected_message());
            }
        } else {
            let current = model_option(&setup)
                .map(|option| &option["currentValue"])
                .unwrap_or(&setup["models"]["currentModelId"]);
            self.report_model(current).await?;
        }
        while let Some(prompt) = requests.recv().await {
            id += 1;
            let params = json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]});
            let result = self.call(id, "session/prompt", params).await?;
            self.events
                .send(Event::Done(result["stopReason"] == "end_turn"))
                .await
                .map_err(|_| ended_message())?;
        }
        Ok(())
    }

    // A session can resolve a default or an alias to a versioned model.
    // This is display information only, never a new selection.
    async fn report_model(&self, value: &Value) -> Reply<()> {
        if let Some(id) = value.as_str().filter(|id| valid_model(id)) {
            self.events
                .send(Event::Model(id.to_owned()))
                .await
                .map_err(|_| ended_message())?;
        }
        Ok(())
    }

    async fn write(&mut self, msg: Value) -> Reply<()> {
        timeout(
            self.io_limit,
            self.input.write_all(format!("{msg}\n").as_bytes()),
        )
        .await
        .map_err(|_| stalled_write_message())?
        .map_err(|_| ended_message())
    }

    async fn read_frame(&mut self, budget: &mut usize) -> Reply<Value> {
        let mut line = Vec::new();
        // Each completed frame earns a new interval. Time spent reviewing
        // a permission or composing the next prompt is outside this budget.
        timeout(
            self.io_limit,
            (&mut self.output)
                .take(2 * 1024 * 1024)
                .read_until(b'\n', &mut line),
        )
        .await
        .map_err(|_| stalled_read_message())?
        .map_err(|_| ended_message())?;
        if line.is_empty() {
            return Err(ended_message());
        }
        if !line.ends_with(b"\n") {
            return Err(invalid_message());
        }
        *budget = budget.checked_sub(line.len()).ok_or(invalid_message())?;
        serde_json::from_slice(&line).map_err(|_| invalid_message())
    }

    async fn read(&mut self, budget: &mut usize) -> Reply<Value> {
        let msg = self.read_frame(budget).await?;
        if msg["jsonrpc"] != "2.0" {
            return Err(invalid_message());
        }
        Ok(msg)
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Reply<Value> {
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        let session = params["sessionId"].as_str();
        let with_mcp = params["mcpServers"]
            .as_array()
            .is_some_and(|list| !list.is_empty());
        let mut budget = 8 * 1024 * 1024;
        let mut tools = AnnouncedTools::default();
        loop {
            let msg = self.read(&mut budget).await?;
            let params = &msg["params"];
            let active = session.is_some() && session == params["sessionId"].as_str();
            match msg["method"].as_str() {
                Some("session/update") if active => {
                    let update = &params["update"];
                    if matches!(
                        update["sessionUpdate"].as_str(),
                        Some("tool_call" | "tool_call_update")
                    ) {
                        tools.observe(update);
                    }
                    let event = match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                            Event::Text(
                                update["content"]["text"]
                                    .as_str()
                                    .ok_or(invalid_message())?
                                    .into(),
                            )
                        }
                        Some("tool_call") => Event::Tool(
                            update["title"]
                                .as_str()
                                .unwrap_or(crate::i18n::t("acp.tool_call"))
                                .chars()
                                .take(256)
                                .collect(),
                        ),
                        _ => continue,
                    };
                    self.events.send(event).await.map_err(|_| ended_message())?;
                }
                Some("session/request_permission") if !msg["id"].is_null() => {
                    let selected = if active {
                        self.permission(params, tools.take(params)).await?
                    } else {
                        None
                    };
                    let outcome = match selected {
                        Some(option) => json!({"outcome":"selected","optionId":option}),
                        None => json!({"outcome":"cancelled"}),
                    };
                    self.write(
                        json!({"jsonrpc":"2.0","id":msg["id"],"result":{"outcome":outcome}}),
                    )
                    .await?;
                }
                Some(_) if msg.get("id").is_some() => {
                    self.write(json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported method"}})).await?;
                }
                None if msg["id"] == id => {
                    // ACP v1 reserves this code for authentication. The
                    // provider's human-readable message can vary or be localized.
                    if let Some(error) = msg.get("error") {
                        if error["code"] == -32000 {
                            return Err(self.adapter.sign_in);
                        }
                        // Do not echo stderr or RPC errors, which may include
                        // credentials, query text or tool results.
                        return Err(match method {
                            "initialize" => crate::i18n::t(
                                "acp.the_adapter_rejected_acp_initialization_check_that",
                            ),
                            "session/new"
                                if self.adapter.program == "cursor-agent"
                                    && error["code"] == -32600
                                    && error["message"] == "Workspace Trust Required" =>
                            {
                                crate::i18n::t("acp.cursor_requires_workspace_trust_for_this_chat")
                            }
                            "session/new" if with_mcp => {
                                crate::i18n::t("acp.the_adapter_rejected_session_setup_check_sign")
                            }
                            "session/new" => crate::i18n::t(
                                "acp.the_adapter_rejected_session_setup_check_sign_2",
                            ),
                            "session/set_model" | "session/set_config_option" => {
                                model_rejected_message()
                            }
                            _ => crate::i18n::t("acp.the_agent_rejected_this_prompt_check_your"),
                        });
                    }
                    return msg.get("result").cloned().ok_or(invalid_message());
                }
                _ => {}
            }
        }
    }

    // This grant covers forwarding once to DBDelve. Every call still passes
    // through the window's current visibility, policy, SQL gate and audit.
    async fn forward_dbdelve(&self, name: &str, args: &Value) -> Reply<bool> {
        let Some(tool) = Tool::from_name(name) else {
            return Ok(false);
        };
        if !args.is_object() {
            return Ok(false);
        }
        let details = format!("{name}\n{args}");
        let limit = if tool.has_dashboard_layout() {
            REVIEW_LIMIT + dashboard_payload(args["layout"].as_str())
        } else {
            REVIEW_LIMIT
        };
        if details.len() > limit {
            return Ok(false);
        }
        let (answer, reply) = oneshot::channel();
        self.events
            .send(Event::DbDelve(Permission {
                scope: crate::i18n::t("acp.allow_this_dbdelve_tool_call").into(),
                details,
                answer,
            }))
            .await
            .map_err(|_| ended_message())?;
        Ok(reply.await.unwrap_or(false))
    }

    async fn permission<'p>(
        &self,
        params: &'p Value,
        announced: Option<String>,
    ) -> Reply<Option<&'p str>> {
        // Never offer persistent permission, including when that's the adapter's
        // only approval option. The database may still require its own review.
        let Some(options) = params["options"].as_array() else {
            return Ok(None);
        };
        let Some(choice) = options.iter().find(|o| o["kind"] == "allow_once") else {
            return Ok(None);
        };
        let Some(option) = choice["optionId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
        else {
            return Ok(None);
        };
        if options.iter().filter(|o| o["optionId"] == option).count() != 1 {
            return Ok(None);
        }
        // An adapter may label a whole-turn grant as a single decision. Show
        // the precise scope offered, rather than inferring it from the kind.
        let scope = choice["name"]
            .as_str()
            .unwrap_or(crate::i18n::t("acp.allow_this_request"))
            .trim();
        let tool = &params["toolCall"];
        let mcp = params["_meta"]["is_mcp_tool_approval"] == true
            || tool["_meta"]["is_mcp_tool_call"] == true;
        // Sparse calls were size-checked at announcement with the full arguments.
        let checked = announced.is_some();
        let Some(details) = announced.or_else(|| tool_details(tool, mcp)) else {
            return Ok(None);
        };
        if (!checked && details.len() > review_limit(tool, mcp))
            || scope.is_empty()
            || scope.len() > 180
            || scope.contains(char::is_control)
        {
            self.events
                .send(Event::Tool(
                    crate::i18n::t("acp.permission_denied_the_request_could_not_be").into(),
                ))
                .await
                .map_err(|_| ended_message())?;
            return Ok(None);
        }
        let (answer, rx) = oneshot::channel();
        self.events
            .send(Event::Permission(Permission {
                scope: scope.into(),
                details,
                answer,
            }))
            .await
            .map_err(|_| ended_message())?;
        // Copilot can end the turn silently on cancellation. Distinguish a
        // user's Deny from a closed review, never choosing a persistent rule.
        Ok(match rx.await {
            Ok(true) => Some(option),
            Ok(false) if self.adapter.program == "copilot" => {
                let mut rejects = options.iter().filter(|o| o["kind"] == "reject_once");
                rejects
                    .next()
                    .and_then(|o| o["optionId"].as_str())
                    .filter(|id| {
                        rejects.next().is_none()
                            && !id.trim().is_empty()
                            && options.iter().filter(|o| o["optionId"] == *id).count() == 1
                    })
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn escaped_layouts_fit_the_native_review_and_still_require_a_decision() {
        let (events, mut updates) = mpsc::channel(1);
        let peer = Peer::new(Adapter::default(), Vec::new(), tokio::io::empty(), &events);
        let args = json!({"layout": "\"".repeat(64 * 1024)});
        assert!(!peer.forward_dbdelve("execute_sql", &args).await.unwrap());
        let too_long = json!({"layout": "x".repeat(64 * 1024 + 1)});
        for name in ["render_dashboard", "update_dashboard"] {
            assert!(!peer.forward_dbdelve(name, &too_long).await.unwrap());
            let review = async {
                let Some(Event::DbDelve(request)) = updates.recv().await else {
                    panic!("missing DBDelve review");
                };
                assert!(request.details.starts_with(&format!("{name}\n")));
                request.answer.send(false).unwrap();
            };
            let (sent, ()) = timeout(Duration::from_secs(2), async {
                tokio::join!(peer.forward_dbdelve(name, &args), review)
            })
            .await
            .unwrap();
            assert!(!sent.unwrap());
        }
    }

    #[test]
    fn model_ids_allow_provider_names_and_aliases_but_never_flags_or_arguments() {
        for valid in [
            "sonnet[1m]",
            "vendor/name-v1.0:latest",
            "gpt-5",
            "claude_opus",
        ] {
            assert!(valid_model(valid));
        }
        for invalid in [
            "",
            "--help",
            "bad id",
            "bad\nname",
            "id\0",
            &"a".repeat(129),
        ] {
            assert!(!valid_model(invalid));
        }
    }

    #[tokio::test]
    async fn acp_reports_the_current_version_without_selecting_or_sending() {
        for (config, expected) in [
            (
                json!({"configOptions":[{"type":"select","category":"model","currentValue":"vendor/large-v2"}]}),
                Some("vendor/large-v2"),
            ),
            (
                json!({"models":{"currentModelId":"legacy-1.2"}}),
                Some("legacy-1.2"),
            ),
            (json!({"models":{"currentModelId":"bad\nvalue"}}), None),
        ] {
            let mut setup = config;
            setup["sessionId"] = json!("ours");
            let init = json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}});
            let session = json!({"jsonrpc":"2.0","id":2,"result":setup});
            let wire = format!("{init}\n{session}\n");
            let mut written = Vec::new();
            let (events, mut updates) = mpsc::channel(1);
            let mut peer = Peer::new(Adapter::ALL[2], &mut written, wire.as_bytes(), &events);
            let (tx, rx) = mpsc::channel(1);
            drop(tx);
            let cwd = working_directory().unwrap();
            peer.converse(cwd.path(), None, rx).await.unwrap();
            assert_eq!(String::from_utf8(written).unwrap().lines().count(), 2);
            if let Some(expected) = expected {
                assert!(matches!(updates.try_recv(), Ok(Event::Model(id)) if id == expected));
            } else {
                assert!(updates.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn acp_selects_only_an_offered_model_before_sending_the_prompt() {
        let option = |current| {
            json!({
                "category":"model","type":"select","id":"provider","currentValue":current,
                "options":[{"name":"vendor","options":[{"value":"v/small"}]}]
            })
        };
        let setup = json!({"sessionId":"ours","configOptions":[option("default")]});
        let legacy = json!({"models":{"availableModels":[{"modelId":"v/small"}]}});
        assert_eq!(
            model_request(&legacy, "ours", "v/small").unwrap(),
            (
                "session/set_model",
                json!({"sessionId":"ours","modelId":"v/small"})
            )
        );
        assert_eq!(
            model_request(&setup, "ours", "unknown"),
            Err(model_rejected_message())
        );
        for selected in ["v/small", "other"] {
            let wire = [
                json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}),
                json!({"jsonrpc":"2.0","id":2,"result":setup}),
                json!({"jsonrpc":"2.0","id":3,"result":{"configOptions":[option(selected)]}}),
                json!({"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}),
            ]
            .iter()
            .map(|msg| format!("{msg}\n"))
            .collect::<String>();
            let mut written = Vec::new();
            let (events, _updates) = mpsc::channel(1);
            let mut peer = Peer::new(Adapter::ALL[2], &mut written, wire.as_bytes(), &events);
            peer.model = Some("v/small".into());
            let (tx, rx) = mpsc::channel(1);
            tx.try_send("private question".to_owned()).unwrap();
            drop(tx);
            let cwd = working_directory().unwrap();
            let result = peer.converse(cwd.path(), None, rx).await;
            let sent = String::from_utf8(written).unwrap();
            let choice: Value = serde_json::from_str(sent.lines().nth(2).unwrap()).unwrap();
            assert_eq!(choice["method"], "session/set_config_option");
            assert_eq!(
                choice["params"],
                json!({"sessionId":"ours","configId":"provider","value":"v/small"})
            );
            assert_eq!(sent.contains("private question"), selected == "v/small");
            assert_eq!(
                result,
                if selected == "v/small" {
                    Ok(())
                } else {
                    Err(model_rejected_message())
                }
            );
        }
    }

    pub(super) fn install_stub(dir: &Path, name: &str) -> PathBuf {
        let file = dir.join(name).with_extension(env::consts::EXE_EXTENSION);
        std::fs::write(&file, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        file
    }

    #[test]
    fn adapter_lookup_uses_absolute_path_entries_before_dock_defaults() {
        let adapter = Adapter::default();
        let user = tempfile::tempdir().unwrap();
        let brew = tempfile::tempdir().unwrap();
        let inherited = env::join_paths([Path::new(""), Path::new("."), user.path()]).unwrap();
        let lookup =
            || adapter.command_in(&absolute_dirs(&inherited, vec![brew.path().to_owned()]));
        assert!(adapter.is_missing(lookup().unwrap_err()));
        let fallback = install_stub(brew.path(), adapter.program);
        let command = lookup().unwrap();
        assert_eq!(command.as_std().get_program(), fallback.as_os_str());
        let path = env::join_paths([user.path(), brew.path()]).unwrap();
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(k, v)| k == "PATH" && v == Some(path.as_os_str()))
        );
        let preferred = install_stub(user.path(), adapter.program);
        assert_eq!(
            lookup().unwrap().as_std().get_program(),
            preferred.as_os_str()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&preferred, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                lookup().unwrap().as_std().get_program(),
                fallback.as_os_str()
            );
        }
    }

    #[test]
    fn picker_launches_the_installed_acp_commands_with_separate_arguments() {
        let expected: [(&str, &str, &[&str]); 6] = [
            ("Codex", "codex-acp", &[]),
            ("Claude Code", "claude-agent-acp", &[]),
            ("OpenCode", "opencode", &["acp"]),
            ("Antigravity", "agy", &["acp", "--process-per-session"]),
            ("Cursor", "cursor-agent", &["--trust", "acp"]),
            ("GitHub Copilot", "copilot", &["--acp"]),
        ];
        assert_eq!(Adapter::ALL.len(), expected.len());
        for (adapter, (label, program, args)) in Adapter::ALL.into_iter().zip(expected) {
            let dir = tempfile::tempdir().unwrap();
            let path = install_stub(dir.path(), program);
            let command = adapter.command_in(&[dir.path().to_owned()]).unwrap();
            assert_eq!(adapter.label(), label);
            assert_eq!(
                adapter.command_label(),
                format!("{program} {}", args.join(" ")).trim()
            );
            let missing = adapter.launch_error(std::io::ErrorKind::NotFound);
            assert!(adapter.is_missing(missing) && missing.contains(label));
            assert!(missing.contains("setup"));
            assert_ne!(
                missing,
                adapter.launch_error(std::io::ErrorKind::PermissionDenied)
            );
            assert_eq!(command.as_std().get_program(), path.as_os_str());
            assert!(
                command
                    .as_std()
                    .get_args()
                    .eq(args.iter().map(std::ffi::OsStr::new))
            );
        }
    }

    #[test]
    fn registration_is_per_session_and_only_on_request() {
        let dir = working_directory().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                dir.path().metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let plain = session_params(dir.path(), None).unwrap();
        assert_eq!(plain["mcpServers"], json!([]));
        let key = session_key().unwrap();
        assert_eq!(key.len(), 32);
        assert!(
            key.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(key, session_key().unwrap());
        let shared = session_params(dir.path(), Some(&key)).unwrap();
        let env = shared["mcpServers"][0]["env"].as_array().unwrap();
        assert_eq!(env[0], json!({"name":"DBDELVE_CHAT_SESSION","value":key}));
        assert!(env.iter().skip(1).all(|item| matches!(
            item["name"].as_str(),
            Some("HOME" | "APPDATA" | "USERPROFILE" | "DBDELVE_VARIANT" | "XDG_DATA_HOME")
        )));
        assert_eq!(shared["mcpServers"][0]["args"], json!(["mcp"]));
        assert_eq!(shared["mcpServers"][0]["name"], "dbdelve");
    }

    #[tokio::test]
    async fn copilot_declares_interactive_chat_without_auto_approvals() {
        let adapter = Adapter::ALL
            .into_iter()
            .find(|a| a.program == "copilot")
            .unwrap();
        let wire = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000}}"#,
            "\n"
        );
        let mut written = Vec::new();
        let (events, _) = mpsc::channel(1);
        let mut peer = Peer::new(adapter, &mut written, wire.as_bytes(), &events);
        let cwd = working_directory().unwrap();
        let (_, rx) = mpsc::channel(1);
        assert_eq!(
            peer.converse(cwd.path(), None, rx).await,
            Err(adapter.sign_in)
        );
        let lines = String::from_utf8(written).unwrap();
        let init: Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
        assert_eq!(
            init["params"]["clientCapabilities"],
            json!({"_meta":{"github.com/copilot":{"interactive":true}}})
        );
    }

    #[tokio::test]
    async fn copilot_denial_only_selects_an_unambiguous_one_time_rejection() {
        let adapter = Adapter::ALL
            .into_iter()
            .find(|a| a.program == "copilot")
            .unwrap();
        let (events, mut updates) = mpsc::channel(1);
        let peer = Peer::new(adapter, Vec::new(), tokio::io::empty(), &events);
        for (other, expected) in [
            (
                json!({"kind":"reject_always","optionId":"never"}),
                Some("deny"),
            ),
            (json!({"kind":"allow_always","optionId":"deny"}), None),
            (json!({"kind":"reject_once","optionId":"other"}), None),
        ] {
            let params = json!({"toolCall":{"title":"Show tables"},"options":[
                {"kind":"allow_once","optionId":"yes"},
                {"kind":"reject_once","optionId":"deny"},other
            ]});
            let deny = async {
                let Some(Event::Permission(request)) = updates.recv().await else {
                    panic!("missing permission request")
                };
                request.answer.send(false).unwrap();
            };
            let (selected, ()) = tokio::join!(peer.permission(&params, None), deny);
            assert_eq!(selected.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn two_turns_share_a_session_and_an_approval_is_for_one_request() {
        let (client, server) = tokio::io::duplex(4096);
        let (output, input) = tokio::io::split(client);
        let (events, mut updates) = mpsc::channel(8);
        let mut peer = Peer::new(Adapter::default(), input, BufReader::new(output), &events);
        let (tx, rx) = mpsc::channel(2);
        tx.try_send("one".into()).unwrap();
        tx.try_send("two".into()).unwrap();
        drop(tx);
        let mock = async {
            let (reader, mut writer) = tokio::io::split(server);
            let mut lines = BufReader::new(reader).lines();
            for id in 1..=4 {
                let next = lines.next_line().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(&next).unwrap();
                assert_eq!(request["id"], id);
                let result = match id {
                    1 => {
                        assert_eq!(request["method"], "initialize");
                        assert_eq!(request["params"]["clientCapabilities"], json!({}));
                        json!({"protocolVersion":1})
                    }
                    2 => {
                        assert_eq!(request["method"], "session/new");
                        assert_eq!(request["params"]["mcpServers"], json!([]));
                        json!({"sessionId":"ours"})
                    }
                    _ => {
                        assert_eq!(request["method"], "session/prompt");
                        assert_eq!(request["params"]["sessionId"], "ours");
                        assert_eq!(
                            request["params"]["prompt"][0]["text"],
                            if id == 3 { "one" } else { "two" }
                        );
                        for session in ["foreign", "ours"] {
                            let chunk = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":session}}}});
                            writeln_to(&mut writer, chunk).await;
                            let permission = json!({"jsonrpc":"2.0","id":"permission","method":"session/request_permission","params":{"sessionId":session,"toolCall":{"title":"Inspect","rawInput":{"table":"orders"}},"options":[{"kind":"allow_always","optionId":"always"},{"kind":"allow_once","optionId":"once","name":"Grant for this turn"}]}});
                            writeln_to(&mut writer, permission).await;
                            let response: Value =
                                serde_json::from_str(&lines.next_line().await.unwrap().unwrap())
                                    .unwrap();
                            assert_eq!(response["id"], "permission");
                            let expected = if id == 3 && session == "ours" {
                                json!({"outcome":"selected","optionId":"once"})
                            } else {
                                json!({"outcome":"cancelled"})
                            };
                            assert_eq!(response["result"]["outcome"], expected);
                        }
                        json!({"stopReason":"end_turn"})
                    }
                };
                writeln_to(
                    &mut writer,
                    json!({"jsonrpc":"2.0","id":id,"result":result}),
                )
                .await;
            }
        };
        let panel = async {
            for allow in [true, false] {
                assert!(matches!(updates.recv().await,Some(Event::Text(s)) if s=="ours"));
                let Some(Event::Permission(request)) = updates.recv().await else {
                    panic!("expected a permission request")
                };
                assert!(request.details.contains("orders"));
                assert_eq!(request.scope, "Grant for this turn");
                request.answer.send(allow).unwrap();
                assert!(matches!(updates.recv().await, Some(Event::Done(true))));
            }
        };
        let dir = working_directory().unwrap();
        timeout(Duration::from_secs(3), async {
            let (out, _, _) = tokio::join!(peer.converse(dir.path(), None, rx), mock, panel);
            out.unwrap();
        })
        .await
        .unwrap();
    }

    async fn writeln_to(writer: &mut (impl AsyncWrite + Unpin), message: Value) {
        writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn large_dashboard_approvals_are_scoped_and_still_manual_on_external_acp() {
        let (events, mut updates) = mpsc::channel(1);
        let peer = Peer::new(Adapter::default(), Vec::new(), tokio::io::empty(), &events);
        let mut call = json!({
            "sessionUpdate":"tool_call","toolCallId":"one","kind":"execute",
            "title":"Open a dashboard","status":"in_progress",
            "rawInput":{"server":"dbdelve","tool":"render_dashboard",
                "arguments":{"layout":"\"".repeat(64 * 1024)}},
            "_meta":{"is_mcp_tool_call":true}
        });
        let params = json!({
            "toolCall":{"toolCallId":"one","kind":"execute","status":"pending"},
            "_meta":{"is_mcp_tool_approval":true},
            "options":[{"optionId":"once","kind":"allow_once","name":"Allow"}]
        });
        for name in ["render_dashboard", "update_dashboard"] {
            call["rawInput"]["tool"] = json!(name);
            let mut tools = AnnouncedTools::default();
            tools.observe(&call);
            let approval = peer.permission(&params, tools.take(&params));
            let review = async {
                let Some(Event::Permission(request)) = updates.recv().await else {
                    panic!("expected a manual ACP permission");
                };
                assert!(request.details.len() > 128 * 1024);
                assert!(request.details.contains(name));
                request.answer.send(false).unwrap();
            };
            let (selected, ()) = timeout(Duration::from_secs(2), async {
                tokio::join!(approval, review)
            })
            .await
            .unwrap();
            assert_eq!(selected.unwrap(), None);
        }
        call["rawInput"]["server"] = json!("other");
        let mut tools = AnnouncedTools::default();
        tools.observe(&call);
        assert!(tools.take(&params).is_none());
    }

    #[tokio::test]
    async fn sparse_codex_mcp_approval_requires_the_matching_live_announcement() {
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"call_1","kind":"execute","title":"dbdelve: execute_sql","status":"in_progress","rawInput":{"server":"dbdelve","tool":"execute_sql","arguments":{"connection":"Demo","sql":"SELECT 42"}},"_meta":{"is_mcp_tool_call":true}});
        let params = json!({"sessionId":"ours","toolCall":{"toolCallId":"call_1","kind":"execute","status":"pending"},"_meta":{"is_mcp_tool_approval":true},"options":[{"optionId":"allow_once","kind":"allow_once","name":"Allow"}]});
        let mut tools = AnnouncedTools::default();
        assert!(tools.take(&params).is_none());
        tools.observe(&call);
        let mut unrelated = params.clone();
        unrelated["toolCall"]["toolCallId"] = json!("other");
        assert!(tools.take(&unrelated).is_none());
        let (events, mut updates) = mpsc::channel(1);
        let peer = Peer::new(
            Adapter::default(),
            tokio::io::sink(),
            tokio::io::empty(),
            &events,
        );
        let approval = peer.permission(&params, tools.take(&params));
        let review = async {
            let Some(Event::Permission(request)) = updates.recv().await else {
                panic!("missing permission")
            };
            assert!(request.details.contains("dbdelve: execute_sql"));
            assert!(request.details.contains("SELECT 42"));
            assert!(request.details.contains("Demo"));
            request.answer.send(true).unwrap();
        };
        let (selected, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(approval, review)
        })
        .await
        .unwrap();
        assert_eq!(selected.unwrap(), Some("allow_once"));
        assert!(tools.take(&params).is_none());
        for invalidation in [
            call.clone(),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"completed"}),
        ] {
            let mut tools = AnnouncedTools::default();
            tools.observe(&call);
            tools.observe(&invalidation);
            assert!(tools.take(&params).is_none());
        }
        for field in ["server", "tool", "arguments"] {
            let mut incomplete = call.clone();
            incomplete["rawInput"][field] = json!("");
            let mut tools = AnnouncedTools::default();
            tools.observe(&incomplete);
            assert!(tools.take(&params).is_none());
        }
        let mut changed = params.clone();
        changed["toolCall"]["rawInput"] = json!({"sql":"SELECT 99"});
        let mut tools = AnnouncedTools::default();
        tools.observe(&call);
        assert!(tools.take(&changed).is_none());
    }

    #[tokio::test]
    async fn blank_and_partially_overridden_permissions_have_no_allow_button() {
        let (events, mut updates) = mpsc::channel(1);
        let peer = Peer::new(
            Adapter::default(),
            tokio::io::sink(),
            tokio::io::empty(),
            &events,
        );
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"call","kind":"execute","title":"Read","status":"in_progress","rawInput":{"server":"dbdelve","tool":"execute_sql","arguments":{"sql":"SELECT 42"}},"_meta":{"is_mcp_tool_call":true}});
        for (title, mcp, input) in [
            ("", false, Value::Null),
            ("  ", false, json!({"sql":"SELECT 42"})),
            ("Read", true, Value::Null),
            (
                "Read",
                true,
                json!({"tool":"execute_sql","server":"dbdelve"}),
            ),
        ] {
            let mut tools = AnnouncedTools::default();
            tools.observe(&call);
            let params = json!({"toolCall":{"toolCallId":"call","kind":"execute","status":"pending","title":title,"rawInput":input},"_meta":{"is_mcp_tool_approval":mcp},"options":[{"kind":"allow_once","optionId":"once"}]});
            let denied = timeout(
                Duration::from_secs(1),
                peer.permission(&params, tools.take(&params)),
            )
            .await
            .unwrap();
            assert_eq!(denied.unwrap(), None);
            assert!(updates.try_recv().is_err());
        }
        assert!(tool_details(&call, true).unwrap().contains("SELECT 42"));
    }

    #[tokio::test]
    async fn persistent_and_oversized_permissions_never_reach_an_allow_button() {
        let (events, mut updates) = mpsc::channel(1);
        let peer = Peer::new(
            Adapter::default(),
            tokio::io::sink(),
            tokio::io::empty(),
            &events,
        );
        let persistent = json!({"toolCall":{"title":"Read"},"options":[{"kind":"allow_always","optionId":"forever"}]});
        assert_eq!(peer.permission(&persistent, None).await.unwrap(), None);
        let duplicate = json!({"toolCall":{"title":"Read"},"options":[{"kind":"allow_always","optionId":"same"},{"kind":"allow_once","optionId":"same"}]});
        assert_eq!(peer.permission(&duplicate, None).await.unwrap(), None);
        assert!(updates.try_recv().is_err());
        let oversized = json!({"toolCall":{"title":"Read","rawInput":"x".repeat(16384)},"options":[{"kind":"allow_once","optionId":"once"}]});
        assert_eq!(peer.permission(&oversized, None).await.unwrap(), None);
        assert!(matches!(updates.try_recv(), Ok(Event::Tool(_))));
    }

    #[tokio::test]
    async fn cursor_workspace_trust_error_is_not_a_sign_in_failure() {
        let adapter = Adapter::ALL
            .into_iter()
            .find(|a| a.label() == "Cursor")
            .unwrap();
        let (events, _) = mpsc::channel(1);
        let error = json!({"jsonrpc":"2.0","id":2,"error":{"code":-32600,"message":"Workspace Trust Required","data":"secret"}});
        let wire = format!("{error}\n");
        let mut peer = Peer::new(adapter, tokio::io::sink(), wire.as_bytes(), &events);
        let issue = peer
            .call(2, "session/new", json!({"mcpServers":[]}))
            .await
            .unwrap_err();
        assert!(
            issue.contains("workspace trust")
                && !issue.contains("sign-in")
                && !issue.contains("secret"),
            "{issue}"
        );
    }

    #[tokio::test]
    async fn missing_credentials_explain_how_to_sign_in() {
        let (events, _) = mpsc::channel(1);
        for message in [
            "Authentication required",
            "auth_required",
            "Please sign in to continue",
        ] {
            let error = json!({"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":message}});
            let wire = format!("{error}\n");
            for adapter in Adapter::ALL {
                let mut peer = Peer::new(adapter, tokio::io::sink(), wire.as_bytes(), &events);
                assert_eq!(
                    peer.call(2, "session/new", json!({})).await,
                    Err(adapter.sign_in)
                );
                assert!(adapter.sign_in.contains(adapter.label()));
                assert!(adapter.sign_in.contains(adapter.sign_in_command));
            }
        }
    }

    #[tokio::test]
    async fn errors_identify_the_rejected_stage_without_leaking_adapter_output() {
        let (events, _) = mpsc::channel(1);
        let reply = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"secret"}});
        let wire = format!("{reply}\n");
        for (method, params, hint) in [
            ("initialize", json!({}), "ACP v1"),
            ("session/new", json!({"mcpServers":[]}), "configuration"),
            (
                "session/new",
                json!({"mcpServers":[{}]}),
                "turn off database tools",
            ),
            ("session/prompt", json!({}), "prompt"),
        ] {
            let mut peer = Peer::new(
                Adapter::default(),
                tokio::io::sink(),
                wire.as_bytes(),
                &events,
            );
            let reason = peer.call(1, method, params).await.unwrap_err();
            assert!(reason.contains(hint) && !reason.contains("secret"));
        }
    }

    #[tokio::test]
    async fn stalled_writes_and_incomplete_frames_time_out() {
        let (events, _) = mpsc::channel(1);
        let (stream, mut remote) = tokio::io::duplex(2);
        let (reader, writer) = tokio::io::split(stream);
        let mut peer = Peer::new(Adapter::default(), writer, BufReader::new(reader), &events);
        peer.io_limit = Duration::from_millis(10);
        remote.write_all(b"{").await.unwrap();
        assert_eq!(peer.read(&mut 100).await, Err(stalled_read_message()));
        assert_eq!(
            peer.write(json!({"id":1})).await,
            Err(stalled_write_message())
        );
    }

    #[tokio::test]
    async fn a_permission_review_can_outlast_the_io_limit() {
        let (events, mut updates) = mpsc::channel(1);
        let permission = json!({"jsonrpc":"2.0","method":"session/request_permission","id":123,"params":{"sessionId":"ours","toolCall":{"title":"Read"},"options":[{"kind":"allow_once","optionId":"once"}]}});
        let reply = json!({"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}});
        let wire = format!("{permission}\n{reply}\n");
        let mut peer = Peer::new(
            Adapter::default(),
            tokio::io::sink(),
            wire.as_bytes(),
            &events,
        );
        peer.io_limit = Duration::from_millis(10);
        let review = async {
            let Some(Event::Permission(request)) = updates.recv().await else {
                panic!("missing permission")
            };
            tokio::time::sleep(Duration::from_millis(30)).await;
            request.answer.send(false).unwrap();
        };
        let (result, ()) = tokio::join!(
            peer.call(4, "session/prompt", json!({"sessionId":"ours"})),
            review
        );
        assert_eq!(result.unwrap()["stopReason"], "end_turn");
    }

    #[tokio::test]
    async fn broken_frames_and_unbounded_replies_are_rejected() {
        let (events, _) = mpsc::channel(1);
        for (line, mut budget) in [
            (b"{}".as_slice(), 100),
            (b"{}\n", 100),
            (b"{\"jsonrpc\":\"2.0\"}\n", 5),
        ] {
            let mut peer = Peer::new(Adapter::default(), tokio::io::sink(), line, &events);
            assert_eq!(peer.read(&mut budget).await, Err(invalid_message()));
        }
    }
}
