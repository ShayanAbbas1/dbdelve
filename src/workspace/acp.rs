//! ACP over stdio. The installed adapter owns authentication, context and
//! tool execution. Dropping the UI receiver stops even a stalled handshake.

mod connector;

use connector::Connector;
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
    pub(super) icon: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    missing: &'static str,
    pub(super) guide: &'static str,
    connector: Option<Connector>,
    pub(super) sign_in_command: &'static str,
    sign_in: &'static str,
}

impl Default for Adapter {
    fn default() -> Self {
        Self::ALL[0]
    }
}

impl Adapter {
    // Only fixed, reviewed launch arguments enter the process. The first
    // entry is the default. No shell or fallback to a different provider.
    pub(super) const ALL: [Self; 5] = [
        Self {
            label: "Codex",
            icon: crate::icons::icon::HARNESS_CODEX,
            program: "codex-acp",
            guide: "https://github.com/agentclientprotocol/codex-acp#installation",
            connector: Some(Connector::new("@agentclientprotocol/codex-acp", "2.18.0")),
            args: &[],
            missing: "DBDelve couldn’t find the Codex connector. Follow the setup steps and check again.",
            sign_in_command: "codex-acp cli login",
            sign_in: "Sign in to Codex in a terminal using the command in Agent setup and privacy, then start a new chat.",
        },
        Self {
            label: "Claude Code",
            icon: crate::icons::icon::HARNESS_CLAUDE,
            program: "claude-agent-acp",
            guide: "https://github.com/agentclientprotocol/claude-agent-acp",
            connector: Some(Connector::new(
                "@agentclientprotocol/claude-agent-acp",
                "0.120.1",
            )),
            args: &[],
            missing: "DBDelve couldn’t find the Claude Code connector. Follow the setup steps and check again.",
            sign_in_command: "claude-agent-acp --cli auth login",
            sign_in: "Sign in to Claude Code in a terminal using the command in Agent setup and privacy, then start a new chat.",
        },
        Self {
            label: "OpenCode",
            icon: crate::icons::icon::HARNESS_OPENCODE,
            program: "opencode",
            guide: "https://opencode.ai/docs/",
            connector: None,
            args: &["acp"],
            missing: "DBDelve couldn’t find OpenCode. Follow the setup steps and check again.",
            sign_in_command: "opencode auth login",
            sign_in: "Run “opencode auth login” in a terminal to connect OpenCode to a provider, then start a new chat.",
        },
        Self {
            label: "Antigravity",
            icon: crate::icons::icon::HARNESS_ANTIGRAVITY,
            program: "agy",
            guide: "https://antigravity.google/docs/cli/overview",
            connector: None,
            args: &["acp", "--process-per-session"],
            missing: "DBDelve couldn’t find the Antigravity CLI. Follow the setup steps and check again.",
            sign_in_command: "agy acp --login",
            sign_in: "Sign in to Antigravity with “agy acp --login” in a terminal, then start a new chat.",
        },
        Self {
            label: "Cursor",
            icon: crate::icons::icon::HARNESS_CURSOR,
            program: "cursor-agent",
            guide: "https://cursor.com/docs/cli/installation",
            connector: None,
            args: &["acp"],
            missing: "DBDelve couldn’t find the Cursor CLI. Follow the setup steps and check again.",
            sign_in_command: "cursor-agent login",
            sign_in: "Sign in to Cursor with “cursor-agent login” in a terminal, then start a new chat.",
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

    // Probing never starts the adapter or the package manager. Resolve the
    // same source again at send time, even if PATH changed in the meantime.
    pub(super) fn available(self) -> Option<Source> {
        let dirs = search_dirs();
        if self.command_in(&dirs).is_ok() {
            Some(Source::External)
        } else {
            self.managed_command(&dirs).ok().map(|_| Source::Managed)
        }
    }

    pub(super) fn is_missing(self, message: &str) -> bool {
        message == self.missing
    }

    fn command_in(self, dirs: &[PathBuf]) -> Reply<Command> {
        let name = format!("{}{}", self.program, env::consts::EXE_SUFFIX);
        let mut command = dirs
            .iter()
            .find_map(|dir| {
                let program = dir.join(&name);
                if executable(&program) {
                    return Some(Command::new(program));
                }
                #[cfg(windows)]
                return self.npm_command(dir, dirs);
                #[cfg(not(windows))]
                None
            })
            .ok_or(self.missing)?;
        command
            .args(self.args)
            .env("PATH", env::join_paths(dirs).map_err(|_| self.missing)?);
        Ok(command)
    }

    // npm creates .cmd wrappers on Windows. Never invoke a shell to run
    // one. Both published connectors declare dist/index.js as their bin.
    #[cfg(any(windows, test))]
    fn npm_command(self, dir: &Path, dirs: &[PathBuf]) -> Option<Command> {
        let package = self.connector?;
        let script = dir
            .join("node_modules")
            .join(package.name)
            .join("dist/index.js");
        if !dir.join(self.program).with_extension("cmd").is_file() || !script.is_file() {
            return None;
        }
        let node = dirs
            .iter()
            .map(|dir| dir.join("node.exe"))
            .find(|path| executable(path))?;
        let mut command = Command::new(node);
        command.arg(script);
        Some(command)
    }

    pub(super) fn label(self) -> &'static str {
        self.label
    }

    fn launch_error(self, kind: std::io::ErrorKind) -> &'static str {
        match kind {
            std::io::ErrorKind::NotFound => self.missing,
            std::io::ErrorKind::PermissionDenied => {
                "DBDelve cannot run the adapter. Check its executable permissions and start a new chat."
            }
            _ => "Could not start the adapter. Check that its command runs in a terminal.",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    External,
    Managed,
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

pub(super) enum Event {
    Text(String),
    Tool(String),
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
        .map_err(|_| "Cannot create a private MCP session.")?;
    Ok(hex::encode(key))
}

pub(super) fn connect(
    adapter: Adapter,
    source: Source,
    mcp: Option<String>,
) -> Result<Connection, &'static str> {
    let (prompts, requests) = mpsc::channel(1);
    let (events, rx) = mpsc::channel(32);
    std::thread::Builder::new()
        .name("acp".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                _ = events.blocking_send(Event::Failed("Could not start the ACP runtime."));
                return;
            };
            runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = events.closed() => {},
                    result = run(adapter, source, mcp, requests, &events) => {
                        if let Err(reason) = result {
                            _ = events.send(Event::Failed(reason)).await;
                        }
                    }
                }
            });
        })
        .map_err(|_| "Could not start the ACP worker.")?;
    Ok(Connection {
        prompts,
        events: rx,
    })
}

