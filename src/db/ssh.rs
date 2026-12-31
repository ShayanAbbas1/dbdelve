//! A local port forward over the system `ssh` binary, or a private stream to a
//! Unix socket on the SSH host over the same binary's stdio.
//!
//! The binary rather than an SSH library, because it brings `~/.ssh/config`
//! (aliases, `ProxyJump`, `IdentityFile`, `User`), ssh-agent, agent-backed
//! keys and hardware keys along with it. An engine dials [`Tunnel::dial`] and
//! keeps the server's own name for TLS.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{DbError, SshTunnel, plain_error};

mod askpass;

pub use askpass::askpass;
use askpass::{Answered, Askpass, Secrets};

/// Long enough for a hardware key waiting on a touch.
const READY_WITHIN: Duration = Duration::from_secs(30);

/// Attempts at a local port, for when something else takes the one we picked
/// between releasing it and ssh binding it.
const ATTEMPTS: usize = 3;

/// Lines of what ssh said that are kept, and how many of the last an error
/// shows. Its error is the last thing it says; a banner comes first.
const KEPT_LINES: usize = 20;
const SHOWN_LINES: usize = 3;

/// The longest line read whole; a longer one arrives in pieces.
pub(super) const LINE_LIMIT: usize = 1024;

/// What `-v` prints once every forward is bound, `ExitOnForwardFailure`
/// having exited ssh before this for any that could not be. "Local forwarding
/// listening" alone is not enough: ssh prints it before it binds.
const SESSION_STARTED: &str = "debug1: Entering interactive session.";

/// What `-v` prints when the SSH host will take a key ssh offered, before ssh
/// has to sign with it.
const KEY_ACCEPTED: &str = "debug1: Server accepts key: ";

/// What ssh prints, per connection, when the SSH host could not reach the
/// forward's target.
const OPEN_FAILED: &str = "open failed: ";

/// How long an engine's failed connect waits for ssh to say why.
const EXPLAINED_WITHIN: Duration = Duration::from_millis(500);

/// What `-v` prints once ssh has logged in and sent the remote command. Not
/// `SESSION_STARTED`: a `ProxyJump` hop prints that before the last login.
const COMMAND_SENT: &str = "debug1: Sending command: ";

/// How long a dropped bridge's ssh has to deliver what the driver last wrote
/// and exit before it is killed.
const CLOSED_WITHIN: Duration = Duration::from_secs(5);

const RUN_AS_NEEDS_A_SOCKET: &str =
    "Run as needs Host to be the socket directory on the SSH host, such as /var/run/postgresql.";

/// A running `ssh -L`. Dropping it ends ssh and returns once it has exited.
pub struct Tunnel {
    local: SocketAddr,
    host: String,
    said: Arc<Mutex<Said>>,
    /// Behind a mutex so a dial can ask whether ssh is still running.
    process: Mutex<Child>,
    /// Created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so the OS ends ssh
    /// when this handle closes, however DBDelve exits.
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

/// What the stderr drain has read.
#[derive(Default)]
struct Said {
    /// What a person might need, newest last: no `-v` debug output, and none
    /// of the chatter `chatter` names.
    lines: VecDeque<String>,
    /// Must survive log truncation: ssh continues even when it cannot save a key.
    host_key_error: Option<String>,
    /// ssh has set our forward's listener up.
    listening: bool,
    /// ... and gone on to the session, so it is bound.
    ready: bool,
    /// The SSH host accepted a key, so a refusal after it came from a key ssh
    /// could not use, one with a passphrase most likely.
    key_accepted: bool,
    /// A line read so far whose newline has not arrived.
    unfinished: String,
}

impl Tunnel {
    /// Forward a local port to `target_host:target_port` as seen from the SSH
    /// host.
    pub fn open(ssh: &SshTunnel, target_host: &str, target_port: u16) -> Result<Self, DbError> {
        let started = Instant::now();
        tracing::debug!(ssh_host = ssh.host, "opening ssh tunnel");
        let opened = Self::opened(ssh, target_host, target_port);
        let elapsed = started.elapsed();
        match opened {
            Ok(tunnel) => {
                tracing::info!(?elapsed, "ssh tunnel up");
                Ok(tunnel)
            }
            Err((kind, error)) => {
                tracing::warn!(kind, ?elapsed, "ssh tunnel failed");
                tracing::debug!("ssh tunnel failed: {}", error.message);
                Err(error)
            }
        }
    }

    /// A failure comes with its kind, for the log, which may not say what ssh
    /// said or where it was going.
    fn opened(
        ssh: &SshTunnel,
        target_host: &str,
        target_port: u16,
    ) -> Result<Self, (&'static str, DbError)> {
        let mut attempt = 1;
        loop {
            let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .and_then(|listener| listener.local_addr())
                .map_err(|error| {
                    (
                        "local port",
                        plain_error(format!(
                            "Could not reserve a local port for the SSH tunnel: {error}"
                        )),
                    )
                })?
                .port();
            let (args, resolved) = configured(
                ssh,
                ssh_args(ssh, port, target_host, target_port)
                    .map_err(|error| ("arguments", error))?,
            );
            let askpass =
                askpass_for(ssh, resolved.as_deref()).map_err(|error| ("askpass", error))?;

            let local = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let mut tunnel = spawn(local, &ssh.host, &args, askpass.as_ref()).map_err(|error| {
                match error.kind() {
                    io::ErrorKind::NotFound => ("no ssh", no_ssh()),
                    _ => (
                        "spawn",
                        plain_error(format!("Could not start ssh: {error}")),
                    ),
                }
            })?;
            let process = tunnel
                .process
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let draining = drain(
                process.stderr.take().expect("stderr is piped"),
                tunnel.said.clone(),
                Some(port),
            );

            match wait_ready(process, &tunnel.said) {
                Ready::Listening => return Ok(tunnel),
                Ready::HostKeyNotSaved(message) => {
                    return Err((
                        "host key not saved",
                        plain_error(format!("SSH tunnel through {} failed: {message}", ssh.host)),
                    ));
                }
                Ready::Exited(status) => {
                    drained(draining, &tunnel.said);
                    let said = tunnel.shown();
                    if our_port_was_taken(&said, port) && attempt < ATTEMPTS {
                        attempt += 1;
                        continue;
                    }
                    let hint =
                        login_hint(ssh, &tunnel.said(), askpass.as_ref().map(Askpass::answered));
                    return Err((
                        "ssh exited",
                        hinted(failure(&ssh.host, status, &said), hint),
                    ));
                }
                Ready::TimedOut => {
                    return Err((
                        "timed out",
                        plain_error(format!(
                            "SSH tunnel through {} did not come up within {} seconds.",
                            ssh.host,
                            READY_WITHIN.as_secs()
                        )),
                    ));
                }
            }
        }
    }

    /// The address to dial, once ssh is known to still be running: a freed
    /// port is one anything local could have bound since.
    pub fn dial(&self) -> Result<SocketAddr, DbError> {
        let running = matches!(
            self.process
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .try_wait(),
            Ok(None)
        );
        if running {
            return Ok(self.local);
        }
        tracing::warn!("ssh tunnel found closed");
        let said = self.shown();
        Err(plain_error(if said.is_empty() {
            format!("SSH tunnel through {} closed.", self.host)
        } else {
            format!("SSH tunnel through {} closed: {said}", self.host)
        }))
    }

