//! Remote-host port forwarding through AWS Systems Manager Session Manager,
//! using the user's installed AWS CLI and Session Manager plugin.
//!
//! Credentials stay with the CLI: this crate never reads, stores or exports
//! them, and neither the CLI's environment nor its raw output is logged or
//! surfaced. Only classified diagnostics reach an [`Error`] or a [`Cleanup`].
//!
//! # Usage
//!
//! ```no_run
//! use ssm_tunnel::{Attempt, Config, Tunnel};
//! use std::time::Duration;
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // First thing in main: this process may be the tunnel's watchdog.
//!     if let Some(code) = ssm_tunnel::dispatch_watchdog() {
//!         std::process::exit(code);
//!     }
//!     let mut config = Config::new("i-0123456789abcdef0");
//!     config.profile = Some("prod".into()); // optional, as are region and paths
//!     let attempt = Attempt::new();
//!     let tunnel = Tunnel::open(&config, "db.internal", 5432, &attempt)?;
//!     let local = tunnel.local_addr()?; // 127.0.0.1:<port the plugin bound>
//!     // ...connect to `local`, verifying TLS against "db.internal"...
//!     attempt.finish()?; // the handshake succeeded: cancelling no longer applies
//!     let cleanup = attempt.observe_cleanup();
//!     drop(tunnel); // the listener and its processes go now
//!     if let Some(report) = cleanup.wait_timeout(Duration::from_secs(10)) {
//!         println!("remote termination: {:?}", report.outcome);
//!     }
//!     Ok(())
//! }
//! ```
//!
//! # Boundary
//!
//! The crate owns tool discovery, CLI invocation with argument vectors,
//! readiness detection, process supervision, cancellation, liveness and
//! remote termination outcomes. The consumer owns its saved settings, the
//! database handshake and TLS identity (the tunnel only hands out a loopback
//! address), retry scheduling and how cleanup notices are presented.
//!
//! # Watchdog
//!
//! Every CLI runs under a small watchdog: this same executable, re-executed
//! with a private environment variable. Its stdin belongs only to the owner,
//! so the owner's exit, however it happens, ends the CLI's whole process group
//! on Unix or closes its kill-on-close Job Object on Windows. A binary must
//! therefore call [`dispatch_watchdog`] before anything else in `main`.
// The examples are about where code goes in `main`, so they spell `main` out.
#![allow(clippy::needless_doctest_main)]
use std::{
    future::Future,
    io::Read,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    process::{Child, Command},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};
mod cleanup;
pub mod dependencies;
mod process;
mod sys;
pub use cleanup::Outcome;
pub use process::dispatch_watchdog;
pub use sys::spawn;

const READY_WITHIN: Duration = Duration::from_secs(30);
const DOCUMENT: &str = "AWS-StartPortForwardingSessionToRemoteHost";
/// The watchdog prints this on stdout once the CLI has exited.
pub(crate) const EXITED: &str = "SSM_TUNNEL_CHILD_EXITED";

/// Why a tunnel could not be opened or used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}
/// The broad reason behind an [`Error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The target, a path, the profile, region, host or port was refused.
    InvalidConfig,
    /// The AWS CLI or Session Manager plugin could not be found.
    ToolNotFound,
    /// The watchdog or CLI could not be started.
    Spawn,
    /// The attempt was cancelled.
    Cancelled,
    /// The session ended before its listener was ready.
    Ended,
    /// No listener became ready within the startup timeout.
    Timeout,
    /// The tunnel's process has exited.
    Closed,
    /// The attempt already opened a tunnel; each open needs its own attempt.
    AttemptInUse,
}
impl Error {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
    /// A sentence fit to show a user. Never contains raw CLI output.
    pub fn message(&self) -> &str {
        &self.message
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {}

/// One Test or Connect: it can be cancelled until it is finished, and it
/// receives the remote termination report of the tunnel it opened. It opens
/// at most one tunnel, so that report is never replaced by another's.
///
/// Clones share state. An attempt is runtime-only and never serialized.
#[derive(Clone, Debug, Default)]
pub struct Attempt(Arc<AttemptState>);
#[derive(Debug, Default)]
struct AttemptState {
    state: AtomicU8,
    cleanup: Arc<Slot>,
    tunnel: Registered,
    used: std::sync::atomic::AtomicBool,
}
/// The process of the tunnel being opened, for `cancel` to stop. Weak, so an
/// attempt never keeps a dropped tunnel's process alive.
#[derive(Default)]
struct Registered(Mutex<Option<std::sync::Weak<Mutex<process::Process>>>>);
impl std::fmt::Debug for Registered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Registered")
    }
}
impl Registered {
    fn lock(&self) -> MutexGuard<'_, Option<std::sync::Weak<Mutex<process::Process>>>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}
impl Drop for AttemptState {
    fn drop(&mut self) {
        // No tunnel can report any more: an observer still waiting gets None.
        self.cleanup.update(|slot| slot.closed = true);
    }
}
impl PartialEq for Attempt {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Attempt {}
impl Attempt {
    // Cancellation and completion can only win while the attempt is opening.
    const OPENING: u8 = 0;
    const CANCELLED: u8 = 1;
    const FINISHED: u8 = 2;