const ENDED: &str = "Adapter stopped. Check its installation and sign-in, then start a new chat.";
const INVALID: &str = "Invalid or oversized ACP message.";
const IO_LIMIT: Duration = Duration::from_secs(5 * 60);
const STALLED_READ: &str = "No complete ACP message arrived for five minutes. Start a new chat.";
const STALLED_WRITE: &str =
    "The adapter stopped accepting messages for five minutes. Start a new chat.";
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
    let handle = child.raw_handle().ok_or(ENDED)?;
    // SAFETY: child owns the handle until we wait on it. The borrowed handle
    // lives only for the assignment and the job owns its own handle.
    let process = unsafe { BorrowedHandle::borrow_raw(handle) };
    crate::db::kill_on_close_job(&process).map_err(|_| "Could not supervise the agent process.")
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
        .map_err(|_| "Cannot create a private working directory.")
}

async fn run(
    adapter: Adapter,
    source: Source,
    mcp: Option<String>,
    requests: mpsc::Receiver<String>,
    events: &mpsc::Sender<Event>,
) -> Reply<()> {
    let dir = working_directory()?;
    let cwd = dir.path().canonicalize().map_err(|_| ENDED)?;
    let dirs = search_dirs();
    let mut command = match source {
        Source::External => adapter.command_in(&dirs)?,
        Source::Managed => adapter.managed_command(&dirs)?,
    };
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = command
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| adapter.launch_error(error.kind()))?;
    #[cfg(windows)]
    let _job = process_job(&child)?;
    #[cfg(unix)]
    let _group = Group(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 1)
            .ok_or(ENDED)?,
    );
    let mut peer = Peer::new(
        adapter,
        child.stdin.take().ok_or(ENDED)?,
        BufReader::new(child.stdout.take().ok_or(ENDED)?),
        events,
    );
    peer.converse(&cwd, mcp.as_deref(), requests).await
}