    /// `error`, from an engine that dialled through this tunnel, with ssh's
    /// reason appended when the SSH host could not reach the server. Without
    /// it the engine can only say that the connection closed.
    pub fn explain(&self, mut error: DbError) -> DbError {
        let deadline = Instant::now() + EXPLAINED_WITHIN;
        loop {
            let reason = self.said().lines.iter().rev().find_map(|line| {
                line.split_once(OPEN_FAILED)
                    .map(|(_, reason)| reason.to_owned())
            });
            if let Some(reason) = reason {
                error.message = format!(
                    "{}\nSSH tunnel through {}: {OPEN_FAILED}{reason}",
                    error.message, self.host
                );
                return error;
            }
            if Instant::now() >= deadline {
                return error;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn said(&self) -> MutexGuard<'_, Said> {
        self.said
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn shown(&self) -> String {
        self.said().shown()
    }
}

impl Said {
    /// The last few lines ssh said, for an error.
    fn shown(&self) -> String {
        let skip = self.lines.len().saturating_sub(SHOWN_LINES);
        self.lines
            .iter()
            .skip(skip)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        tracing::info!("ssh tunnel down");
        let process = self
            .process
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Closing the watchdog's stdin is the same teardown a crash gets.
        #[cfg(unix)]
        drop(process.stdin.take());
        #[cfg(windows)]
        let _ = process.kill();
        let _ = process.wait();
    }
}

/// A Unix socket on the SSH host, reached through a fresh ssh per connection
/// whose stdio is the stream, never through a local listener: when the server
/// trusts whoever opens the socket (peer authentication), a port anyone on
/// this machine could dial would hand them that login.
///
/// ponytail: one ssh login per connection (the session, the side session,
/// sizes, every cancel), since `ControlMaster=no`. Upgrade: a DBDelve-owned
/// master (`-M -S <private path> -o ControlPersist=no`, watched like a
/// tunnel) the bridges multiplex over; Windows' OpenSSH cannot multiplex.
pub struct SocketBridge {
    ssh: SshTunnel,
    /// Before `configured`, which runs again for every session: the
    /// configuration it reads can change between them, and the login a
    /// password is for, and the hops checked, must be the session's own.
    args: Vec<String>,
}

/// One bridged connection's ssh. Dropping it lets ssh deliver what the driver
/// last wrote, then ends it.
pub struct Bridged {
    host: String,
    said: Arc<Mutex<Said>>,
    draining: JoinHandle<()>,
    /// Taken by `Drop`, which hands it to a thread of its own.
    process: Option<Process>,
}

/// Ended and waited for on drop.
struct Process {
    child: Child,
    /// The write end of the watchdog's pipe, which only DBDelve holds.
    #[cfg(unix)]
    watchdog: Option<io::PipeWriter>,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

impl SocketBridge {
    /// Checks everything and asks `ssh -G` once; runs nothing until
    /// [`Self::connect`].
    pub fn new(ssh: &SshTunnel, socket: &str) -> Result<Self, DbError> {
        Ok(Self {
            ssh: ssh.clone(),
            args: bridge_args(ssh, socket)?,
        })
    }

    /// A new ssh session to the socket, once it has logged in, and the
    /// driver's end of it.
    pub fn connect(&self) -> Result<(TcpStream, Bridged), DbError> {
        let started = Instant::now();
        tracing::debug!(ssh_host = self.ssh.host, "opening ssh bridge");
        let opened = self.connected();
        let elapsed = started.elapsed();
        match opened {
            Ok(bridge) => {
                tracing::info!(?elapsed, "ssh bridge up");
                Ok(bridge)
            }
            Err((kind, error)) => {
                tracing::warn!(kind, ?elapsed, "ssh bridge failed");
                tracing::debug!("ssh bridge failed: {}", error.message);
                Err(error)
            }
        }
    }

    /// A failure comes with its kind, for the log, which may not say what ssh
    /// said, where it was going or who it ran as.
    fn connected(&self) -> Result<(TcpStream, Bridged), (&'static str, DbError)> {
        let host = &self.ssh.host;
        let (args, resolved) = configured(&self.ssh, self.args.clone());
        let askpass =
            askpass_for(&self.ssh, resolved.as_deref()).map_err(|error| ("askpass", error))?;
        let mut process =
            spawn_bridge(&args, askpass.as_ref()).map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => ("no ssh", no_ssh()),
                _ => (
                    "spawn",
                    plain_error(format!("Could not start ssh: {error}")),
                ),
            })?;
        let said = Arc::<Mutex<Said>>::default();
        let draining = drain(
            process.child.stderr.take().expect("stderr is piped"),
            said.clone(),
            None,
        );
        match wait_ready(&mut process.child, &said) {
            Ready::Listening => {}
            Ready::HostKeyNotSaved(message) => {
                return Err((
                    "host key",
                    plain_error(format!("SSH bridge through {host} failed: {message}")),
                ));
            }
            Ready::Exited(status) => {
                drained(draining, &said);
                let said = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // The watchdog shell's "command not found". Once the command
                // is sent, a 127 is the SSH host's: no socat, or no sudo.
                if cfg!(unix) && status.code() == Some(127) && !said.ready {
                    return Err(("no ssh", no_ssh()));
                }
                let failed = plain_error(if said.lines.is_empty() {
                    format!("SSH bridge through {host} failed: ssh exited ({status}).")
                } else {
                    format!("SSH bridge through {host} failed: {}", said.shown())
                });
                let hint = login_hint(&self.ssh, &said, askpass.as_ref().map(Askpass::answered));
                return Err(("ssh exited", hinted(failed, hint)));
            }
            Ready::TimedOut => {
                return Err((
                    "timed out",
                    plain_error(format!(
                        "SSH bridge through {host} did not come up within {} seconds.",
                        READY_WITHIN.as_secs()
                    )),
                ));
            }
        }

        let unopened = |error: io::Error| {
            (
                "socket pair",
                plain_error(format!(
                    "Could not open a stream for the SSH bridge: {error}"
                )),
            )
        };
        let driver = piped_to(&mut process.child).map_err(unopened)?;
        Ok((
            driver,
            Bridged {
                host: host.clone(),
                said,
                draining,
                process: Some(process),
            },
        ))
    }
}

impl Bridged {
    /// `error`, from an engine whose connect through this bridge failed, with
    /// what ssh last said once it has exited: sudo's or socat's reason arrives
    /// there, and the engine can only say that the connection closed.
    pub fn explain(&self, mut error: DbError) -> DbError {
        let deadline = Instant::now() + EXPLAINED_WITHIN;
        while !self.draining.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let said = self
            .said
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shown();
        if self.draining.is_finished() && !said.is_empty() {
            error.message = format!(
                "{}\nSSH bridge through {}: {said}",
                error.message, self.host
            );
        }
        error
    }
}

impl Drop for Bridged {
    fn drop(&mut self) {
        // Not killed at once: a cancel request or a Terminate may still be on
        // its way through ssh, which exits by itself once the driver's end has
        // closed and socat has delivered it.
        let Some(mut process) = self.process.take() else {
            return;
        };
        thread::spawn(move || {
            let deadline = Instant::now() + CLOSED_WITHIN;
            while matches!(process.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        });
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Closing the watchdog's pipe is the same teardown a crash gets.
        #[cfg(unix)]
        drop(self.watchdog.take());
        #[cfg(windows)]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `ssh.run_as`, when it says something.
fn run_as(ssh: &SshTunnel) -> Option<&str> {
    ssh.run_as.as_deref().filter(|user| !user.is_empty())
}

/// Why `ssh` cannot bridge to `socket`, if it cannot. Both reach the remote
/// command, which the SSH host's login shell parses and whose `:`, `,` and `!`
/// socat parses again, so they are checked rather than quoted.
///
/// ponytail: a path outside these characters (a space, a comma) is refused.
/// Quoting for both the remote shell and socat's address grammar is the
/// upgrade, if anyone needs one.
pub(super) fn socket_bridge_error(ssh: &SshTunnel, socket: &str) -> Option<String> {
    if let Some(user) = run_as(ssh)
        && (user.starts_with('-')
            || !user
                .chars()
                .all(|char| char.is_ascii_alphanumeric() || "._-".contains(char)))
    {
        return Some(format!(
            "Run as {user} must be a user name of letters, digits, '.', '_' and '-', \
             not starting with '-'."
        ));
    }
    if !socket.starts_with('/')
        || !socket
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || "._-/".contains(char))
    {
        return Some(format!(
            "Unix socket {socket} must be an absolute path of letters, digits, '.', '_', '-' and '/'."
        ));
    }
    None
}

/// The message a forward refuses Run as with, for a caller to refuse it first.
pub(super) fn run_as_needs_a_socket(ssh: &SshTunnel) -> Option<String> {
    run_as(ssh).map(|_| RUN_AS_NEEDS_A_SOCKET.to_owned())
}

/// ssh's arguments for a bridge, bar the program name and what `configured`
/// adds.
fn bridge_args(ssh: &SshTunnel, socket: &str) -> Result<Vec<String>, DbError> {
    if let Some(error) = socket_bridge_error(ssh, socket) {
        return Err(plain_error(error));
    }
    // No escape character: stdin is the driver's bytes.
    let mut args = session_args(ssh, ["-e".to_owned(), "none".to_owned()])?;
    let open = format!("socat STDIO UNIX-CONNECT:{socket}");
    args.push(match run_as(ssh) {
        // -n: with no terminal on the SSH host, a sudo that wants a password
        // fails saying so rather than waiting for one nobody can type.
        Some(user) => format!("sudo -n -u {user} {open}"),
        None => open,
    });
    Ok(args)
}

/// Two connected loopback sockets, for a stream between the driver and ssh's
/// stdio: Windows cannot hand a child a socket as stdio, so this is the same
/// everywhere. The listener lives until its own connect is accepted, and
/// drops whatever else connects first.
fn socket_pair() -> io::Result<(TcpStream, TcpStream)> {
    paired_through(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?)
}

/// The driver's end of a socket pair whose other end is copied to `child`'s
/// stdin and from its stdout.
fn piped_to(child: &mut Child) -> io::Result<TcpStream> {
    let (driver, ours) = socket_pair()?;
    let mut to_driver = ours.try_clone()?;
    let mut from_driver = ours;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    thread::spawn(move || {
        let _ = pump(&mut stdout, &mut to_driver);
        let _ = to_driver.shutdown(Shutdown::Write);
    });
    thread::spawn(move || {
        let _ = pump(&mut from_driver, &mut stdin);
        // ssh's EOF, which ends socat on the SSH host and then ssh.
        drop(stdin);
    });
    Ok(driver)
}

/// `io::copy` without its Linux `splice`: a blocking splice from a socket into
/// a pipe holds the pipe's lock while it waits for more, so ssh could not read
/// what the last one delivered, the driver's startup message among it.
pub(super) fn pump(from: &mut impl Read, to: &mut impl io::Write) -> io::Result<()> {
    let mut chunk = [0; 16 * 1024];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(read) => to.write_all(&chunk[..read])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn paired_through(listener: TcpListener) -> io::Result<(TcpStream, TcpStream)> {
    let driver = TcpStream::connect(listener.local_addr()?)?;
    let expected = driver.local_addr()?;
    loop {
        let (ours, peer) = listener.accept()?;
        if peer == expected {
            driver.set_nodelay(true)?;
            ours.set_nodelay(true)?;
            return Ok((driver, ours));
        }
    }
}

#[cfg(unix)]
fn spawn_bridge(args: &[String], askpass: Option<&Askpass>) -> io::Result<Process> {
    watched_bridge("ssh", args, askpass)
}

#[cfg(windows)]
fn spawn_bridge(args: &[String], askpass: Option<&Askpass>) -> io::Result<Process> {
    let mut command = ssh_command();
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(askpass) = askpass {
        askpass.put_on(&mut command);
    }
    let mut child = crate::db::spawn(&mut command)?;
    match kill_on_close_job(&child) {
        Ok(job) => Ok(Process { child, _job: job }),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

/// Only the fixed command goes through a remote shell. The database name,
/// file path and SQL travel in frames on the worker's standard input.
pub(super) fn file_worker(host: &str, share: bool) -> Result<(Command, Option<String>), DbError> {
    let mut args = under_test_config(session_args(
        &SshTunnel {
            host: host.into(),
            ..Default::default()
        },
        [
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oConnectTimeout=15",
        ]
        .map(String::from),
    )?);
    let mut command = ssh_command();
    // A file session trusts the server with database contents. Always
    // require a previously verified key, including through ProxyJump.
    let config = cfg!(target_os = "macos").then(|| resolved(&args)).flatten();
    args.splice(
        0..0,
        host_key_options(config.as_deref(), true)
            .into_iter()
            .flat_map(|option| ["-o".to_owned(), option.to_owned()]),
    );
    args.push("dbdelve-file-worker --driver-stdio".into());
    let key = if share {
        Some(resolved(&args)
            .and_then(|config| {
                pin_file_login(&mut args, &config)?;
                // Match rules can change when the command line pins a login.
                // Key the worker by the options SSH will actually use.
                let launch = resolved(&args)?;
                if ["hostname", "user", "port"].iter().any(|field| {
                    value_of(&launch, field) != value_of(&config, field)
                }) {
                    return None;
                }
                file_worker_key(host, launch, resolved_hop)
            })
            .ok_or_else(|| plain_error(
                "Could not resolve the SSH destination and login for this Turso file. Check the SSH configuration.".into(),
            ))?)
    } else {
        None
    };
    command.args(args);
    #[cfg(unix)]
    unmask_signals(&mut command);
    Ok((command, key))
}

// ssh reads the config again at launch. Keep the alias for Host matching,
// but bind the login to the destination used for the worker lookup. HostName
// expands percent tokens a second time, including an IPv6 scope separator.
fn pin_file_login(args: &mut Vec<String>, config: &str) -> Option<()> {
    let host = value_of(config, "hostname")?;
    if host.is_empty()
        || host.starts_with('-')
        || !host
            .chars()
            .all(|c| c.is_alphanumeric() || ".-_:%+".contains(c))
    {
        return None;
    }
    let user = value_of(config, "user")?;
    let port = value_of(config, "port")?
        .parse::<std::num::NonZeroU16>()
        .ok()?;
    let mut fixed = vec![
        "-o".into(),
        format!("HostName={}", host.replace('%', "%%")),
        "-l".into(),
        user.into(),
        "-p".into(),
        port.to_string(),
        // Keep the second pass for Match canonical (e.g. IdentityFile),
        // but never append another domain or follow another CNAME.
        "-oCanonicalDomains=none".into(),
    ];
    // ssh before 8.8 refuses `none` here, so override with a rule nothing
    // matches. Only where rules are set: any rule makes ssh look the host up.
    if value_of(config, "canonicalizePermittedcnames")
        .is_some_and(|rules| !rules.eq_ignore_ascii_case("none"))
    {
        fixed.push("-oCanonicalizePermittedCNAMEs=none.invalid:none.invalid".into());
    }
    if let Some(jump) = value_of(config, "proxyjump").filter(|s| !s.eq_ignore_ascii_case("none")) {
        fixed.extend(["-J".into(), jump.into()]);
    } else if value_of(config, "proxycommand").is_none() {
        // Never copy a configured proxy command (possibly carrying credentials)
        // to argv. A direct login can at least be kept direct.
        fixed.push("-oProxyCommand=none".into());
    }
    args.splice(0..0, fixed);
    Some(())
}

// An alias (including a jump host's alias) can be repointed while a Turso
// worker still holds the previous server's file. Re-evaluate before every
// lookup, including Test. Keep no ProxyCommand or other config text in the map.
fn file_worker_key(
    alias: &str,
    mut config: String,
    resolve: impl Fn(Vec<String>) -> Option<String>,
) -> Option<String> {
    use ring::digest::{Context, SHA256};
    let mut key = Context::new(&SHA256);
    key.update(alias.as_bytes());
    for depth in 0..=DEEPEST_HOP {
        if config.contains(char::REPLACEMENT_CHARACTER)
            || ["hostname", "user", "port"]
                .iter()
                .any(|field| value_of(&config, field).is_none_or(|value| value.trim().is_empty()))
        {
            return None;
        }
        key.update(&[0]);
        key.update(config.as_bytes());
        let Some(chain) =
            value_of(&config, "proxyjump").filter(|value| !value.eq_ignore_ascii_case("none"))
        else {
            return Some(hex::encode(key.finish()));
        };
        if depth == DEEPEST_HOP {
            return None;
        }
        let (before, last) = match chain.rsplit_once(',') {
            Some((before, last)) => (Some(before.trim()), last.trim()),
            None => (None, chain.trim()),
        };
        config = resolve(jump_args(last, before, &config)?)?;
    }
    None
}

/// ssh's arguments for a forward, bar the program name and what `configured`
/// adds.
fn ssh_args(
    ssh: &SshTunnel,
    local_port: u16,
    target_host: &str,
    target_port: u16,
) -> Result<Vec<String>, DbError> {
    // A forward would connect as the SSH user, never as the one asked for.
    if run_as(ssh).is_some() {
        return Err(plain_error(RUN_AS_NEEDS_A_SOCKET.to_owned()));
    }
    let target_host = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]")
    } else {
        target_host.to_owned()
    };
    session_args(
        ssh,
        [
            "-N".to_owned(),
            "-o".to_owned(),
            "ExitOnForwardFailure=yes".to_owned(),
            "-L".to_owned(),
            format!("127.0.0.1:{local_port}:{target_host}:{target_port}"),
        ],
    )
}

/// What every session of ours passes ssh, around `session`'s own options, up
/// to and including the host.
fn session_args(
    ssh: &SshTunnel,
    session: impl IntoIterator<Item = String>,
) -> Result<Vec<String>, DbError> {
    if ssh.host.starts_with('-') {
        return Err(plain_error(format!(
            "SSH host {} starts with '-', which ssh would read as an option.",
            ssh.host
        )));
    }
    let identity = ssh.identity_file.as_ref().filter(|path| !path.is_empty());
    if let Some(error) = identity.and_then(|path| SshTunnel::identity_file_error(path)) {
        return Err(plain_error(error));
    }

    // BatchMode blocks the askpass a secret is answered through, so with one
    // it is lifted, and the prompts that could take a server's password are
    // on only when there is a password to give. Said outright, since a
    // config's `BatchMode yes` would block it too and the command line's value
    // wins. One password prompt: the answer never changes, and every wrong
    // one counts against the login.
    let interaction: &[&str] = match (ssh.passphrase.is_empty(), ssh.password.is_empty()) {
        (true, true) => &["BatchMode=yes"],
        (false, true) => &[
            "BatchMode=no",
            "PasswordAuthentication=no",
            "KbdInteractiveAuthentication=no",
        ],
        (_, false) => &[
            "BatchMode=no",
            "PasswordAuthentication=yes",
            "KbdInteractiveAuthentication=yes",
            "NumberOfPasswordPrompts=1",
            // ssh's own default order, said outright so a config that puts
            // password first cannot send it before a key is tried.
            "PreferredAuthentications=gssapi-with-mic,hostbased,publickey,keyboard-interactive,password",
        ],
    };
    let mut args: Vec<String> = [
        "-T",
        // What readiness is read from, and it outranks a config `LogLevel`
        // quiet enough to hide "open failed" too.
        "-v",
    ]
    .map(String::from)
    .into();
    for option in interaction {
        args.extend(["-o".to_owned(), (*option).to_owned()]);
    }
    args.extend(
        [
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            // A config's ControlPersist would fork ssh into the background past
            // Drop and the watchdog, and an existing master would take the
            // session over from a process we do not hold.
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
        ]
        .map(String::from),
    );
    args.extend(session);
    if let Some(port) = ssh.port {
        args.extend(["-p".to_owned(), port.to_string()]);
    }
    if !ssh.user.is_empty() {
        args.extend(["-l".to_owned(), ssh.user.clone()]);
    }
    if let Some(identity) = identity {
        // ssh expands `%` tokens in an identity file, even one given here.
        args.extend(["-i".to_owned(), identity.replace('%', "%%")]);
    }
    match std::env::var("DBDELVE_SSH_KNOWN_HOSTS") {
        Ok(files) if !files.trim().is_empty() => {
            args.extend(["-o".to_owned(), format!("UserKnownHostsFile={files}")]);
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => {}
        Err(error) => {
            return Err(plain_error(format!(
                "Invalid DBDELVE_SSH_KNOWN_HOSTS: {error}"
            )));
        }
    }
    args.extend(["--".to_owned(), ssh.host.clone()]);
    Ok(args)
}

/// `args` as ssh runs them, and what `ssh -G` made of them (None when it
/// could not say), with the host-key checking [`host_key_options`] decides.
fn configured(ssh: &SshTunnel, args: Vec<String>) -> (Vec<String>, Option<String>) {
    let mut args = under_test_config(args);
    let resolved = resolved(&args);
    let options = host_key_options(resolved.as_deref(), !ssh.password.is_empty());
    args.splice(
        0..0,
        options
            .iter()
            .flat_map(|option| ["-o".to_owned(), (*option).to_owned()]),
    );
    (args, resolved)
}

/// The host-key options given over what `ssh -G` resolved, first so they
/// win. With a password, the key is always checked, whatever the
/// configuration says: `StrictHostKeyChecking` `no`, `accept-new` and a
/// known-hosts file of `/dev/null` would each let a host never checked take
/// the password, and `NoHostAuthenticationForLocalhost` skips the check for
/// a loopback address before `StrictHostKeyChecking` is read, so anything
/// listening on that port would. Apple's ssh adds
/// `NoHostAuthenticationForProxyCommand`, which skips it for any host reached
/// through a proxy, a `ProxyJump` included; it is turned off only where
/// `ssh -G` names it, since an ssh that does not know it refuses the option
/// outright, and an `IgnoreUnknown` given here would replace the user's own.
/// Without a password, an `ask` becomes `accept-new`; `ssh -G` cannot tell a
/// default `ask` from an explicit one, so both are, and if configuration
/// evaluation fails, nothing is added.
fn host_key_options(resolved: Option<&str>, password: bool) -> Vec<&'static str> {
    if password {
        let mut options = vec![
            "StrictHostKeyChecking=yes",
            "NoHostAuthenticationForLocalhost=no",
        ];
        if resolved
            .is_some_and(|config| value_of(config, "nohostauthenticationforproxycommand").is_some())
        {
            options.push("NoHostAuthenticationForProxyCommand=no");
        }
        return options;
    }
    match resolved.and_then(|config| value_of(config, "stricthostkeychecking")) {
        Some("ask") => vec!["StrictHostKeyChecking=accept-new"],
        _ => Vec::new(),
    }
}

/// Tests never read the real ~/.ssh.
fn under_test_config(mut args: Vec<String>) -> Vec<String> {
    if cfg!(test)
        && let Ok(config) = std::env::var("dbdelve_SSH_CONFIG")
    {
        args.splice(0..0, ["-F".to_owned(), config]);
    }
    args
}

/// What `ssh -G` makes of `args`: every option as ssh would use it, after
/// `~/.ssh/config`. None when ssh could not say.
fn resolved(args: &[String]) -> Option<String> {
    crate::db::spawn(
        ssh_command()
            .arg("-G")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .and_then(Child::wait_with_output)
    .ok()
    .filter(|output| output.status.success())
    .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What `ssh -G` makes of a hop, under the same configuration file the
/// session reads, as ssh hands a `ProxyJump` hop its `-F`.
fn resolved_hop(args: Vec<String>) -> Option<String> {
    resolved(&under_test_config(args))
}

/// `user@host` as ssh's password prompts name the login a session makes:
/// the user and host ssh resolves through `~/.ssh/config`, and `HostKeyAlias`
/// in the host's place where one is set, as ssh puts it there.
fn login_of(resolved: &str) -> Option<String> {
    let value = |key| value_of(resolved, key);
    let host = value("hostkeyalias").or_else(|| value("hostname"))?;
    Some(format!("{}@{host}", value("user")?))
}

/// One option's value as `ssh -G` printed it.
fn value_of<'a>(resolved: &'a str, key: &str) -> Option<&'a str> {
    resolved
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
}

/// The most hops deep a `ProxyJump` chain is followed before the password
/// is refused rather than given unchecked.
const DEEPEST_HOP: usize = 8;

/// Why the password cannot go to `login` safely, if it cannot: a hop runs its
/// own ssh, which inherits the askpass, and ssh's password prompts name
/// `user@host` but no port, so a hop that logs in as the same `user@host`
/// would be handed the password as if it were the SSH host. The `ProxyJump`
/// hop ssh dials, and each one behind it, is resolved by `resolve` (`ssh -G`)
/// over the arguments ssh itself runs it with (`jump_args`), and compared;
/// what cannot be resolved is refused. Any `ProxyCommand` is refused whole:
/// what it runs, and what that runs, cannot be read.
fn hop_refusal(
    login: &str,
    resolved: &str,
    resolve: &dyn Fn(Vec<String>) -> Option<String>,
    depth: usize,
) -> Option<String> {
    let set = |key| value_of(resolved, key).filter(|value| !value.eq_ignore_ascii_case("none"));
    if set("proxycommand").is_some() {
        return Some(
            "An SSH password can't be used through a ProxyCommand: DBDelve can't tell \
             what it runs, or whether that is handed the password. Use ProxyJump instead."
                .to_owned(),
        );
    }
    let chain = set("proxyjump")?;
    if depth >= DEEPEST_HOP {
        return Some(format!(
            "An SSH password can't be used through more than {DEEPEST_HOP} ProxyJump hops."
        ));
    }
    // ssh dials the last hop, which reaches the ones before it itself.
    let (before, spec) = match chain.rsplit_once(',') {
        Some((before, last)) => (Some(before.trim()), last.trim()),
        None => (None, chain.trim()),
    };
    let Some(hop) = jump_args(spec, before, resolved).and_then(resolve) else {
        return Some(format!(
            "Could not read from ssh's configuration which login the ProxyJump hop \
             {spec} makes, so the SSH password is not given."
        ));
    };
    if login_of(&hop).as_deref() == Some(login) {
        return Some(format!(
            "The SSH host and its ProxyJump hop {spec} both log in as {login}, so their \
             password prompts can't be told apart and the SSH password is not given. \
             Give one of them a HostKeyAlias in ~/.ssh/config."
        ));
    }
    hop_refusal(login, &hop, resolve, depth + 1)
}

/// The arguments ssh runs a `ProxyJump` hop with, as far as `ssh -G` reads
/// them: the hop's own `[ssh://][user@]host[:port]` (an IPv6 host in
/// brackets), the hops before it (`-J`), and the stdio forward to the host
/// `resolved` names (`-W`, which a `Match sessiontype` turns on). None when
/// `resolved` names no host and port to forward to.
fn jump_args(spec: &str, before: Option<&str>, resolved: &str) -> Option<Vec<String>> {
    let target = format!(
        "[{}]:{}",
        value_of(resolved, "hostname")?,
        value_of(resolved, "port")?
    );
    let bare = spec.strip_prefix("ssh://").unwrap_or(spec);
    let (user, address) = match bare.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, bare),
    };
    let (host, port) = match address.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((host, port)) => (host, port.strip_prefix(':')),
            None => (address, None),
        },
        None => match address.split_once(':') {
            Some((host, port)) if !port.contains(':') => (host, Some(port)),
            _ => (address, None),
        },
    };
    let mut args = Vec::new();
    if let Some(user) = user {
        args.extend(["-l".to_owned(), user.to_owned()]);
    }
    if let Some(port) = port.filter(|port| !port.is_empty()) {
        args.extend(["-p".to_owned(), port.to_owned()]);
    }
    if let Some(before) = before {
        args.extend(["-J".to_owned(), before.to_owned()]);
    }
    args.extend(["-W".to_owned(), target, "--".to_owned(), host.to_owned()]);
    Some(args)
}

enum Ready {
    Listening,
    HostKeyNotSaved(String),
    Exited(ExitStatus),
    TimedOut,
}

fn wait_ready(process: &mut Child, said: &Mutex<Said>) -> Ready {
    let deadline = Instant::now() + READY_WITHIN;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = process.try_wait() {
            return Ready::Exited(status);
        }
        let said = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(message) = &said.host_key_error {
            return Ready::HostKeyNotSaved(message.clone());
        }
        if said.ready {
            return Ready::Listening;
        }
        drop(said);
        thread::sleep(Duration::from_millis(20));
    }
    Ready::TimedOut
}

/// Only our own port is worth another attempt: a forward the user's config
/// adds collides the same way every time, and each attempt may cost a
/// hardware-key touch.
fn our_port_was_taken(said: &str, port: u16) -> bool {
    let ours = format!("cannot listen to port: {port}");
    said.lines().any(|line| line.ends_with(&ours))
}

fn failure(host: &str, status: ExitStatus, said: &str) -> DbError {
    // The watchdog shell's "command not found".
    if cfg!(unix) && status.code() == Some(127) {
        return no_ssh();
    }
    if said.is_empty() {
        plain_error(format!(
            "SSH tunnel through {host} failed: ssh exited ({status})."
        ))
    } else {
        plain_error(format!("SSH tunnel through {host} failed: {said}"))
    }
}

/// Waits, briefly, for the drain to read the stderr of an ssh that has
/// exited: a `ProxyCommand` that left a process holding stderr would
/// otherwise keep it open, and the connect waiting, indefinitely. What it
/// has read by then, a line it never ended included, is what the error shows.
fn drained(draining: JoinHandle<()>, said: &Mutex<Said>) {
    let deadline = Instant::now() + EXPLAINED_WITHIN;
    while !draining.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if draining.is_finished() {
        let _ = draining.join();
        return;
    }
    let mut said = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let unfinished = std::mem::take(&mut said.unfinished);
    if !unfinished.starts_with("debug") && !chatter(&unfinished) {
        said.lines.push_back(unfinished);
    }
}

/// The first OpenSSH to begin a server's keyboard-interactive prompt with
/// `(user@host)`, without which a `ProxyJump` hop's server could ask for the
/// passphrase, or the SSH login's password, in ssh's own words.
/// `SSH_ASKPASS_REQUIRE` came a release earlier, in 8.4.
const ASKPASS_FROM: (u32, u32) = (8, 5);

/// What answers ssh's passphrase and password prompts while a session opens,
/// when there is a secret to give, and only from an ssh that keeps each from
/// a server it is not for.
fn askpass_for(ssh: &SshTunnel, resolved: Option<&str>) -> Result<Option<Askpass>, DbError> {
    if ssh.passphrase.is_empty() && ssh.password.is_empty() {
        return Ok(None);
    }
    let what = if ssh.password.is_empty() {
        "A key passphrase"
    } else {
        "An SSH password"
    };
    let version = ssh_version()?;
    if openssh_version(version).is_none_or(|parsed| parsed < ASKPASS_FROM) {
        let (major, minor) = ASKPASS_FROM;
        return Err(plain_error(if version.is_empty() {
            format!(
                "{what} needs OpenSSH {major}.{minor} or later; this ssh did not say its version."
            )
        } else {
            format!("{what} needs OpenSSH {major}.{minor} or later; this ssh is {version}.")
        }));
    }
    // Asked of ssh, over the session's own arguments, rather than read off the
    // form, since an alias, a config's `User`, `HostKeyAlias` and a `Match` on
    // the session all change what its prompt says.
    let login = if ssh.password.is_empty() {
        String::new()
    } else {
        let unread = || {
            plain_error(format!(
                "Could not read from ssh's configuration which login on {} the SSH password is for.",
                ssh.host
            ))
        };
        let resolved = resolved.ok_or_else(unread)?;
        let login = login_of(resolved).ok_or_else(unread)?;
        if let Some(refused) = hop_refusal(&login, resolved, &resolved_hop, 0) {
            return Err(plain_error(refused));
        }
        login
    };
    Askpass::serve(Secrets {
        passphrase: ssh.passphrase.clone(),
        password: ssh.password.clone(),
        login,
    })
    .map(Some)
    .map_err(|error| plain_error(format!("Could not answer ssh's prompts: {error}")))
}

/// What to try after a refused login that a secret could explain: no
/// passphrase given for a key that needs one, or a passphrase or password
/// given that was wrong or never asked for, or a host whose key a password
/// waits on. `answered` is which ssh was handed, where there was one to hand.
fn login_hint(ssh: &SshTunnel, said: &Said, answered: Option<Answered>) -> Option<&'static str> {
    if !ssh.password.is_empty()
        && said
            .lines
            .iter()
            .any(|line| line.contains("Host key verification failed"))
    {
        return Some(
            "With an SSH password, DBDelve connects only to an SSH host whose key is already \
             known: connect to it once with ssh in a terminal to check and save its key. If \
             your ssh configuration skips that check (NoHostAuthenticationForLocalhost or \
             NoHostAuthenticationForProxyCommand), give that ssh -o <option>=no so it saves it.",
        );
    }
    if !said
        .lines
        .iter()
        .any(|line| line.contains("Permission denied"))
    {
        return None;
    }
    if let Some(answered) = answered {
        if answered.password {
            return Some("The SSH password may be wrong.");
        }
        if answered.passphrase {
            return Some("The Key passphrase may be wrong.");
        }
        // Refused before ssh asked for either: the passphrase was not why,
        // and a password ssh would have asked for is one the host refused
        // to be logged in to with.
        return (!ssh.password.is_empty()).then_some(
            "The SSH host never asked for the SSH password; it may not accept password logins.",
        );
    }
    let identity = ssh
        .identity_file
        .as_ref()
        .is_some_and(|path| !path.is_empty());
    (identity || said.key_accepted).then_some(
        "If the key has a passphrase, enter it as Key passphrase, or add the key to ssh-agent.",
    )
}