    pub fn new() -> Self {
        Self::default()
    }
    /// Stops startup, or closes a tunnel that is ready but not yet finished:
    /// its processes are told to stop before this returns. Does nothing once
    /// [`Attempt::finish`] has succeeded.
    pub fn cancel(&self) {
        let registered = {
            // The same lock `register` checks under, so a tunnel is either
            // stopped here or refused there.
            let mut tunnel = self.0.tunnel.lock();
            if self
                .0
                .state
                .compare_exchange(
                    Self::OPENING,
                    Self::CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
            tunnel.take()
        };
        if let Some(process) = registered.and_then(|weak| weak.upgrade()) {
            process.lock().unwrap_or_else(|p| p.into_inner()).stop();
        }
    }
    fn claim(&self) -> Result<(), Error> {
        if self.0.used.swap(true, Ordering::AcqRel) {
            Err(Error::new(
                ErrorKind::AttemptInUse,
                "This connection attempt already opened an SSM tunnel; start a new attempt.",
            ))
        } else {
            Ok(())
        }
    }
    fn register(&self, process: &Arc<Mutex<process::Process>>) -> Result<(), Error> {
        let mut tunnel = self.0.tunnel.lock();
        self.check()?;
        *tunnel = Some(Arc::downgrade(process));
        Ok(())
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == Self::CANCELLED
    }
    /// Marks the attempt complete, so a later [`Attempt::cancel`] or a
    /// dropped [`AttemptGuard`] leaves its tunnel open. Fails if it was
    /// cancelled first.
    pub fn finish(&self) -> Result<(), Error> {
        self.0
            .state
            .compare_exchange(
                Self::OPENING,
                Self::FINISHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| {
                self.0.tunnel.lock().take();
            })
            .map_err(|_| Error::new(ErrorKind::Cancelled, "Connection cancelled."))
    }
    fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::new(
                ErrorKind::Cancelled,
                "SSM connection cancelled.",
            ))
        } else {
            Ok(())
        }
    }
    /// A guard that cancels the attempt when dropped.
    pub fn guard(&self) -> AttemptGuard {
        AttemptGuard(self.clone())
    }
    /// The remote termination report of this attempt's tunnel, delivered
    /// once, whether the tunnel was dropped after use, after a failed or
    /// cancelled startup, or before its session ID arrived. Resolves to `None`
    /// when no report can come: nothing was started, or it was taken already.
    pub fn observe_cleanup(&self) -> CleanupWatch {
        CleanupWatch(self.0.cleanup.clone())
    }
    fn report(&self, result: Cleanup) {
        // Kept until observed, even when cleanup beats the observer.
        self.0.cleanup.update(|slot| slot.result = Some(result));
    }
    /// Hands the attempt a report as a tunnel would, for consumers' tests.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn report_cleanup(&self, result: Cleanup) {
        self.report(result);
    }
}
/// Cancels its [`Attempt`] when dropped, unless it was finished first.
pub struct AttemptGuard(Attempt);
impl Drop for AttemptGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug, Default)]
struct Slot {
    state: Mutex<SlotState>,
    ready: Condvar,
}
#[derive(Debug, Default)]
struct SlotState {
    result: Option<Cleanup>,
    closed: bool,
    // Every pending watch of the attempt; the first to look takes the report.
    wakers: Vec<Waker>,
}
impl Slot {
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn update(&self, change: impl FnOnce(&mut SlotState)) {
        let mut state = self.lock();
        change(&mut state);
        let wakers = std::mem::take(&mut state.wakers);
        drop(state);
        self.ready.notify_all();
        for waker in wakers {
            waker.wake();
        }
    }
}

/// Waits for an [`Attempt`]'s remote termination report: block on it, poll
/// it, or `.await` it on any executor (it needs no runtime or reactor).
#[derive(Debug)]
pub struct CleanupWatch(Arc<Slot>);
impl CleanupWatch {
    /// The report, if it has arrived.
    pub fn try_take(&self) -> Option<Cleanup> {
        self.0.lock().result.take()
    }
    /// The report, or `None` once none can come.
    pub fn wait(&self) -> Option<Cleanup> {
        let mut state = self.0.lock();
        loop {
            if let Some(result) = state.result.take() {
                return Some(result);
            }
            if state.closed {
                return None;
            }
            state = self.0.ready.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }
    /// As [`CleanupWatch::wait`], giving up after `timeout`.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<Cleanup> {
        let deadline = Instant::now() + timeout;
        let mut state = self.0.lock();
        loop {
            if let Some(result) = state.result.take() {
                return Some(result);
            }
            let now = Instant::now();
            if state.closed || now >= deadline {
                return None;
            }
            state = self
                .0
                .ready
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}
impl Future for CleanupWatch {
    type Output = Option<Cleanup>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.lock();
        if let Some(result) = state.result.take() {
            Poll::Ready(Some(result))
        } else if state.closed {
            Poll::Ready(None)
        } else {
            if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                state.wakers.push(cx.waker().clone());
            }
            Poll::Pending
        }
    }
}

/// A remote termination result, with what is needed to try again.
///
/// Profile and region are the configured settings, not a verified identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cleanup {
    pub outcome: Outcome,
    pub session: Option<String>,
    pub profile: Option<String>,
    pub region: Option<String>,
    config: Config,
}
impl Cleanup {
    pub fn new(config: &Config, session: Option<String>, outcome: Outcome) -> Self {
        Self {
            outcome,
            session,
            profile: config.profile.clone(),
            region: config.region.clone(),
            config: config.clone(),
        }
    }
    /// Whether [`Cleanup::retry`] can do anything: a session ID is known and
    /// termination is not yet confirmed.
    pub fn can_retry(&self) -> bool {
        self.session.is_some() && !matches!(self.outcome, Outcome::Confirmed | Outcome::MissingId)
    }
    /// Runs `terminate-session` again with the original CLI, profile and
    /// region, through the CLI's normal credential chain. Blocks for at most
    /// about four seconds. Does not update `self`.
    pub fn retry(&self) -> Outcome {
        match &self.session {
            Some(session) => terminate(&self.config, session),
            None => Outcome::MissingId,
        }
    }
}

/// Where to forward through, and with which tools. Only `target` is required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// A managed instance ID: `i-` or `mi-` and 8 or 17 hex digits.
    pub target: String,
    /// Passed as `--profile`; the CLI's default chain when `None`.
    pub profile: Option<String>,
    /// Passed as `--region`; the CLI's configuration when `None`.
    pub region: Option<String>,
    /// An absolute path to `aws`; `PATH` is searched when `None`.
    pub aws_cli: Option<PathBuf>,
    /// An absolute path to `session-manager-plugin`; `PATH` when `None`.
    pub session_manager_plugin: Option<PathBuf>,
    /// How long the plugin has to report its listener. 30 seconds by default.
    pub startup_timeout: Duration,
}
impl Config {
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            profile: None,
            region: None,
            aws_cli: None,
            session_manager_plugin: None,
            startup_timeout: READY_WITHIN,
        }
    }
    pub fn validate(&self) -> Result<(), Error> {
        let invalid = |message: String| Err(Error::new(ErrorKind::InvalidConfig, message));
        let id = self
            .target
            .strip_prefix("i-")
            .or_else(|| self.target.strip_prefix("mi-"));
        if !id.is_some_and(|id| {
            matches!(id.len(), 8 | 17) && id.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return invalid("SSM target must be a managed instance ID (i-… or mi-…).".into());
        }
        for (label, path) in [
            ("AWS CLI", &self.aws_cli),
            ("Session Manager plugin", &self.session_manager_plugin),
        ] {
            if path.as_ref().is_some_and(|p| !p.is_absolute()) {
                return invalid(format!("{label} path must be absolute."));
            }
        }
        if let Some(path) = &self.session_manager_plugin {
            let expected = if cfg!(windows) {
                "session-manager-plugin.exe"
            } else {
                "session-manager-plugin"
            };
            if path.file_name().is_none_or(|name| name != expected) {
                return invalid(format!("Plugin path must name {expected}."));
            }
        }
        for value in [&self.profile, &self.region].into_iter().flatten() {
            if value.is_empty() || value.chars().any(char::is_control) {
                return invalid(
                    "AWS profile and region must be nonempty and contain no control characters."
                        .into(),
                );
            }
        }
        Ok(())
    }
}