fn session_params(cwd: &std::path::Path, mcp: Option<&str>) -> Reply<Value> {
    let mut servers = vec![];
    if let Some(session) = mcp {
        let exe = std::env::var_os("APPIMAGE")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
            .ok_or(ENDED)?;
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
                let value = value.to_str().ok_or("MCP requires UTF-8 data paths.")?;
                env.push(json!({"name":name,"value":value}));
            }
        }
        servers.push(
            json!({"name":"dbdelve","command":exe.to_str().ok_or(ENDED)?,"args":["mcp"],"env":env}),
        );
    }
    Ok(json!({"cwd":cwd.to_str().ok_or(ENDED)?,"mcpServers":servers}))
}

// Codex ACP can ask for MCP approval with only the tool call ID. Retain
// complete descriptions from this prompt's own session, never a "last tool"
// guess. A changed, repeated or already reviewed ID cannot reuse a grant.
#[derive(Default)]
struct AnnouncedTools(std::collections::HashMap<String, Option<String>>);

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
            tool_details(update, true).filter(|s| s.len() <= 16 * 1024)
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

struct Peer<'a, W, R> {
    adapter: Adapter,
    io_limit: Duration,
    input: W,
    output: R,
    events: &'a mpsc::Sender<Event>,
}

impl<'a, W: AsyncWrite + Unpin, R: AsyncBufRead + Unpin> Peer<'a, W, R> {
    fn new(adapter: Adapter, input: W, output: R, events: &'a mpsc::Sender<Event>) -> Self {
        Self {
            adapter,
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
        let session = timeout(Duration::from_secs(60), async {
            let init = self
                .call(
                    1,
                    "initialize",
                    json!({"protocolVersion":1,"clientCapabilities":{}}),
                )
                .await?;
            if init["protocolVersion"] != 1 {
                return Err("This adapter needs a different ACP protocol version.");
            }
            self.call(2, "session/new", session_params(cwd, mcp)?).await
        })
        .await
        .map_err(|_| "Adapter did not start within a minute. Check its sign-in.")??;
        let session = session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(INVALID)?;
        let mut id = 2;
        while let Some(prompt) = requests.recv().await {
            id += 1;
            let params = json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]});
            let result = self.call(id, "session/prompt", params).await?;
            self.events
                .send(Event::Done(result["stopReason"] == "end_turn"))
                .await
                .map_err(|_| ENDED)?;
        }
        Ok(())
    }

    async fn write(&mut self, msg: Value) -> Reply<()> {
        timeout(
            self.io_limit,
            self.input.write_all(format!("{msg}\n").as_bytes()),
        )
        .await
        .map_err(|_| STALLED_WRITE)?
        .map_err(|_| ENDED)
    }

    async fn read(&mut self, budget: &mut usize) -> Reply<Value> {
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
        .map_err(|_| STALLED_READ)?
        .map_err(|_| ENDED)?;
        if line.is_empty() {
            return Err(ENDED);
        }
        if !line.ends_with(b"\n") {
            return Err(INVALID);
        }
        *budget = budget.checked_sub(line.len()).ok_or(INVALID)?;
        let msg: Value = serde_json::from_slice(&line).map_err(|_| INVALID)?;
        if msg["jsonrpc"] != "2.0" {
            return Err(INVALID);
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
                            Event::Text(update["content"]["text"].as_str().ok_or(INVALID)?.into())
                        }
                        Some("tool_call") => Event::Tool(
                            update["title"]
                                .as_str()
                                .unwrap_or("Tool call")
                                .chars()
                                .take(256)
                                .collect(),
                        ),
                        _ => continue,
                    };
                    self.events.send(event).await.map_err(|_| ENDED)?;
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
                            "initialize" => {
                                "The adapter rejected ACP initialization. Check that it supports ACP v1."
                            }
                            "session/new" if with_mcp => {
                                "The adapter rejected session setup. Check sign-in or start a new chat and turn off database tools."
                            }
                            "session/new" => {
                                "The adapter rejected session setup. Check sign-in and the agent configuration."
                            }
                            _ => {
                                "The agent rejected this prompt. Check your model and usage limits before starting a new chat."
                            }
                        });
                    }
                    return msg.get("result").cloned().ok_or(INVALID);
                }
                _ => {}
            }
        }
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
            .unwrap_or("Allow this request")
            .trim();
        let tool = &params["toolCall"];
        let mcp = params["_meta"]["is_mcp_tool_approval"] == true
            || tool["_meta"]["is_mcp_tool_call"] == true;
        let Some(details) = announced.or_else(|| tool_details(tool, mcp)) else {
            return Ok(None);
        };
        if details.len() > 16 * 1024
            || scope.is_empty()
            || scope.len() > 180
            || scope.contains(char::is_control)
        {
            self.events
                .send(Event::Tool(
                    "Permission denied. The request could not be displayed in full.".into(),
                ))
                .await
                .map_err(|_| ENDED)?;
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
            .map_err(|_| ENDED)?;
        Ok(rx.await.unwrap_or(false).then_some(option))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn windows_npm_launch_uses_only_the_known_entry_point_without_a_shell() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("node.exe");
        std::fs::rename(install_stub(dir.path(), "runtime"), &node).unwrap();
        let dirs = [dir.path().to_owned()];
        for adapter in Adapter::ALL {
            let launch = || adapter.npm_command(dir.path(), &dirs);
            let marker = dir.path().join(adapter.program).with_extension("cmd");
            std::fs::write(marker, "never run this").unwrap();
            assert!(launch().is_none());
            let Some(package) = adapter.connector else {
                continue;
            };
            let script = dir
                .path()
                .join("node_modules")
                .join(package.name)
                .join("dist/index.js");
            std::fs::create_dir_all(script.parent().unwrap()).unwrap();
            std::fs::write(&script, "").unwrap();
            assert!(adapter.npm_command(dir.path(), &[]).is_none());
            let command = launch().unwrap();
            assert_eq!(command.as_std().get_program(), node.as_os_str());
            assert!(command.as_std().get_args().eq([script.as_os_str()]));
        }
    }

    #[test]
    fn picker_launches_the_installed_acp_commands_with_separate_arguments() {
        let expected: [(&str, &str, &[&str]); 5] = [
            ("Codex", "codex-acp", &[]),
            ("Claude Code", "claude-agent-acp", &[]),
            ("OpenCode", "opencode", &["acp"]),
            ("Antigravity", "agy", &["acp", "--process-per-session"]),
            ("Cursor", "cursor-agent", &["acp"]),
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
                if adapter.connector.is_none() {
                    assert!(adapter.sign_in.contains(adapter.sign_in_command));
                } else {
                    assert!(adapter.sign_in.contains("Agent setup and privacy"));
                }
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
        assert_eq!(peer.read(&mut 100).await, Err(STALLED_READ));
        assert_eq!(peer.write(json!({"id":1})).await, Err(STALLED_WRITE));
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
            assert_eq!(peer.read(&mut budget).await, Err(INVALID));
        }
    }
}