/// The first line `ssh -V` prints, asked once per process; a failure is not
/// kept, so an ssh installed since is found.
fn ssh_version() -> Result<&'static str, DbError> {
    static VERSION: OnceLock<String> = OnceLock::new();
    if let Some(version) = VERSION.get() {
        return Ok(version);
    }
    let output = crate::db::spawn(
        ssh_command()
            .arg("-V")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .and_then(Child::wait_with_output)
    .map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => no_ssh(),
        _ => plain_error(format!("Could not ask ssh its version: {error}")),
    })?;
    let said = String::from_utf8_lossy(&output.stderr);
    let first = printable(said.lines().next().unwrap_or_default());
    Ok(VERSION.get_or_init(|| first))
}

/// OpenSSH's major and minor version from what `ssh -V` said, Windows'
/// own build's `OpenSSH_for_Windows_` included.
fn openssh_version(said: &str) -> Option<(u32, u32)> {
    let version = said.strip_prefix("OpenSSH_")?;
    let version = version.strip_prefix("for_Windows_").unwrap_or(version);
    let (major, rest) = version.split_once('.')?;
    let minor = &rest[..rest
        .find(|char: char| !char.is_ascii_digit())
        .unwrap_or(rest.len())];
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn hinted(mut error: DbError, hint: Option<&str>) -> DbError {
    if let Some(hint) = hint {
        error.message = format!("{}\n{hint}", error.message);
    }
    error
}

fn no_ssh() -> DbError {
    plain_error("No ssh executable was found.".to_owned())
}

/// Reads stderr to the end, so ssh never blocks on a full pipe, a line at a
/// time into `said`. `port` is a forward's; a session without one is ready
/// once ssh has sent its command.
fn drain(mut stderr: ChildStderr, said: Arc<Mutex<Said>>, port: Option<u16>) -> JoinHandle<()> {
    thread::spawn(move || {
        let listening = port
            .map(|port| format!("debug1: Local forwarding listening on 127.0.0.1 port {port}."));
        let mut chunk = [0; LINE_LIMIT];
        let mut raw = Vec::new();
        loop {
            let read = match stderr.read(&mut chunk) {
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            };
            raw.extend_from_slice(&chunk[..read]);
            let mut said = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while let Some(end) = line_end(&raw, read == 0) {
                let line = printable(&String::from_utf8_lossy(&raw[..end]));
                raw.drain(..end);
                if line.starts_with("Failed to add the host to the list of known hosts (") {
                    said.host_key_error.get_or_insert_with(|| line.clone());
                }
                if line.starts_with("debug") {
                    if line.starts_with(KEY_ACCEPTED) {
                        said.key_accepted = true;
                    }
                    if listening.as_ref() == Some(&line) {
                        said.listening = true;
                    } else if said.listening && line == SESSION_STARTED
                        || listening.is_none() && line.starts_with(COMMAND_SENT)
                    {
                        said.ready = true;
                    }
                } else if !chatter(&line) {
                    said.lines.push_back(line);
                    if said.lines.len() > KEPT_LINES {
                        said.lines.pop_front();
                    }
                }
            }
            said.unfinished = printable(&String::from_utf8_lossy(&raw));
            if read == 0 {
                break;
            }
        }
    })
}

/// Where the first line in `raw` ends: past its newline, at `LINE_LIMIT`, or,
/// once stderr has closed, wherever it stops.
pub(super) fn line_end(raw: &[u8], closed: bool) -> Option<usize> {
    let limit = raw.len().min(LINE_LIMIT);
    match raw[..limit].iter().position(|&byte| byte == b'\n') {
        Some(at) => Some(at + 1),
        None if limit == LINE_LIMIT || closed && limit > 0 => Some(limit),
        None => None,
    }
}

/// A line without its terminal escapes or control characters, which a
/// `ProxyCommand` may colour its output with.
pub(super) fn printable(line: &str) -> String {
    let mut printable = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(char) = chars.next() {
        if char == '\x1b' {
            if chars.next() == Some('[') {
                for char in chars.by_ref() {
                    if ('@'..='~').contains(&char) {
                        break;
                    }
                }
            }
        } else if !char.is_control() {
            printable.push(char);
        }
    }
    printable.trim().to_owned()
}

/// What `-v` and a first connect print that says nothing about a failure.
fn chatter(line: &str) -> bool {
    line.is_empty()
        || [
            "Warning: Permanently added",
            "Authenticated to ",
            "Transferred: ",
            "Bytes per second: ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

/// ssh runs under a shell holding the read end of a pipe on its stdin, whose
/// write end only DBDelve holds. When DBDelve exits, however it exits, the
/// pipe closes, `read` returns, and the shell kills ssh. The argv arrives as
/// `"$@"`, never spliced into the script. `exec 3<&0` because POSIX hands an
/// asynchronous list /dev/null as its stdin; the shell exits with ssh's status.
/// ssh alone gets the stderr pipe, as fd 4, so the shell's own job reports
/// ("Terminated") never reach an error.
#[cfg(unix)]
pub(super) const WATCHDOG: &str = "exec 3<&0 4>&2 2>/dev/null; \
    \"$@\" </dev/null 2>&4 3<&- 4>&- & pid=$!; \
    (read _ <&3; kill $pid) >/dev/null 4>&- & watcher=$!; \
    wait $pid; status=$?; kill $watcher; exit $status";

/// `WATCHDOG` for a session whose stdin and stdout are its data: the pipe
/// arrives as fd 3 instead, put there by `watched_bridge`, and ssh is handed
/// the shell's stdin (kept as fd 5, past the asynchronous list's /dev/null)
/// and stdout. A bridge's ssh reads no stdin until it has logged in, which
/// can wait on a hardware key's touch, so EOF there cannot stand in for it.
#[cfg(unix)]
const BRIDGE_WATCHDOG: &str = "exec 4>&2 2>/dev/null 5<&0; \
    \"$@\" <&5 2>&4 3<&- 4>&- 5<&- & pid=$!; \
    (read _ <&3; kill $pid) </dev/null >/dev/null 4>&- 5<&- & watcher=$!; \
    wait $pid; status=$?; kill $watcher; exit $status";

#[cfg(unix)]
fn ssh_command() -> Command {
    Command::new("ssh")
}

#[cfg(unix)]
fn spawn(
    local: SocketAddr,
    host: &str,
    args: &[String],
    askpass: Option<&Askpass>,
) -> io::Result<Tunnel> {
    Ok(Tunnel {
        local,
        host: host.to_owned(),
        said: Arc::default(),
        process: Mutex::new(watched("ssh", args, askpass)?),
    })
}

#[cfg(unix)]
fn watched(program: &str, args: &[String], askpass: Option<&Askpass>) -> io::Result<Child> {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", WATCHDOG, "sh", program])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(askpass) = askpass {
        askpass.put_on(&mut command);
    }
    unmask_signals(&mut command);
    crate::db::spawn(&mut command)
}

#[cfg(unix)]
fn watched_bridge(
    program: &str,
    args: &[String],
    askpass: Option<&Askpass>,
) -> io::Result<Process> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let (alive, watchdog) = io::pipe()?;
    // Above 0 to 2, which std fills with the child's stdio before `pre_exec`
    // runs: with a std descriptor closed, the pipe could have been given one.
    // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor nothing else owns.
    let alive = match unsafe { libc::fcntl(alive.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) } {
        -1 => return Err(io::Error::last_os_error()),
        fd => unsafe { OwnedFd::from_raw_fd(fd) },
    };
    let alive_fd = alive.as_raw_fd();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", BRIDGE_WATCHDOG, "sh", program])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(askpass) = askpass {
        askpass.put_on(&mut command);
    }
    unmask_signals(&mut command);
    // SAFETY: dup2 is async-signal-safe, which is all a hook between fork
    // and exec may call. The copy on fd 3 is the one end not close-on-exec.
    unsafe {
        command.pre_exec(move || match libc::dup2(alive_fd, 3) {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let child = crate::db::spawn(&mut command)?;
    Ok(Process {
        child,
        watchdog: Some(watchdog),
    })
}

/// std hands a child the spawning thread's signal mask, and the GCD worker a
/// background connect runs on blocks every signal: ssh would ignore the
/// watchdog's kill and outlive DBDelve, and a plugin would ignore every signal
/// it did not unblock itself. SIGTERM's disposition too, since an ignored one
/// survives exec just the same.
#[cfg(unix)]
pub(super) fn unmask_signals(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: sigemptyset, pthread_sigmask and signal are async-signal-safe,
    // which is all a hook between fork and exec may call.
    unsafe {
        command.pre_exec(|| {
            let mut empty = std::mem::MaybeUninit::uninit();
            libc::sigemptyset(empty.as_mut_ptr());
            match libc::pthread_sigmask(libc::SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut()) {
                0 => {}
                error => return Err(io::Error::from_raw_os_error(error)),
            }
            if libc::signal(libc::SIGTERM, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Windows' own OpenSSH, when no other ssh is on PATH: it is not always put
/// there.
#[cfg(windows)]
fn ssh_command() -> Command {
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};

    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("ssh.exe").is_file()));
    let program = if on_path {
        PathBuf::from("ssh")
    } else {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        Path::new(&root).join(r"System32\OpenSSH\ssh.exe")
    };
    let mut command = Command::new(program);
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    command
}

#[cfg(windows)]
fn spawn(
    local: SocketAddr,
    host: &str,
    args: &[String],
    askpass: Option<&Askpass>,
) -> io::Result<Tunnel> {
    let mut command = ssh_command();
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(askpass) = askpass {
        askpass.put_on(&mut command);
    }
    let mut process = crate::db::spawn(&mut command)?;
    match kill_on_close_job(&process) {
        Ok(job) => Ok(Tunnel {
            local,
            host: host.to_owned(),
            said: Arc::default(),
            process: Mutex::new(process),
            _job: job,
        }),
        Err(error) => {
            let _ = process.kill();
            let _ = process.wait();
            Err(error)
        }
    }
}

// ponytail: ssh runs for a moment before it joins the job, so a DBDelve killed
// in that window leaves it behind. Upgrade: spawn suspended, assign, resume.
#[cfg(windows)]
pub(crate) fn kill_on_close_job(
    process: &impl std::os::windows::io::AsRawHandle,
) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    // SAFETY: null security attributes and a null name are documented as
    // valid, and a non-null handle is a fresh one nothing else owns.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: both handles are open for the length of the calls, and the
    // pointer and size describe `limits`.
    let assigned = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) != 0
            && AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) != 0
    };
    if !assigned {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// The dev bastion an engine's `live_ssh_` tests tunnel through.
#[cfg(test)]
pub(super) fn live_bastion(alias: &str) -> Option<SshTunnel> {
    std::env::var("dbdelve_SSH_CONFIG").expect("dbdelve_SSH_CONFIG is required");
    Some(SshTunnel {
        host: alias.to_owned(),
        ..SshTunnel::default()
    })
}

/// The dev bastion's key with a passphrase, in a directory of the test's
/// own, through the bastion's entry that offers no other identity: the
/// usual one names the unencrypted key, which would let ssh in without
/// the passphrase. The directory goes with the [`KeyCopy`].
#[cfg(all(
    test,
    any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
))]
pub(super) fn live_bastion_with_a_passphrase(test: &str, passphrase: &str) -> (SshTunnel, KeyCopy) {
    let config = std::env::var("dbdelve_SSH_CONFIG").expect("dbdelve_SSH_CONFIG is required");
    let key = std::path::Path::new(&config).with_file_name("id_ed25519");
    let directory = std::env::temp_dir().join(format!("dbdelve-ssh-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let copy = KeyCopy(directory.clone());
    let encrypted = directory.join("id_ed25519");
    std::fs::copy(&key, &encrypted).unwrap();
    assert!(
        Command::new("ssh-keygen")
            .args(["-q", "-p", "-P", "", "-N", "correct horse", "-f"])
            .arg(&encrypted)
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let ssh = SshTunnel {
        identity_file: Some(encrypted.display().to_string()),
        passphrase: passphrase.to_owned(),
        host: "dbdelve-bastion-keyless".to_owned(),
        ..SshTunnel::default()
    };
    (ssh, copy)
}

#[cfg(all(
    test,
    any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
))]
pub(super) struct KeyCopy(std::path::PathBuf);