fn arguments(config: &Config, host: &str, port: u16) -> Result<Vec<String>, Error> {
    config.validate()?;
    if host.is_empty()
        || host.starts_with('/')
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == ',')
        || port == 0
    {
        return Err(Error::new(
            ErrorKind::InvalidConfig,
            "SSM requires one TCP database host and a nonzero port; Unix sockets and host lists are not supported.",
        ));
    }
    let params = serde_json::json!({"host": [host], "portNumber": [port.to_string()], "localPortNumber": ["0"]});
    let mut args = vec![
        "ssm".into(),
        "start-session".into(),
        "--target".into(),
        config.target.clone(),
        "--document-name".into(),
        DOCUMENT.into(),
        "--parameters".into(),
        params.to_string(),
    ];
    for (flag, value) in [("--profile", &config.profile), ("--region", &config.region)] {
        if let Some(value) = value {
            args.push(flag.into());
            args.push(value.clone());
        }
    }
    Ok(args)
}

fn executable(explicit: Option<&Path>, name: &str) -> Result<PathBuf, Error> {
    let found = if let Some(path) = explicit {
        Some(path.to_owned()).filter(|p| p.is_file())
    } else {
        let file = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.into()
        };
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(&file))
                .find(|p| p.is_file())
        })
    };
    found.ok_or_else(|| Error::new(ErrorKind::ToolNotFound, format!("Could not find {name}. Install it or set its absolute path in the SSM connection settings. Desktop apps may have a different PATH.")))
}
#[cfg(any(windows, test))]
fn windows_plugin_lookup(aws: &Path, plugin: &Path) -> Result<(), Error> {
    // CreateProcess searches the calling application's directory before cwd
    // and PATH. We set cwd to the selected plugin directory below; refuse a
    // different copy next to aws.exe rather than silently running it.
    let invalid = |message: String| Error::new(ErrorKind::InvalidConfig, message);
    let shadow = aws
        .parent()
        .ok_or_else(|| invalid("AWS CLI path has no parent directory.".into()))?
        .join("session-manager-plugin.exe");
    if shadow.exists() {
        let actual = std::fs::canonicalize(shadow).map_err(|e| invalid(e.to_string()))?;
        let selected = std::fs::canonicalize(plugin).map_err(|e| invalid(e.to_string()))?;
        if actual != selected {
            return Err(invalid("Another Session Manager plugin next to the AWS CLI would override the selected plugin. Select that copy or use a different CLI installation.".into()));
        }
    }
    Ok(())
}

fn command(config: &Config, args: &[String]) -> Result<Command, Error> {
    let aws = executable(config.aws_cli.as_deref(), "aws")?;
    let plugin = executable(
        config.session_manager_plugin.as_deref(),
        "session-manager-plugin",
    )?;
    let mut paths = vec![
        plugin
            .parent()
            .expect("resolved executable has a parent")
            .to_owned(),
    ];
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    #[cfg(windows)]
    windows_plugin_lookup(&aws, &plugin)?;
    let mut command = Command::new(aws);
    #[cfg(windows)]
    command.current_dir(plugin.parent().expect("resolved plugin parent"));
    command
        .args(args)
        .env(
            "PATH",
            std::env::join_paths(paths).map_err(|e| Error::new(ErrorKind::Spawn, e.to_string()))?,
        )
        .env("AWS_PAGER", "")
        .env("AWS_CLI_AUTO_PROMPT", "off");
    Ok(command)
}

// Keep the established command environment when possible, but cleanup does
// not require the Session Manager plugin itself.
fn cleanup_command(config: &Config, args: &[String]) -> Result<Command, Error> {
    let mut command = match command(config, args) {
        Ok(command) => command,
        Err(_) => {
            let aws = executable(config.aws_cli.as_deref(), "aws")?;
            let mut command = Command::new(aws);
            command
                .args(args)
                .env("AWS_PAGER", "")
                .env("AWS_CLI_AUTO_PROMPT", "off");
            command
        }
    };
    // --output controls stdout, not errors. Older CLIs ignore this environment setting.
    command.env("AWS_CLI_ERROR_FORMAT", "legacy");
    Ok(command)
}

#[derive(Default)]
struct Output {
    port: Option<u16>,
    session: Option<String>,
    last_diagnostic: Option<String>,
    closed: bool,
    stdout_done: bool,
}
impl Output {
    fn line(&mut self, line: &str, stdout: bool) {
        let line = sys::printable(line);
        if stdout
            && let Some(session) = line.strip_prefix("Starting session with SessionId: ")
            && valid_session_id(session)
        {
            self.session = Some(session.into());
        }
        // The plugin prints this only after net.Listen succeeds. CLI StartSession
        // banners and stderr must not be mistaken for a listening socket.
        if stdout
            && let Some(rest) = line.strip_prefix("Port ")
            && let Some((port, session)) = rest.split_once(" opened for sessionId ")
            && let Ok(port) = port.parse::<u16>()
            && port != 0
            && let Some(session) = session.strip_suffix('.')
            && valid_session_id(session)
        {
            self.port = Some(port);
            self.session = Some(session.into());
        }
        if stdout && (line.starts_with("Exiting session with sessionId:") || line == EXITED) {
            self.closed = true;
        }
        if !line.is_empty() {
            // CLI tracebacks can contain plugin argv, including session tokens.
            // Keep only classified messages; never surface arbitrary CLI output.
            if let Some(message) = diagnostic(&line) {
                self.last_diagnostic = Some(message.into());
            }
        }
    }
    fn reason(&self) -> String {
        self.last_diagnostic.clone().unwrap_or_else(|| {
            "Check the AWS profile, region, instance connectivity, and installed tools.".into()
        })
    }
}
fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b'+' | b'=' | b',')
        })
}
fn diagnostic(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    if lower.contains("sso")
        && (lower.contains("expired") || lower.contains("token") || lower.contains("login"))
    {
        Some(
            "AWS SSO login has expired or is unavailable. Run aws sso login (with --profile for this connection), then retry.",
        )
    } else if lower.contains("accessdenied") || lower.contains("not authorized") {
        Some(
            "Access denied. Check permission to start sessions on this instance and the remote-host forwarding document.",
        )
    } else if lower.contains("targetnotconnected") {
        Some(
            "The SSM target is not connected. Check the target, region, agent, and network access.",
        )
    } else if lower.contains("sessionmanagerplugin is not found")
        || lower.contains("session-manager-plugin: not found")
    {
        Some("Session Manager plugin was not found. Install it or set its absolute path.")
    } else if lower.contains("config profile") || lower.contains("could not be found") {
        Some("The AWS profile could not be loaded. Check the profile in the connection settings.")
    } else if lower.contains("specify a region") {
        Some("Set an AWS region in the connection settings or AWS configuration.")
    } else if lower.contains("expiredtoken")
        || lower.contains("unable to locate credentials")
        || lower.contains("invalidclienttokenid")
    {
        Some("AWS credentials are missing, invalid, or expired. Refresh them and retry.")
    } else if lower.contains("connection to destination port failed") {
        Some(
            "The managed instance could not reach the database. Check its DNS and network access to the database host and port.",
        )
    } else {
        None
    }
}
// Both long-lived sessions and best-effort cleanup must drain both pipes:
// an unread pipe can block the CLI before it exits.
fn capture_output(child: &mut Child) -> Arc<Mutex<Output>> {
    let output = Arc::new(Mutex::new(Output::default()));
    drain(
        child.stdout.take().expect("stdout piped"),
        output.clone(),
        true,
    );
    drain(
        child.stderr.take().expect("stderr piped"),
        output.clone(),
        false,
    );
    output
}

fn drain(reader: impl Read + Send + 'static, output: Arc<Mutex<Output>>, stdout: bool) {
    thread::spawn(move || {
        let mut reader = reader;
        let mut bytes = [0; 1024];
        let mut line = Vec::new();
        let mut oversized = false;
        loop {
            let count = match reader.read(&mut bytes) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &byte in &bytes[..count] {
                if byte == b'\n' {
                    if !oversized {
                        output
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .line(&String::from_utf8_lossy(&line), stdout);
                    }
                    line.clear();
                    oversized = false;
                } else if line.len() < 4096 {
                    line.push(byte);
                } else {
                    oversized = true;
                }
            }
        }
        if !oversized && !line.is_empty() {
            output
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .line(&String::from_utf8_lossy(&line), stdout);
        }
        if stdout {
            output.lock().unwrap_or_else(|p| p.into_inner()).stdout_done = true;
        }
    });
}

// Only the background cleanup waits: closing the local tunnel never waits on
// output readers, including a descendant that keeps stdout open indefinitely.
fn cleanup_session(output: &Mutex<Output>, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let output = output.lock().unwrap_or_else(|p| p.into_inner());
            if output.session.is_some() || output.stdout_done || Instant::now() >= deadline {
                return output.session.clone();
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// An open forward. Dropping it releases the local listener and every process
/// it started at once; remote termination runs afterwards in the background
/// and is reported through the [`Attempt`] it was opened with.
pub struct Tunnel {
    local: SocketAddr,
    process: Arc<Mutex<process::Process>>,
    output: Arc<Mutex<Output>>,
    config: Config,
    attempt: Attempt,
}
impl Tunnel {
    /// Starts a forward to `host:port` as the managed instance resolves it,
    /// blocking until the plugin's loopback listener is ready, the startup
    /// timeout passes, or `attempt` is cancelled.
    pub fn open(config: &Config, host: &str, port: u16, attempt: &Attempt) -> Result<Self, Error> {
        let deadline = Instant::now() + config.startup_timeout;
        attempt.check()?;
        attempt.claim()?;
        let args = arguments(config, host, port)?;
        let mut process = process::Process::spawn(command(config, &args)?).map_err(|e| {
            Error::new(ErrorKind::Spawn, format!("Could not start SSM tunnel: {e}"))
        })?;
        let output = capture_output(process.child.as_mut().unwrap());
        let mut tunnel = Self {
            local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            process: Arc::new(Mutex::new(process)),
            output,
            config: config.clone(),
            attempt: attempt.clone(),
        };
        // Cancelled already: dropping `tunnel` stops it and reports cleanup.
        attempt.register(&tunnel.process)?;
        loop {
            attempt.check()?;
            let running = tunnel
                .process
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .running();
            let (port, closed, reason) = {
                let out = tunnel.output.lock().unwrap_or_else(|p| p.into_inner());
                (out.port, out.closed, out.reason())
            };
            if !running || closed {
                return Err(Error::new(
                    ErrorKind::Ended,
                    format!("SSM session ended before it was ready. {reason}"),
                ));
            }
            if let Some(port) = port {
                attempt.check()?;
                tunnel.local.set_port(port);
                return Ok(tunnel);
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!(
                        "SSM tunnel did not become ready within {} seconds. {reason}",
                        config.startup_timeout.as_secs()
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    /// The loopback address to connect to, while the forwarding process lives
    /// and the attempt is not cancelled. Check before every new socket.
    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        self.attempt.check()?;
        let running = self
            .process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .running();
        let output = self.output.lock().unwrap_or_else(|p| p.into_inner());
        if running && !output.closed {
            Ok(self.local)
        } else {
            Err(Error::new(
                ErrorKind::Closed,
                format!("SSM tunnel closed. {}", output.reason()),
            ))
        }
    }
    /// The last classified CLI or plugin diagnostic, to explain a failure of
    /// the connection made through the tunnel.
    pub fn diagnostic(&self) -> Option<String> {
        self.output
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_diagnostic
            .clone()
    }
}

fn cleanup_response(bytes: &[u8], session: &str) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let text = text.trim();
    let text = text.strip_suffix(EXITED).unwrap_or(text).trim();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    value.get("SessionId").and_then(|id| id.as_str()) == Some(session)
}

// The CLI budget excludes the watchdog's bounded descendant shutdown and pipe drain.
fn cleanup_deadline(command_deadline: Instant, exited: Option<Instant>) -> (Instant, Outcome) {
    match exited.filter(|at| *at <= command_deadline) {
        Some(at) => (at + Duration::from_secs(1), Outcome::Unconfirmed),
        None => (command_deadline, Outcome::Transient),
    }
}

// A timely exit marker can arrive while a pipe reader is still finishing.
fn receive_cleanup_pipe<T>(
    deadline: impl Fn() -> Instant,
    mut receive: impl FnMut(Duration) -> Result<T, std::sync::mpsc::RecvTimeoutError>,
) -> Option<T> {
    loop {
        let until = deadline();
        match receive(until.saturating_duration_since(Instant::now())) {
            Ok(value) => return Some(value),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if deadline() > until => continue,
            Err(_) => return None,
        }
    }
}

fn run_cleanup(command: Command, session: &str, timeout: Duration) -> Outcome {
    let command_deadline = Instant::now() + timeout;
    let exited = Arc::new(Mutex::new(None));
    let Ok(mut process) = process::Process::spawn(command) else {
        return Outcome::Unconfirmed;
    };
    let child = process.child.as_mut().expect("cleanup child");
    let (send, receive) = std::sync::mpsc::channel();
    for (stdout, mut pipe) in [
        (
            true,
            Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
        ),
        (
            false,
            Box::new(child.stderr.take().unwrap()) as Box<dyn Read + Send>,
        ),
    ] {
        let send = send.clone();
        let exited = exited.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 1024];
            let result = loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break Ok(bytes),
                    Ok(count) => {
                        let keep = count.min((16 * 1024 + 1usize).saturating_sub(bytes.len()));
                        bytes.extend_from_slice(&buffer[..keep]);
                        if stdout {
                            let mut exited = exited.lock().unwrap();
                            let marker = EXITED.as_bytes();
                            if exited.is_none()
                                && bytes.windows(marker.len()).any(|part| part == marker)
                            {
                                *exited = Some(Instant::now());
                            }
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => break Err(error),
                }
            };
            let _ = send.send((stdout, result));
        });
    }
    drop(send);
    let success = loop {
        let (deadline, timeout_outcome) =
            cleanup_deadline(command_deadline, *exited.lock().unwrap());
        if Instant::now() >= deadline {
            process.stop();
            return timeout_outcome;
        }
        match process.child.as_mut().unwrap().try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => return Outcome::Unconfirmed,
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for _ in 0..2 {
        match receive_cleanup_pipe(
            || cleanup_deadline(command_deadline, *exited.lock().unwrap()).0,
            |timeout| receive.recv_timeout(timeout),
        ) {
            Some((is_stdout, Ok(bytes))) => {
                if is_stdout {
                    stdout = bytes;
                } else {
                    stderr = bytes;
                }
            }
            _ => return Outcome::Unconfirmed,
        }
    }
    cleanup::classify(success, &stdout, &stderr, session)
}

fn terminate(config: &Config, session: &str) -> Outcome {
    let mut args = vec![
        "ssm".into(),
        "terminate-session".into(),
        "--session-id".into(),
        session.into(),
        "--output".into(),
        "json".into(),
    ];
    for (flag, value) in [("--profile", &config.profile), ("--region", &config.region)] {
        if let Some(value) = value {
            args.push(flag.into());
            args.push(value.clone());
        }
    }
    cleanup_command(config, &args).map_or(Outcome::Unconfirmed, |command| {
        run_cleanup(command, session, Duration::from_secs(3))
    })
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop();
        let output = self.output.clone();
        let config = self.config.clone();
        let attempt = self.attempt.clone();
        thread::spawn(move || {
            let session = cleanup_session(&output, Duration::from_secs(1));
            let outcome = session
                .as_deref()
                .map_or(Outcome::MissingId, |session| terminate(&config, session));
            attempt.report(Cleanup::new(&config, session, outcome));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Config {
        Config::new("i-0123456789abcdef0")
    }
    #[test]
    fn cleanup_waits_for_late_stdout_but_not_indefinitely() {
        let output = Arc::new(Mutex::new(Output::default()));
        let pending = output.clone();
        let reader = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            drain(
                std::io::Cursor::new(b"Starting session with SessionId: late-session"),
                pending,
                true,
            );
        });
        assert_eq!(
            cleanup_session(&output, Duration::from_secs(2)).as_deref(),
            Some("late-session")
        );
        reader.join().unwrap();

        let unread = Mutex::new(Output::default());
        assert_eq!(cleanup_session(&unread, Duration::from_millis(20)), None);
    }

    #[test]
    fn cleanup_returns_on_stdout_eof_before_timeout() {
        let output = Arc::new(Mutex::new(Output::default()));
        drain(std::io::empty(), output.clone(), true);
        let timeout = Duration::from_secs(2);
        let started = Instant::now();
        assert_eq!(cleanup_session(&output, timeout), None);
        assert!(
            started.elapsed() < timeout,
            "EOF must end the wait, not the deadline"
        );
    }

    #[test]
    fn cleanup_completed_before_subscription_is_delivered() {
        for outcome in [Outcome::Unconfirmed, Outcome::Confirmed] {
            let attempt = Attempt::new();
            let mut config = config();
            config.profile = Some("test-profile".into());
            config.region = Some("test-region".into());
            let result = Cleanup::new(&config, Some("test-session".into()), outcome);
            attempt.report(result.clone());
            assert_eq!(attempt.observe_cleanup().try_take().unwrap(), result);
        }
    }

    #[test]
    fn cleanup_watch_resolves_none_once_no_report_can_come() {
        let attempt = Attempt::new();
        let watch = attempt.observe_cleanup();
        assert_eq!(watch.wait_timeout(Duration::from_millis(10)), None);
        let waiter = thread::spawn(move || watch.wait());
        thread::sleep(Duration::from_millis(20));
        drop(attempt);
        assert_eq!(waiter.join().unwrap(), None);
    }

    #[test]
    fn cleanup_watch_wakes_an_awaiting_task() {
        use std::task::Wake;
        struct Flag(std::sync::atomic::AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let attempt = Attempt::new();
        let mut watch = attempt.observe_cleanup();
        let flag = Arc::new(Flag(false.into()));
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut watch).poll(&mut cx).is_pending());
        let result = Cleanup::new(&config(), None, Outcome::MissingId);
        attempt.report(result.clone());
        assert!(flag.0.load(Ordering::SeqCst));
        assert_eq!(
            Pin::new(&mut watch).poll(&mut cx),
            Poll::Ready(Some(result))
        );
    }

    #[test]
    fn retry_needs_a_session_and_an_unconfirmed_outcome() {
        for (session, outcome, expected) in [
            (Some("s-1"), Outcome::Transient, true),
            (Some("s-1"), Outcome::AuthenticationRequired, true),
            (Some("s-1"), Outcome::Unconfirmed, true),
            (Some("s-1"), Outcome::Confirmed, false),
            (Some("s-1"), Outcome::MissingId, false),
            (None, Outcome::Unconfirmed, false),
        ] {
            let result = Cleanup::new(&config(), session.map(Into::into), outcome);
            assert_eq!(result.can_retry(), expected, "{session:?} {outcome:?}");
        }
        assert_eq!(
            Cleanup::new(&config(), None, Outcome::Unconfirmed).retry(),
            Outcome::MissingId
        );
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_process_confirms_only_successful_matching_response() {
        let mut good = Command::new("/bin/sh");
        good.args(["-c", "printf '{\"SessionId\":\"alice-123\"}'"]);
        assert_eq!(
            run_cleanup(good, "alice-123", Duration::from_secs(3)),
            Outcome::Confirmed
        );
        let mut failure = Command::new("/bin/sh");
        failure.args(["-c", "printf '{\"SessionId\":\"alice-123\"}'; exit 1"]);
        assert_ne!(
            run_cleanup(failure, "alice-123", Duration::from_secs(3)),
            Outcome::Confirmed
        );
        let mut hanging = Command::new("/bin/sh");
        hanging.args(["-c", "sleep 60"]);
        assert_eq!(
            run_cleanup(hanging, "alice-123", Duration::from_millis(100)),
            Outcome::Transient
        );
    }
    #[cfg(unix)]
    #[test]
    fn cleanup_classifies_completed_cli_through_watchdog() {
        for (script, expected) in [
            (
                "echo 'An error occurred (AccessDeniedException) when calling the TerminateSession operation: denied' >&2; exit 1",
                Outcome::PermissionDenied,
            ),
            ("printf '{\"SessionId\":\"alice-123\"}'", Outcome::Confirmed),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            assert_eq!(
                run_cleanup(command, "alice-123", Duration::from_secs(10)),
                expected
            );
        }
    }
    #[test]
    fn cleanup_deadline_separates_cli_timeout_from_watchdog_drain() {
        let deadline = Instant::now() + Duration::from_secs(3);
        for exited in [None, Some(deadline + Duration::from_millis(1))] {
            assert_eq!(
                cleanup_deadline(deadline, exited),
                (deadline, Outcome::Transient)
            );
        }
        let exited = deadline - Duration::from_millis(100);
        let (drain, outcome) = cleanup_deadline(deadline, Some(exited));
        assert_eq!(drain, exited + Duration::from_secs(1));
        assert!(drain > deadline);
        assert_eq!(outcome, Outcome::Unconfirmed);
        assert_eq!(
            cleanup_deadline(deadline, Some(deadline)).0,
            deadline + Duration::from_secs(1)
        );
    }
    #[test]
    fn cleanup_pipe_timeout_uses_exit_marker_recorded_during_wait() {
        use std::sync::mpsc::RecvTimeoutError;
        let command_deadline = Instant::now();
        let exited = std::cell::Cell::new(None);
        let result = receive_cleanup_pipe(
            || cleanup_deadline(command_deadline, exited.get()).0,
            |_| {
                if exited.replace(Some(command_deadline)).is_none() {
                    Err(RecvTimeoutError::Timeout)
                } else {
                    Ok("permission denied")
                }
            },
        );
        assert_eq!(result, Some("permission denied"));
    }

    #[test]
    fn cleanup_pins_error_format_with_and_without_plugin() {
        let executable = std::env::current_exe().unwrap();
        for plugin in [
            executable.clone(),
            executable.with_extension("missing-plugin"),
        ] {
            let config = Config {
                aws_cli: Some(executable.clone()),
                session_manager_plugin: Some(plugin),
                ..config()
            };
            let command = cleanup_command(&config, &[]).unwrap();
            assert_eq!(
                command
                    .get_envs()
                    .find(|(key, _)| *key == "AWS_CLI_ERROR_FORMAT")
                    .and_then(|(_, value)| value),
                Some(std::ffi::OsStr::new("legacy"))
            );
        }
    }
    #[test]
    fn cleanup_accepts_only_matching_json_response() {
        let marker = b"{\"SessionId\":\"alice-123\"}\nSSM_TUNNEL_CHILD_EXITED\n";
        assert!(cleanup_response(marker, "alice-123"));
        assert!(!cleanup_response(marker, "other-123"));
        assert!(!cleanup_response(b"{bad}", "alice-123"));
        assert!(!cleanup_response(
            b"{\"SessionId\":\"alice-123\"} trailing",
            "alice-123"
        ));
    }
    #[cfg(unix)]
    #[test]
    fn cleanup_command_does_not_require_plugin() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("ssm-tunnel-cleanup-command-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let aws = directory.join("aws");
        std::fs::write(&aws, "#!/bin/sh\nprintf '{\"SessionId\":\"alice-123\"}'\n").unwrap();
        std::fs::set_permissions(&aws, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = Config {
            aws_cli: Some(aws),
            session_manager_plugin: Some(directory.join("missing-plugin")),
            ..config()
        };
        let command = cleanup_command(&config, &[]).unwrap();
        assert_eq!(
            run_cleanup(command, "alice-123", Duration::from_secs(3)),
            Outcome::Confirmed
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn windows_plugin_override_refuses_a_shadowing_cli_directory() {
        let root =
            std::env::temp_dir().join(format!("ssm-tunnel-plugin-lookup-{}", std::process::id()));
        let cli = root.join("cli");
        let plugins = root.join("plugins");
        std::fs::create_dir_all(&cli).unwrap();
        std::fs::create_dir_all(&plugins).unwrap();
        let chosen = plugins.join("session-manager-plugin.exe");
        let shadow = cli.join("session-manager-plugin.exe");
        std::fs::write(&chosen, b"chosen").unwrap();
        std::fs::write(&shadow, b"different").unwrap();
        assert!(windows_plugin_lookup(&cli.join("aws.exe"), &chosen).is_err());
        assert!(windows_plugin_lookup(&cli.join("aws.exe"), &shadow).is_ok());
        std::fs::remove_file(&shadow).unwrap();
        assert!(windows_plugin_lookup(&cli.join("aws.exe"), &chosen).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parameters_are_json_arguments_not_shell_source() {
        let mut config = config();
        config.profile = Some("a profile;$(echo nope)".into());
        let args = arguments(&config, "db.example.test", 5432).unwrap();
        assert_eq!(args.last().unwrap(), "a profile;$(echo nope)");
        let params: serde_json::Value = serde_json::from_str(&args[7]).unwrap();
        assert_eq!(params["host"][0], "db.example.test");
        assert_eq!(params["localPortNumber"][0], "0");
        assert!(!args.contains(&"--region".to_string()));
    }
    #[test]
    fn refuses_socket_hosts_lists_zero_ports_and_invalid_targets() {
        for host in ["", "/var/run/postgresql", "host1,host2", "host\nname"] {
            assert!(arguments(&config(), host, 5432).is_err());
        }
        assert!(arguments(&config(), "host", 0).is_err());
        for target in ["", "-x", "ecs:cluster", "i-nothex"] {
            assert_eq!(
                Config::new(target).validate().unwrap_err().kind(),
                ErrorKind::InvalidConfig
            );
        }
    }
    #[test]
    fn only_a_valid_stdout_bound_port_is_ready() {
        let mut out = Output::default();
        out.line("Starting session with SessionId: user-123", true);
        out.line("Port 15432 opened for sessionId user-123.", false);
        out.line("Port 0 opened for sessionId user-123.", true);
        out.line("Port 65536 opened for sessionId user-123.", true);
        assert_eq!(out.port, None);
        out.line("Port 15432 opened for sessionId user-123.", true);
        assert_eq!(out.port, Some(15432));
        out.line("Exiting session with sessionId: user-123.", true);
        assert!(out.closed);
    }
    #[test]
    fn ssm_readiness_accepts_role_identity_punctuation() {
        for session in [
            "alice+db-0123456789abcdef0",
            "alice=db-0123456789abcdef0",
            "alice,db-0123456789abcdef0",
            "Alice_1+=,.@-0123456789abcdef0",
        ] {
            let mut out = Output::default();
            out.line(&format!("Starting session with SessionId: {session}"), true);
            assert_eq!(out.session.as_deref(), Some(session));
            assert_eq!(out.port, None);
            let mut out = Output::default();
            let ready = format!("Port 15432 opened for sessionId {session}.");
            out.line(&ready, false);
            assert_eq!(out.port, None);
            out.line(&ready, true);
            assert_eq!(out.port, Some(15432));
            assert_eq!(out.session.as_deref(), Some(session));
        }
    }

    #[test]
    fn ssm_readiness_rejects_malformed_session_ids() {
        for session in ["", "alice db", "alice/db", "alice;db", "alice\"db"] {
            let mut out = Output::default();
            out.line(&format!("Starting session with SessionId: {session}"), true);
            out.line(&format!("Port 15432 opened for sessionId {session}."), true);
            assert_eq!(out.session, None);
            assert_eq!(out.port, None);
        }
        assert!(!valid_session_id(&"a".repeat(201)));
    }

    #[test]
    fn watchdog_exit_invalidates_readiness_before_cleanup_finishes() {
        let mut out = Output::default();
        out.line("Port 15432 opened for sessionId test-session.", true);
        out.line(EXITED, true);
        assert!(out.closed);
    }

    #[test]
    fn cli_traceback_cannot_expose_session_tokens() {
        let mut out = Output::default();
        out.line(
            "CalledProcessError: command ['plugin', 'SECRET_TOKEN'] failed",
            false,
        );
        assert!(!out.reason().contains("SECRET_TOKEN"));
        out.line("Error loading SSO Token: expired", false);
        assert!(out.reason().contains("aws sso login"));
    }
    #[test]
    fn cancelled_attempt_spawns_nothing() {
        let attempt = Attempt::new();
        attempt.cancel();
        let error = Tunnel::open(&config(), "host", 5432, &attempt)
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::Cancelled);
        assert!(error.message().contains("cancelled"));
    }
    #[test]
    fn dropping_attempt_owner_cancels_its_worker() {
        let attempt = Attempt::new();
        let owner = attempt.guard();
        assert!(!attempt.is_cancelled());
        drop(owner);
        assert!(attempt.is_cancelled());
    }
}

#[cfg(all(test, unix, any(target_os = "macos", target_env = "gnu")))]
fn fake_cli() -> Option<i32> {
    use std::io::Write;
    let role = std::env::var("SSM_TUNNEL_TEST_ROLE").ok()?;
    let record = |text: String| {
        if let Ok(path) = std::env::var("SSM_TUNNEL_TEST_LOG")
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "{} {text}", std::process::id());
        }
    };
    record(format!("role={role}"));
    if role == "cli" {
        return Some(
            Command::new(std::env::current_exe().unwrap())
                .env("SSM_TUNNEL_TEST_ROLE", "plugin")
                .status()
                .unwrap()
                .code()
                .unwrap_or(1),
        );
    }
    let behavior = std::env::var("SSM_TUNNEL_TEST_BEHAVIOR").unwrap();
    if behavior == "fail" {
        let _ = writeln!(std::io::stderr(), "TargetNotConnected");
        return Some(1);
    }
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    record(format!("bound {port} behavior={behavior}"));
    if behavior != "hang" {
        let _ = writeln!(
            std::io::stdout(),
            "Port {port} opened for sessionId test-session."
        );
        let _ = std::io::stdout().flush();
    }
    if behavior == "exit" {
        // Long enough for a loaded runner to read readiness before the exit.
        thread::sleep(Duration::from_millis(1000));
        return Some(1);
    }
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        record(format!("accepted {:?}", stream.peer_addr()));
        record(format!("write {:?}", stream.write_all(b"ssm-test")));
    }
    Some(0)
}

#[cfg(all(test, unix, any(target_os = "macos", target_env = "gnu")))]
mod lifecycle_tests {
    use super::*;
    use std::{fs, net::TcpStream, os::unix::fs::PermissionsExt};
    struct Fixture {
        root: PathBuf,
        config: Config,
        attempt: Attempt,
    }
    impl Fixture {
        fn open(&self) -> Tunnel {
            Tunnel::open(&self.config, "db.example", 5432, &self.attempt).unwrap_or_else(|error| {
                panic!(
                    "{error}; fake log: {:?}",
                    fs::read_to_string(self.root.join("test.log"))
                )
            })
        }
        fn new(behavior: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "ssm tunnel {} {} {}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&root).unwrap();
            let aws = root.join("aws");
            let executable = std::env::current_exe().unwrap();
            let quoted = executable.to_str().unwrap().replace('\'', "'\\''");
            let log = root.join("test.log").display().to_string();
            fs::write(&aws, format!("#!/bin/sh\nif [ \"$2\" = terminate-session ]; then exit 0; fi\nexport SSM_TUNNEL_TEST_ROLE=cli SSM_TUNNEL_TEST_BEHAVIOR={behavior}\nexport SSM_TUNNEL_TEST_LOG='{log}'\nexec '{quoted}'\n")).unwrap();
            fs::set_permissions(&aws, fs::Permissions::from_mode(0o700)).unwrap();
            let plugin = root.join("session-manager-plugin");
            fs::write(&plugin, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&plugin, fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                root,
                config: Config {
                    aws_cli: Some(aws),
                    session_manager_plugin: Some(plugin),
                    ..Config::new("i-0123456789abcdef0")
                },
                attempt: Attempt::new(),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn cleanup_result(watch: CleanupWatch) -> Cleanup {
        watch
            .wait_timeout(Duration::from_secs(5))
            .expect("cleanup result was never delivered")
    }
    #[test]
    fn ready_tunnel_dials_and_drop_releases_port() {
        let fixture = Fixture::new("ready");
        let tunnel = fixture.open();
        let address = tunnel.local_addr().unwrap();
        assert!(address.ip().is_loopback());
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut response = [0; 8];
        if let Err(error) = stream.read_exact(&mut response) {
            thread::sleep(Duration::from_millis(50));
            panic!(
                "read failed {error}; address={address}; diag={:?}",
                fs::read_to_string(fixture.root.join("test.log"))
            );
        }
        assert_eq!(&response, b"ssm-test");
        drop(stream);
        drop(tunnel);
        let deadline = Instant::now() + Duration::from_secs(3);
        while TcpStream::connect(address).is_ok() {
            assert!(Instant::now() < deadline, "listener survived drop");
            thread::sleep(Duration::from_millis(20));
        }
    }
    #[test]
    fn cleanup_recovers_session_id_parsed_after_drop() {
        let fixture = Fixture::new("ready");
        let mut tunnel = fixture.open();
        // Hold the reader's result until after Drop, as when stdout is buffered
        // but its drain thread has not yet been scheduled.
        let output = Arc::new(Mutex::new(Output::default()));
        tunnel.output = output.clone();
        fs::write(
            fixture.config.aws_cli.as_ref().unwrap(),
            "#!/bin/sh\nprintf '{\"SessionId\":\"late-session\"}'\n",
        )
        .unwrap();
        let receiver = fixture.attempt.observe_cleanup();
        drop(tunnel);
        // Reaching here before providing output proves local Drop did not wait.
        output
            .lock()
            .unwrap()
            .line("Starting session with SessionId: late-session", true);
        let result = cleanup_result(receiver);
        assert_eq!(result.outcome, Outcome::Confirmed);
        assert_eq!(result.session.as_deref(), Some("late-session"));
    }

    #[test]
    fn cleanup_result_waits_for_last_tunnel_owner() {
        let fixture = Fixture::new("ready");
        let tunnel = Arc::new(fixture.open());
        let last = tunnel.clone();
        let receiver = fixture.attempt.observe_cleanup();
        drop(tunnel);
        assert_eq!(receiver.try_take(), None);
        drop(last);
        let result = cleanup_result(receiver);
        assert_eq!(
            result.outcome,
            Outcome::Unconfirmed,
            "fake CLI returns no JSON"
        );
        assert!(result.session.is_some());
    }

    #[test]
    fn cleanup_success_reports_the_original_session_and_configuration() {
        let mut fixture = Fixture::new("ready");
        fixture.config.profile = Some("test-profile".into());
        fixture.config.region = Some("test-region".into());
        let tunnel = fixture.open();
        fs::write(
            fixture.config.aws_cli.as_ref().unwrap(),
            "#!/bin/sh\nprintf '{\"SessionId\":\"test-session\"}'\n",
        )
        .unwrap();
        let receiver = fixture.attempt.observe_cleanup();
        drop(tunnel);
        assert_eq!(
            cleanup_result(receiver),
            Cleanup::new(
                &fixture.config,
                Some("test-session".into()),
                Outcome::Confirmed
            )
        );
    }

    #[test]
    fn cleanup_timeout_does_not_hold_the_local_listener_open() {
        let fixture = Fixture::new("ready");
        let tunnel = fixture.open();
        let address = tunnel.local_addr().unwrap();
        fs::write(
            fixture.config.aws_cli.as_ref().unwrap(),
            "#!/bin/sh\nsleep 60\n",
        )
        .unwrap();
        let receiver = fixture.attempt.observe_cleanup();
        let started = Instant::now();
        drop(tunnel);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "drop waited for AWS"
        );
        while TcpStream::connect(address).is_ok() {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "listener waited for AWS timeout"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            receiver.try_take(),
            None,
            "remote termination should still be waiting after the local listener closes"
        );
        let result = cleanup_result(receiver);
        assert_eq!(result.outcome, Outcome::Transient);
        assert!(result.can_retry());
    }

    #[test]
    fn cleanup_without_a_session_id_reports_uncertainty() {
        let mut fixture = Fixture::new("hang");
        fixture.config.startup_timeout = Duration::from_millis(100);
        let receiver = fixture.attempt.observe_cleanup();
        let error = Tunnel::open(&fixture.config, "db.example", 5432, &fixture.attempt)
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::Timeout);
        let result = cleanup_result(receiver);
        assert_eq!(result.outcome, Outcome::MissingId);
        assert!(result.session.is_none());
        assert!(!result.can_retry());
    }

    #[test]
    fn plugin_exit_is_not_a_live_tunnel() {
        let fixture = Fixture::new("exit");
        let tunnel = fixture.open();
        let deadline = Instant::now() + Duration::from_secs(3);
        while tunnel.local_addr().is_ok() {
            assert!(Instant::now() < deadline, "dead plugin reported live");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(tunnel.local_addr().unwrap_err().kind(), ErrorKind::Closed);
    }
    #[test]
    fn timeout_and_cancellation_end_startup() {
        let mut fixture = Fixture::new("hang");
        fixture.config.startup_timeout = Duration::from_millis(100);
        let error = Tunnel::open(&fixture.config, "db.example", 5432, &fixture.attempt)
            .err()
            .unwrap();
        assert!(error.message().contains("did not become ready"));
        fixture.config.startup_timeout = READY_WITHIN;
        let attempt = Attempt::new();
        let worker = {
            let (config, attempt) = (fixture.config.clone(), attempt.clone());
            thread::spawn(move || Tunnel::open(&config, "db.example", 5432, &attempt))
        };
        thread::sleep(Duration::from_millis(100));
        attempt.cancel();
        let error = worker.join().unwrap().err().unwrap();
        assert_eq!(error.kind(), ErrorKind::Cancelled);
    }
    #[test]
    fn cancellation_after_readiness_closes_the_tunnel() {
        let fixture = Fixture::new("ready");
        let tunnel = fixture.open();
        let address = tunnel.local_addr().unwrap();
        fixture.attempt.cancel();
        assert_eq!(
            tunnel.local_addr().unwrap_err().kind(),
            ErrorKind::Cancelled
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while TcpStream::connect(address).is_ok() {
            assert!(Instant::now() < deadline, "listener survived cancellation");
            thread::sleep(Duration::from_millis(20));
        }
    }
    #[test]
    fn cancel_has_stopped_the_watchdog_when_it_returns() {
        let fixture = Fixture::new("ready");
        let tunnel = fixture.open();
        fixture.attempt.cancel();
        let process = tunnel.process.lock().unwrap();
        assert!(
            process.child.as_ref().unwrap().stdin.is_none(),
            "cancel returned with the watchdog's stdin still open"
        );
    }
    #[test]
    fn an_attempt_opens_one_tunnel_so_its_report_cannot_be_replaced() {
        let fixture = Fixture::new("ready");
        let tunnel = fixture.open();
        let error = Tunnel::open(&fixture.config, "db.example", 5432, &fixture.attempt)
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::AttemptInUse);
        assert!(tunnel.local_addr().is_ok(), "the first tunnel is untouched");
        drop(tunnel);
        thread::sleep(Duration::from_secs(2)); // the report lands unobserved
        let watch = fixture.attempt.observe_cleanup();
        let report = watch.wait_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(report.session.as_deref(), Some("test-session"));
    }
    #[test]
    fn finishing_attempt_keeps_established_tunnel_alive() {
        let fixture = Fixture::new("ready");
        let guard = fixture.attempt.guard();
        let tunnel = fixture.open();
        fixture.attempt.finish().unwrap();
        drop(guard);
        assert!(!fixture.attempt.is_cancelled());
        assert!(tunnel.local_addr().is_ok());
    }
    #[test]
    fn cancelling_one_attempt_leaves_another_tunnel_with_the_same_settings_open() {
        let connect = Fixture::new("ready");
        let established = connect.open();
        connect.attempt.finish().unwrap();
        let test = Attempt::new();
        let guard = test.guard();
        let probe = Tunnel::open(&connect.config, "db.example", 5432, &test).unwrap();
        let probed = probe.local_addr().unwrap();
        drop(guard);
        let deadline = Instant::now() + Duration::from_secs(3);
        while TcpStream::connect(probed).is_ok() {
            assert!(Instant::now() < deadline, "cancelled test survived");
            thread::sleep(Duration::from_millis(20));
        }
        let address = established.local_addr().unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut response = [0; 8];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"ssm-test");
    }
}