#[cfg(all(
    test,
    any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
))]
impl Drop for KeyCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    fn tunnel(host: &str) -> SshTunnel {
        SshTunnel {
            host: host.to_owned(),
            ..SshTunnel::default()
        }
    }

    const OPTIONS: [&str; 12] = [
        "-T",
        "-v",
        "-o",
        "BatchMode=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
    ];

    const FORWARD: [&str; 4] = ["-N", "-o", "ExitOnForwardFailure=yes", "-L"];

    #[test]
    fn what_the_config_leaves_blank_is_left_to_ssh() {
        let args = ssh_args(&tunnel("bastion"), 40000, "db.internal", 5432).unwrap();
        let mut expected = OPTIONS.to_vec();
        expected.extend(FORWARD);
        expected.extend(["127.0.0.1:40000:db.internal:5432", "--", "bastion"]);
        assert_eq!(args, expected);

        let blank_identity = SshTunnel {
            identity_file: Some(String::new()),
            ..tunnel("bastion")
        };
        assert_eq!(
            ssh_args(&blank_identity, 40000, "db.internal", 5432).unwrap(),
            expected
        );
    }

    #[test]
    fn every_field_set_reaches_ssh_before_the_host() {
        let ssh = SshTunnel {
            host: "bastion.example.com".to_owned(),
            port: Some(2222),
            user: "deploy@corp".to_owned(),
            identity_file: Some("~/.ssh/100%.key".to_owned()),
            run_as: None,
            passphrase: String::new(),
            password: String::new(),
        };
        let mut expected = OPTIONS.to_vec();
        expected.extend(FORWARD);
        expected.extend([
            "127.0.0.1:40000:10.0.0.5:3306",
            "-p",
            "2222",
            "-l",
            "deploy@corp",
            "-i",
            "~/.ssh/100%%.key",
            "--",
            "bastion.example.com",
        ]);
        assert_eq!(ssh_args(&ssh, 40000, "10.0.0.5", 3306).unwrap(), expected);
    }

    #[test]
    fn an_ipv6_target_is_bracketed_in_the_forward() {
        for host in ["fd00::5", "[fd00::5]"] {
            let args = ssh_args(&tunnel("bastion"), 40000, host, 5432).unwrap();
            assert!(
                args.contains(&"127.0.0.1:40000:[fd00::5]:5432".to_owned()),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_host_ssh_would_read_as_an_option_is_refused() {
        let error =
            ssh_args(&tunnel("-oProxyCommand=touch /tmp/x"), 40000, "db", 5432).unwrap_err();
        assert!(
            error.message.contains("starts with '-'"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_bridge_runs_socat_on_the_ssh_host_as_the_user_asked_for() {
        let ssh = SshTunnel {
            host: "bastion.example.com".to_owned(),
            port: Some(2222),
            user: "deploy@corp".to_owned(),
            identity_file: Some("~/.ssh/id_ed25519".to_owned()),
            run_as: Some("postgres".to_owned()),
            passphrase: String::new(),
            password: String::new(),
        };
        let mut expected = OPTIONS.to_vec();
        expected.extend([
            "-e",
            "none",
            "-p",
            "2222",
            "-l",
            "deploy@corp",
            "-i",
            "~/.ssh/id_ed25519",
            "--",
            "bastion.example.com",
            "sudo -n -u postgres socat STDIO UNIX-CONNECT:/var/run/postgresql/.s.PGSQL.5432",
        ]);
        assert_eq!(
            bridge_args(&ssh, "/var/run/postgresql/.s.PGSQL.5432").unwrap(),
            expected
        );

        for run_as in [None, Some(String::new())] {
            let as_the_ssh_user = SshTunnel {
                run_as,
                ..tunnel("bastion")
            };
            let args = bridge_args(&as_the_ssh_user, "/tmp/.s.PGSQL.5433").unwrap();
            assert_eq!(
                args.last().unwrap(),
                "socat STDIO UNIX-CONNECT:/tmp/.s.PGSQL.5433"
            );
        }
    }

    #[test]
    fn what_the_remote_shell_or_socat_would_read_is_refused() {
        for user in ["-u", "post gres", "postgres;id", "$(id)", "a,b", "a'b"] {
            let ssh = SshTunnel {
                run_as: Some(user.to_owned()),
                ..tunnel("bastion")
            };
            let error = bridge_args(&ssh, "/tmp/.s.PGSQL.5432").unwrap_err();
            assert!(error.message.starts_with("Run as "), "{}", error.message);
        }
        for socket in [
            "tmp/.s.PGSQL.5432",
            "/var/run/my db/.s.PGSQL.5432",
            "/tmp/a,fork/.s.PGSQL.5432",
            "/tmp/a:b/.s.PGSQL.5432",
            "/tmp/a!!b/.s.PGSQL.5432",
            "/tmp/$(id)/.s.PGSQL.5432",
        ] {
            let error = bridge_args(&tunnel("bastion"), socket).unwrap_err();
            assert!(
                error.message.starts_with("Unix socket "),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn a_forward_refuses_run_as_rather_than_connecting_as_the_ssh_user() {
        let ssh = SshTunnel {
            run_as: Some("postgres".to_owned()),
            ..tunnel("bastion")
        };
        assert_eq!(
            ssh_args(&ssh, 40000, "db", 5432).unwrap_err().message,
            RUN_AS_NEEDS_A_SOCKET
        );
    }

    #[test]
    fn a_passphrase_lifts_batch_mode_for_the_askpass_and_nothing_else_can_prompt() {
        let ssh = SshTunnel {
            passphrase: "correct horse".to_owned(),
            ..tunnel("bastion")
        };
        let mut expected = vec![
            "-T",
            "-v",
            "-o",
            "BatchMode=no",
            "-o",
            "PasswordAuthentication=no",
            "-o",
            "KbdInteractiveAuthentication=no",
        ];
        expected.extend(&OPTIONS[4..]);
        expected.extend(FORWARD);
        expected.extend(["127.0.0.1:40000:db:5432", "--", "bastion"]);
        assert_eq!(ssh_args(&ssh, 40000, "db", 5432).unwrap(), expected);

        let bridge = bridge_args(&ssh, "/tmp/.s.PGSQL.5432").unwrap();
        assert_eq!(bridge[..OPTIONS.len()], expected[..OPTIONS.len()]);
        assert!(!bridge.iter().any(|arg| arg.contains("correct horse")));
    }

    #[test]
    fn a_password_lifts_batch_mode_and_lets_the_host_ask_for_it_once() {
        for passphrase in ["", "correct horse"] {
            let ssh = SshTunnel {
                passphrase: passphrase.to_owned(),
                password: "hunter2".to_owned(),
                ..tunnel("bastion")
            };
            let mut expected = vec![
                "-T",
                "-v",
                "-o",
                "BatchMode=no",
                "-o",
                "PasswordAuthentication=yes",
                "-o",
                "KbdInteractiveAuthentication=yes",
                "-o",
                "NumberOfPasswordPrompts=1",
                "-o",
                "PreferredAuthentications=gssapi-with-mic,hostbased,publickey,keyboard-interactive,password",
            ];
            expected.extend(&OPTIONS[4..]);
            expected.extend(FORWARD);
            expected.extend(["127.0.0.1:40000:db:5432", "--", "bastion"]);
            let args = ssh_args(&ssh, 40000, "db", 5432).unwrap();
            assert_eq!(args, expected, "{passphrase:?}");
            assert!(!args.iter().any(|arg| arg.contains("hunter2")));
        }
    }

    #[test]
    fn the_login_a_password_is_for_is_what_ssh_resolves() {
        let resolved = "user deploy@corp\nhostname bastion.example.com\nport 22\n\
                        userknownhostsfile ~/.ssh/known_hosts\nhostkeyalgorithms ssh-ed25519\n";
        assert_eq!(
            login_of(resolved).as_deref(),
            Some("deploy@corp@bastion.example.com")
        );
        let aliased = format!("{resolved}hostkeyalias prod-bastion\n");
        assert_eq!(
            login_of(&aliased).as_deref(),
            Some("deploy@corp@prod-bastion")
        );
        assert_eq!(login_of("hostname bastion\n"), None);
        assert_eq!(login_of(""), None);
    }

    #[test]
    fn the_openssh_version_is_read_from_what_ssh_v_says() {
        for (said, version) in [
            ("OpenSSH_10.3p1, LibreSSL 3.3.6", Some((10, 3))),
            (
                "OpenSSH_8.4p1 Debian-5+deb11u3, OpenSSL 1.1.1w  11 Sep 2023",
                Some((8, 4)),
            ),
            (
                "OpenSSH_8.2p1 Ubuntu-4ubuntu0.11, OpenSSL 1.1.1f  31 Mar 2020",
                Some((8, 2)),
            ),
            ("OpenSSH_for_Windows_9.5p1, LibreSSL 3.8.2", Some((9, 5))),
            ("OpenSSH_for_Windows_8.1p1, LibreSSL 3.0.2", Some((8, 1))),
            ("OpenSSH_9.9", Some((9, 9))),
            ("Sun_SSH_1.1", None),
            ("OpenSSH_x.y", None),
            ("", None),
        ] {
            assert_eq!(openssh_version(said), version, "{said}");
        }
        // 8.4 has SSH_ASKPASS_REQUIRE but not the prefix. Compared as
        // numbers, so 8.10 is past 8.5.
        assert!((8, 4) < ASKPASS_FROM && (8, 5) == ASKPASS_FROM && (8, 10) > ASKPASS_FROM);
    }

    #[test]
    fn a_refused_login_says_what_a_passphrase_has_to_do_with_it() {
        const NONE_GIVEN: &str =
            "If the key has a passphrase, enter it as Key passphrase, or add the key to ssh-agent.";
        let refused = |key_accepted| Said {
            lines: ["dev@127.0.0.1: Permission denied (publickey).".to_owned()].into(),
            key_accepted,
            ..Said::default()
        };
        let with_key = SshTunnel {
            identity_file: Some("/home/dev/.ssh/id_ed25519".to_owned()),
            ..tunnel("bastion")
        };
        let bare = tunnel("bastion");

        assert_eq!(
            login_hint(&with_key, &refused(false), None),
            Some(NONE_GIVEN)
        );
        // A key from ~/.ssh/config the SSH host took, but ssh could not sign with.
        assert_eq!(login_hint(&bare, &refused(true), None), Some(NONE_GIVEN));
        assert_eq!(login_hint(&bare, &refused(false), None), None);
        let passphrase = Answered {
            passphrase: true,
            password: false,
        };
        assert_eq!(
            login_hint(&with_key, &refused(true), Some(passphrase)),
            Some("The Key passphrase may be wrong.")
        );
        // Refused before ssh ever asked: the passphrase was not why.
        assert_eq!(
            login_hint(&with_key, &refused(true), Some(Answered::default())),
            None
        );

        let unreachable = Said {
            lines: ["ssh: connect to host bastion port 22: Connection refused".to_owned()].into(),
            ..Said::default()
        };
        assert_eq!(login_hint(&with_key, &unreachable, None), None);
    }

    #[test]
    fn a_password_always_has_the_host_key_checked() {
        let checked = [
            "StrictHostKeyChecking=yes",
            "NoHostAuthenticationForLocalhost=no",
        ];
        let checking = |value: &str| {
            format!(
                "user dev\nstricthostkeychecking {value}\nnohostauthenticationforlocalhost yes\n"
            )
        };
        for (value, bare) in [
            ("ask", &["StrictHostKeyChecking=accept-new"][..]),
            ("accept-new", &[]),
            ("true", &[]),
            ("false", &[]),
        ] {
            let resolved = checking(value);
            assert_eq!(host_key_options(Some(&resolved), false), bare, "{value}");
            assert_eq!(host_key_options(Some(&resolved), true), checked, "{value}");
        }
        assert!(host_key_options(None, false).is_empty());
        assert_eq!(host_key_options(None, true), checked);
        // Only an ssh that names the proxy bypass is told to turn it off.
        let apple = format!(
            "{}nohostauthenticationforproxycommand yes\n",
            checking("no")
        );
        assert_eq!(
            host_key_options(Some(&apple), true),
            [&checked[..], &["NoHostAuthenticationForProxyCommand=no"]].concat()
        );
        assert!(host_key_options(Some(&apple), false).is_empty());
    }

    /// What `ssh -G` says of a host: its login, where it is, and any hop.
    fn host(user: &str, hostname: &str, port: u16, proxyjump: Option<&str>) -> String {
        let mut config = format!("user {user}\nhostname {hostname}\nport {port}\n");
        if let Some(proxyjump) = proxyjump {
            config.push_str(&format!("proxyjump {proxyjump}\n"));
        }
        config
    }

    #[test]
    fn turso_launch_pins_the_resolved_login_before_the_alias() {
        let pinned = |config: String| {
            let mut args = vec!["--".into(), "reports".into()];
            pin_file_login(&mut args, &config)?;
            Some(args)
        };
        let config = host("reader@example", "fe80::1%eth0", 2222, None);
        assert_eq!(
            pinned(config.clone()).unwrap(),
            [
                "-o",
                "HostName=fe80::1%%eth0",
                "-l",
                "reader@example",
                "-p",
                "2222",
                "-oCanonicalDomains=none",
                "-oProxyCommand=none",
                "--",
                "reports"
            ]
        );
        let jump = pinned(format!("{config}proxyjump bastion,exit\n")).unwrap();
        assert_eq!(&jump[7..], ["-J", "bastion,exit", "--", "reports"]);
        let proxy = pinned(format!("{config}proxycommand helper secret\n")).unwrap();
        assert_eq!(&proxy[7..], ["--", "reports"]);
        let rule = "-oCanonicalizePermittedCNAMEs=none.invalid:none.invalid";
        for (rules, overridden) in [("none", false), ("*.a.test:*.b.test", true)] {
            let config = format!("{config}canonicalizePermittedcnames {rules}\n");
            let args = pinned(config).unwrap();
            assert_eq!(args.iter().any(|arg| arg == rule), overridden, "{rules}");
        }
        assert!(pinned(host("reader", "bad host", 22, None)).is_none());
        assert!(pinned(host("reader", "db.example", 0, None)).is_none());
    }

    #[test]
    #[ignore = "requires an ssh executable"]
    fn live_ssh_pinned_turso_login_preserves_canonical_identity() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config,
            "Host reports\n HostName 127.0.0.1\n CanonicalizeHostname yes\nMatch canonical\n IdentityFile ~/.ssh/only-canonical\n",
        ).unwrap();
        let mut args = vec![
            "-F".into(),
            config.display().to_string(),
            "--".into(),
            "reports".into(),
        ];
        let original = resolved(&args).unwrap();
        pin_file_login(&mut args, &original).unwrap();
        let launch = resolved(&args).unwrap();
        for config in [&original, &launch] {
            assert_eq!(
                value_of(config, "identityfile"),
                Some("~/.ssh/only-canonical")
            );
            assert_eq!(value_of(config, "hostname"), Some("127.0.0.1"));
        }
    }

    #[test]
    fn turso_worker_reuse_tracks_the_resolved_login_destination_and_jump_host() {
        let key = |config| file_worker_key("reports", config, |_| None);
        let original = host("reader", "old.example", 22, None);
        let first = key(original.clone()).unwrap();
        assert_eq!(first, key(original.clone()).unwrap());
        for changed in [
            host("reader", "new.example", 22, None),
            host("writer", "old.example", 22, None),
            host("reader", "old.example", 2022, None),
            format!("{original}identityfile new-key\n"),
        ] {
            assert_ne!(first, key(changed).unwrap());
        }
        assert_eq!(key("hostname old.example\nport 22\n".into()), None);
        let proxied = host("reader", "db.internal", 22, Some("jump"));
        assert_eq!(key(proxied.clone()), None);
        let via = |server| {
            file_worker_key("reports", proxied.clone(), |_| {
                Some(host("ops", server, 22, None))
            })
            .unwrap()
        };
        assert_ne!(via("old.example"), via("new.example"));
    }

    #[test]
    fn a_hop_is_resolved_with_the_arguments_ssh_runs_it_with() {
        let target = host("dev", "db.internal", 22, None);
        let args = |spec, before| jump_args(spec, before, &target).unwrap();
        assert_eq!(
            args("ops@jump:2222", None),
            [
                "-l",
                "ops",
                "-p",
                "2222",
                "-W",
                "[db.internal]:22",
                "--",
                "jump"
            ]
        );
        assert_eq!(
            args("ssh://root@[fd00::1]:22", Some("first,second")),
            [
                "-l",
                "root",
                "-p",
                "22",
                "-J",
                "first,second",
                "-W",
                "[db.internal]:22",
                "--",
                "fd00::1"
            ]
        );
        assert_eq!(
            args("user@host@corp", None),
            ["-l", "user@host", "-W", "[db.internal]:22", "--", "corp"]
        );
        assert_eq!(jump_args("jump", None, "user dev\n"), None);
    }

    #[test]
    fn a_hop_that_logs_in_as_the_ssh_login_is_refused_the_password() {
        // The SSH host and its hop, both dev@127.0.0.1 on other ports: ssh's
        // prompts name no port, so they would read the same.
        let destination = host("dev", "127.0.0.1", 2223, Some("hop"));
        let same = |_: Vec<String>| Some(host("dev", "127.0.0.1", 2222, None));
        let refused = hop_refusal("dev@127.0.0.1", &destination, &same, 0).unwrap();
        assert!(
            refused.contains("both log in as dev@127.0.0.1"),
            "{refused}"
        );
        assert!(!refused.contains("by key"), "{refused}");

        let other = |_: Vec<String>| Some(host("ops", "127.0.0.1", 2222, None));
        assert_eq!(hop_refusal("dev@127.0.0.1", &destination, &other, 0), None);
        let unread = |_: Vec<String>| None;
        assert!(hop_refusal("dev@127.0.0.1", &destination, &unread, 0).is_some());
        assert_eq!(
            hop_refusal(
                "dev@127.0.0.1",
                &host("dev", "127.0.0.1", 22, None),
                &unread,
                0
            ),
            None
        );
    }

    #[test]
    fn a_chain_is_checked_from_the_hop_ssh_dials_back_through_the_ones_it_reaches() {
        // `-J first,last`: ssh dials `last` with `-J first`, which dials `first`.
        let destination = host("dev", "127.0.0.1", 2223, Some("first,last"));
        let asked = std::cell::RefCell::new(Vec::new());
        let chain = |args: Vec<String>| {
            asked.borrow_mut().push(args.clone());
            Some(match args.last().map(String::as_str) {
                Some("last") => host("ops", "10.0.0.2", 22, Some("first")),
                _ => host("dev", "127.0.0.1", 22, None),
            })
        };
        let refused = hop_refusal("dev@127.0.0.1", &destination, &chain, 0).unwrap();
        assert!(refused.contains("hop first both log in"), "{refused}");
        let asked = asked.into_inner();
        assert_eq!(
            asked[0],
            ["-J", "first", "-W", "[127.0.0.1]:2223", "--", "last"]
        );
        assert_eq!(asked[1], ["-W", "[10.0.0.2]:22", "--", "first"]);

        // A loop of hops ends at the limit rather than never.
        let looped = |_: Vec<String>| Some(host("ops", "h", 22, Some("hop")));
        assert!(hop_refusal("dev@127.0.0.1", &destination, &looped, 0).is_some());
    }

    #[test]
    fn any_proxycommand_is_refused_the_password() {
        let unread = |_: Vec<String>| None;
        for command in [
            "ssh -W %h:%p jump",
            "autossh -M 0 -W %h:%p jump",
            "nc -X 5 -x proxy:1080 %h %p",
        ] {
            let resolved = format!("user dev\nhostname db\nport 22\nproxycommand {command}\n");
            let refused = hop_refusal("dev@db", &resolved, &unread, 0).unwrap();
            assert!(refused.contains("ProxyCommand"), "{command}: {refused}");
        }
        let none = "user dev\nhostname db\nport 22\nproxycommand none\nproxyjump none\n";
        assert_eq!(hop_refusal("dev@db", none, &unread, 0), None);
    }

    #[test]
    fn a_refused_login_says_whether_the_password_was_asked_for() {
        let refused = Said {
            lines: ["dev@bastion: Permission denied (publickey,password).".to_owned()].into(),
            ..Said::default()
        };
        let with_password = SshTunnel {
            password: "hunter2".to_owned(),
            ..tunnel("bastion")
        };
        let both = Answered {
            passphrase: true,
            password: true,
        };
        assert_eq!(
            login_hint(&with_password, &refused, Some(both)),
            Some("The SSH password may be wrong.")
        );
        assert_eq!(
            login_hint(&with_password, &refused, Some(Answered::default())),
            Some(
                "The SSH host never asked for the SSH password; it may not accept password logins."
            )
        );
        let unknown_key = Said {
            lines: ["Host key verification failed.".to_owned()].into(),
            ..Said::default()
        };
        assert!(
            login_hint(&with_password, &unknown_key, Some(Answered::default()))
                .is_some_and(|hint| hint.contains("whose key is already known"))
        );
        assert_eq!(login_hint(&tunnel("bastion"), &unknown_key, None), None);
    }

    #[test]
    fn a_socket_pair_carries_bytes_both_ways() {
        use std::io::Write;

        let (mut driver, mut ours) = socket_pair().unwrap();
        driver.write_all(b"ping").unwrap();
        ours.write_all(b"pong").unwrap();
        let mut read = [0; 4];
        ours.read_exact(&mut read).unwrap();
        assert_eq!(&read, b"ping");
        driver.read_exact(&mut read).unwrap();
        assert_eq!(&read, b"pong");
    }

    #[test]
    fn a_connection_that_reaches_the_pairs_listener_first_is_not_its_other_end() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut stranger = TcpStream::connect(listener.local_addr().unwrap()).unwrap();

        let (driver, ours) = paired_through(listener).unwrap();

        assert_eq!(ours.peer_addr().unwrap(), driver.local_addr().unwrap());
        stranger
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let closed = stranger.read(&mut [0; 1]);
        assert!(
            matches!(closed, Ok(0))
                || closed
                    .as_ref()
                    .is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset),
            "the stranger's connection was kept: {closed:?}"
        );
    }

    #[test]
    fn a_relative_identity_file_is_refused() {
        let relative = SshTunnel {
            identity_file: Some("keys/id_ed25519".to_owned()),
            ..tunnel("bastion")
        };
        let error = ssh_args(&relative, 40000, "db", 5432).unwrap_err();
        assert_eq!(
            error.message,
            "Identity file must be an absolute path to the key file."
        );
    }

    #[test]
    fn what_ssh_said_is_shown_without_escapes_or_chatter() {
        assert_eq!(
            printable("\x1b[31mnc: connect failed\x1b[0m\r\n"),
            "nc: connect failed"
        );
        for chatter_line in [
            "Warning: Permanently added '[127.0.0.1]:52222' (ED25519) to the list of known hosts.",
            "Authenticated to 127.0.0.1 ([127.0.0.1]:52222) using \"publickey\".",
            "Transferred: sent 3524, received 3852 bytes, in 3.9 seconds",
            "",
        ] {
            assert!(chatter(chatter_line), "{chatter_line}");
        }
        assert!(!chatter(
            "channel 1: open failed: connect failed: Name does not resolve"
        ));
    }

    #[cfg(unix)]
    fn readiness_after(messages: &str) -> Ready {
        let port = 40000;
        let output = format!(
            "{messages}\ndebug1: Local forwarding listening on 127.0.0.1 port {port}.\n{SESSION_STARTED}"
        );
        let mut tunnel = Tunnel {
            local: (Ipv4Addr::LOCALHOST, port).into(),
            host: "bastion".to_owned(),
            said: Arc::default(),
            process: Mutex::new(
                watched(
                    "sh",
                    &[
                        "-c".to_owned(),
                        "printf '%s\\n' \"$1\" >&2; exec sleep 30".to_owned(),
                        "sh".to_owned(),
                        output,
                    ],
                    None,
                )
                .unwrap(),
            ),
        };
        let process = tunnel.process.get_mut().unwrap();
        let draining = drain(
            process.stderr.take().unwrap(),
            tunnel.said.clone(),
            Some(port),
        );
        // Both the failure and readiness must have arrived before we decide.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !tunnel.said.lock().unwrap().ready {
            assert!(Instant::now() < deadline, "stderr never reached readiness");
            thread::sleep(Duration::from_millis(10));
        }
        let ready = wait_ready(process, &tunnel.said);
        drop(tunnel);
        draining.join().unwrap();
        ready
    }

    #[cfg(unix)]
    #[test]
    fn a_host_key_write_failure_outlives_the_log_and_prevents_readiness() {
        let message = "Failed to add the host to the list of known hosts (/app data/known_hosts).";
        let messages = format!("{message}\n{}", "server banner\n".repeat(KEPT_LINES + 1));
        let Ready::HostKeyNotSaved(error) = readiness_after(&messages) else {
            panic!("a host key that was not saved did not prevent readiness");
        };
        assert_eq!(error, message);
    }

    #[cfg(unix)]
    #[test]
    fn trusted_hosts_and_successful_registration_still_reach_readiness() {
        for message in [
            "debug1: Host 'bastion' is known and matches the ED25519 host key.",
            "Warning: Permanently added 'bastion' (ED25519) to the list of known hosts.",
            "Failed to add the ED25519 host key for IP address '127.0.0.1' to the list of known hosts (/app data/known_hosts).",
            "server banner",
        ] {
            assert!(
                matches!(readiness_after(message), Ready::Listening),
                "{message}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn closing_the_watchdogs_stdin_ends_what_it_runs() {
        let mut child = watched("sleep", &["30".to_owned()], None).unwrap();
        let started = Instant::now();
        drop(child.stdin.take());
        let status = child.wait().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!status.success());

        // The shell's own "Terminated" report is not ssh's to show.
        let mut said = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut said)
            .unwrap();
        assert_eq!(said, "");
    }

    #[cfg(unix)]
    #[test]
    fn an_exited_ssh_whose_stderr_another_process_holds_still_says_what_it_said() {
        let mut child = Command::new("sh")
            .args(["-c", "echo 'no route to host' >&2; sleep 3 & exit 255"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let said = Arc::<Mutex<Said>>::default();
        let draining = drain(child.stderr.take().unwrap(), said.clone(), None);
        child.wait().unwrap();

        let started = Instant::now();
        drained(draining, &said);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(said.lock().unwrap().shown(), "no route to host");
    }

    #[cfg(unix)]
    #[test]
    fn an_exited_ssh_whose_stderr_another_process_holds_still_says_what_it_left_unended() {
        let mut child = Command::new("sh")
            .args(["-c", "printf 'no route to host' >&2; sleep 3 & exit 255"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let said = Arc::<Mutex<Said>>::default();
        let draining = drain(child.stderr.take().unwrap(), said.clone(), None);
        child.wait().unwrap();

        let started = Instant::now();
        drained(draining, &said);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(said.lock().unwrap().shown(), "no route to host");
    }

    #[test]
    fn only_a_collision_on_our_own_port_is_retried() {
        let taken = |port| {
            format!(
                "bind [127.0.0.1]:{port}: Address already in use\n\
                 channel_setup_fwd_listener_tcpip: cannot listen to port: {port}\n\
                 Could not request local forwarding."
            )
        };
        assert!(our_port_was_taken(&taken(47305), 47305));
        assert!(!our_port_was_taken(&taken(47305), 7305));
        assert!(!our_port_was_taken(&taken(5432), 47305));
    }

    /// Every signal blocked on the spawning thread, as on a GCD worker, which
    /// is where the app's background executor runs a connect.
    #[cfg(unix)]
    fn on_a_thread_blocking_every_signal<T: Send + 'static>(
        spawn: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        thread::spawn(|| {
            // SAFETY: `all` is initialised by sigfillset before it is read, and
            // the mask changes only this thread's.
            unsafe {
                let mut all = std::mem::MaybeUninit::uninit();
                libc::sigfillset(all.as_mut_ptr());
                libc::pthread_sigmask(libc::SIG_SETMASK, all.as_ptr(), std::ptr::null_mut());
            }
            spawn()
        })
        .join()
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_watchdog_started_with_every_signal_blocked_still_ends_what_it_runs() {
        let mut child = on_a_thread_blocking_every_signal(|| {
            watched("sleep", &["30".to_owned()], None).unwrap()
        });
        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("the watchdog's kill did not end what it ran");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A bridge watchdog's `sleep` and its pid: a kill aimed at the watchdog
    /// shell instead would end the shell and leave the `sleep` running.
    #[cfg(unix)]
    fn watched_sleep() -> (Process, libc::pid_t) {
        use std::io::BufRead;

        let script = "echo $$; exec sleep 30".to_owned();
        let mut process = watched_bridge("sh", &["-c".to_owned(), script], None).unwrap();
        let mut pid = String::new();
        io::BufReader::new(process.child.stdout.take().unwrap())
            .read_line(&mut pid)
            .unwrap();
        (process, pid.trim().parse().unwrap())
    }

    /// Ended and reaped: a zombie still answers.
    #[cfg(unix)]
    fn gone(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only asks whether the process exists.
        let failed = unsafe { libc::kill(pid, 0) } == -1;
        failed && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_watchdog_ends_what_it_runs_before_it_reads_stdin() {
        let (mut process, sleeping) = on_a_thread_blocking_every_signal(watched_sleep);
        // Held open, as for an ssh still waiting on a login.
        let _stdin = process.child.stdin.take();
        drop(process.watchdog.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(sleeping) {
            if Instant::now() > deadline {
                // SAFETY: SIGKILL to the pid the sleep reported.
                unsafe { libc::kill(sleeping, libc::SIGKILL) };
                panic!("closing the watchdog's pipe did not end what it ran");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_watchdog_hands_what_it_runs_its_stdin_and_stdout() {
        use std::io::Write;

        let mut process = watched_bridge("cat", &[], None).unwrap();
        let mut stdin = process.child.stdin.take().unwrap();
        stdin.write_all(b"ping").unwrap();
        drop(stdin);
        let mut echoed = String::new();
        process
            .child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut echoed)
            .unwrap();
        assert_eq!(echoed, "ping");
    }

    #[cfg(unix)]
    #[test]
    fn a_bridged_child_answers_the_driver_while_its_stream_stays_open() {
        use std::io::Write;

        let mut process = watched_bridge("cat", &[], None).unwrap();
        let mut driver = piped_to(&mut process.child).unwrap();
        driver.write_all(b"ping").unwrap();
        driver
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut echoed = [0; 4];
        driver.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"ping");
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_bridge_whose_ssh_never_exits_is_ended_once_its_grace_is_out() {
        let (mut process, sleeping) = watched_sleep();
        let draining = drain(process.child.stderr.take().unwrap(), Arc::default(), None);

        let dropped = Instant::now();
        drop(Bridged {
            host: "bastion".to_owned(),
            said: Arc::default(),
            draining,
            process: Some(process),
        });

        thread::sleep(Duration::from_secs(1));
        assert!(
            !gone(sleeping),
            "ended before what it was sending had its grace"
        );
        while !gone(sleeping) {
            assert!(
                dropped.elapsed() < CLOSED_WITHIN + Duration::from_secs(3),
                "still running well past its grace"
            );
            thread::sleep(Duration::from_millis(50));
        }
        assert!(dropped.elapsed() >= CLOSED_WITHIN);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_ssh_is_named_as_missing() {
        let mut child = watched("dbdelve-no-such-ssh", &[], None).unwrap();
        // Held, because `wait` would close it and the watchdog would race the
        // shell's own exit with a kill.
        let _stdin = child.stdin.take();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(127));
        assert_eq!(
            failure("bastion", status, "sh: dbdelve-no-such-ssh: not found").message,
            "No ssh executable was found."
        );
    }

    fn live_tunnel(ssh: &SshTunnel) -> Result<Tunnel, DbError> {
        std::env::var("dbdelve_SSH_CONFIG").expect("dbdelve_SSH_CONFIG is required");
        Tunnel::open(ssh, "postgres", 5432)
    }

    /// Sends Postgres's 8-byte SSLRequest and reads its one-byte answer.
    fn postgres_answers(local: SocketAddr) {
        use std::io::Write;

        let mut stream = TcpStream::connect(local).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
            .unwrap();
        let mut answer = [0];
        stream.read_exact(&mut answer).unwrap();
        assert!(matches!(&answer, b"S" | b"N"), "{answer:?}");
    }

    fn ssh_is_running_for(local: SocketAddr) -> bool {
        Command::new("pgrep")
            .args(["-f", &format!("127.0.0.1:{}:postgres:5432", local.port())])
            .status()
            .unwrap()
            .success()
    }

    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_tunnel_reaches_postgres_through_the_bastion() {
        let tunnel = live_tunnel(&tunnel("dbdelve-bastion")).unwrap();
        postgres_answers(tunnel.dial().unwrap());
    }

    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_tunnel_reaches_postgres_through_a_jump_host() {
        let tunnel = live_tunnel(&tunnel("dbdelve-inner")).unwrap();
        postgres_answers(tunnel.dial().unwrap());
    }

    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_host_ssh_cannot_reach_fails_fast_with_ssh_s_message() {
        let unreachable = SshTunnel {
            port: Some(1),
            ..tunnel("127.0.0.1")
        };
        let stranger = SshTunnel {
            user: "nobody".to_owned(),
            ..tunnel("dbdelve-bastion")
        };
        for (ssh, said) in [
            (
                tunnel("dbdelve-nowhere.invalid"),
                "Could not resolve hostname",
            ),
            (unreachable, "Connection refused"),
            (stranger, "Permission denied"),
        ] {
            let started = Instant::now();
            let Err(error) = live_tunnel(&ssh) else {
                panic!("{} opened a tunnel", ssh.host);
            };
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(
                error
                    .message
                    .starts_with(&format!("SSH tunnel through {} failed: ", ssh.host)),
                "{}",
                error.message
            );
            assert!(error.message.contains(said), "{}", error.message);
        }
    }

    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_dropping_the_tunnel_ends_ssh_and_closes_the_port() {
        let tunnel = live_tunnel(&tunnel("dbdelve-bastion")).unwrap();
        let local = tunnel.dial().unwrap();
        assert!(ssh_is_running_for(local));

        drop(tunnel);

        assert!(TcpStream::connect(local).is_err());
        assert!(!ssh_is_running_for(local));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_tunnel_opened_with_every_signal_blocked_still_ends_on_drop() {
        let tunnel =
            on_a_thread_blocking_every_signal(|| live_tunnel(&tunnel("dbdelve-bastion")).unwrap());
        let local = tunnel.dial().unwrap();

        let (dropped, done) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(tunnel);
            let _ = dropped.send(());
        });
        assert!(
            done.recv_timeout(Duration::from_secs(5)).is_ok(),
            "Drop is still waiting on ssh"
        );
        assert!(!ssh_is_running_for(local));
    }

    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_tunnel_whose_ssh_has_gone_refuses_to_be_dialled() {
        let tunnel = live_tunnel(&tunnel("dbdelve-bastion")).unwrap();
        let port = tunnel.dial().unwrap().port();
        assert!(
            Command::new("pkill")
                .args(["-f", &format!("^ssh .*127.0.0.1:{port}:")])
                .status()
                .unwrap()
                .success()
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let error = loop {
            match tunnel.dial() {
                Err(error) => break error,
                Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Ok(_) => panic!("a tunnel whose ssh was killed still dials"),
            }
        };
        assert!(
            error
                .message
                .starts_with("SSH tunnel through dbdelve-bastion closed"),
            "{}",
            error.message
        );
    }

    // Where the test binary can stand in as ssh's askpass.
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_key_with_a_passphrase_opens_a_tunnel_once_given_it() {
        let (ssh, _key) = live_bastion_with_a_passphrase("given", "correct horse");
        let tunnel = live_tunnel(&ssh).unwrap();
        postgres_answers(tunnel.dial().unwrap());
    }

    // Where the test binary can stand in as ssh's askpass.
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    #[test]
    #[ignore = "requires the dev bastions configured through dbdelve_SSH_CONFIG"]
    fn live_ssh_a_key_with_a_passphrase_fails_saying_so_without_the_right_one() {
        for (passphrase, said) in [
            (
                "",
                "If the key has a passphrase, enter it as Key passphrase",
            ),
            ("wrong horse", "The Key passphrase may be wrong."),
        ] {
            let (ssh, _key) = live_bastion_with_a_passphrase("refused", passphrase);
            let Err(error) = live_tunnel(&ssh) else {
                panic!("a tunnel opened with {passphrase:?}");
            };
            assert!(
                error.message.contains("Permission denied"),
                "{}",
                error.message
            );
            assert!(error.message.contains(said), "{}", error.message);
        }
    }

    #[test]
    #[ignore = "requires an ssh executable"]
    fn live_ssh_accept_new_is_added_only_when_ssh_reports_ask_and_a_password_always_checks() {
        let config = std::env::temp_dir().join(format!("dbdelve-ssh-{}.conf", std::process::id()));
        std::fs::write(
            &config,
            "IgnoreUnknown NoHostAuthenticationForProxyCommand\n\
             Host strict\n    StrictHostKeyChecking yes\n\
             Host tofu\n    StrictHostKeyChecking accept-new\n\
             Host ask\n    StrictHostKeyChecking ask\n\
             Host unchecked\n    StrictHostKeyChecking no\n\
             Host *\n    NoHostAuthenticationForLocalhost yes\n\
             \x20   NoHostAuthenticationForProxyCommand yes\n",
        )
        .unwrap();
        let hosts = ["unconfigured", "ask", "strict", "tofu", "unchecked"];
        let args = |options: &[&str], host: &str| {
            let mut args: Vec<String> = options
                .iter()
                .flat_map(|option| ["-o".to_owned(), (*option).to_owned()])
                .collect();
            args.extend(["-F".to_owned(), config.display().to_string()]);
            args.extend(["--".to_owned(), host.to_owned()]);
            args
        };
        let given = |password: bool| {
            hosts.map(|host| host_key_options(resolved(&args(&[], host)).as_deref(), password))
        };
        let (bare, with_password) = (given(false), given(true));
        // What ssh makes of the configuration once the password's options go
        // in front, as `configured` puts them: every check back on, and none
        // refused as unknown.
        let checked = hosts.map(|host| {
            let options = host_key_options(resolved(&args(&[], host)).as_deref(), true);
            resolved(&args(&options, host))
        });
        let _ = std::fs::remove_file(&config);
        let accept = &["StrictHostKeyChecking=accept-new"][..];
        assert_eq!(bare, [accept, accept, &[], &[], &[]]);
        for ((host, options), checked) in hosts.iter().zip(&with_password).zip(&checked) {
            assert!(options.starts_with(&[
                "StrictHostKeyChecking=yes",
                "NoHostAuthenticationForLocalhost=no"
            ]));
            let checked = checked
                .as_deref()
                .unwrap_or_else(|| panic!("{host}: ssh refused the options"));
            assert_eq!(
                value_of(checked, "stricthostkeychecking"),
                Some("true"),
                "{host}"
            );
            assert_eq!(
                value_of(checked, "nohostauthenticationforlocalhost"),
                Some("no"),
                "{host}"
            );
            assert!(
                matches!(
                    value_of(checked, "nohostauthenticationforproxycommand"),
                    None | Some("no")
                ),
                "{host}"
            );
        }
    }
}
