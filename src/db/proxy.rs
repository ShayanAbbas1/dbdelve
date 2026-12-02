//! A local port forward through a SOCKS5 or HTTP CONNECT proxy, relayed in
//! process: each connection an engine opens to the forward is handed to the
//! proxy, asked for the database by name, and copied both ways.
//!
//! The database's name is sent to the proxy, never resolved here: the host is
//! often resolvable only beyond the proxy, and a lookup here would hand the
//! name to local DNS. An engine dials [`Tunnel::dial`] and keeps the server's
//! own name for TLS, as through an SSH tunnel.
//!
//! ponytail: the proxy is reached in plaintext, so SOCKS5 and Basic credentials
//! cross the network to it in the clear. TLS to the proxy itself is the upgrade.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use super::{DbError, plain_error, ssh::pump};

/// One deadline for reaching the proxy and its whole handshake, under the
/// 10 s SQL Server, MongoDB and Redis give a whole connect: a proxy that
/// stalls must fail here first, or the driver's bare timeout is all anyone
/// sees.
const REACHED_WITHIN: Duration = Duration::from_secs(8);

/// How long [`Tunnel::explain`] waits on a handshake still in flight.
const EXPLAINED_WITHIN: Duration = Duration::from_millis(500);

/// How long a drop waits to wake the accept loop with a connection of its own.
const WAKE_WITHIN: Duration = Duration::from_secs(1);

/// The pause after a failed accept, so a lasting one (no file descriptors
/// left) cannot spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// The most of an HTTP proxy's response header read before giving up on it.
const HEADER_LIMIT: usize = 16 * 1024;

/// SOCKS5 carries a name, a username and a password in a length byte each.
const SOCKS_FIELD_LIMIT: usize = 255;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProxyKind {
    #[default]
    #[serde(rename = "socks5")]
    Socks5,
    #[serde(rename = "http")]
    HttpConnect,
}

impl ProxyKind {
    fn label(self) -> &'static str {
        match self {
            Self::Socks5 => "SOCKS5",
            Self::HttpConnect => "HTTP",
        }
    }
}

/// A proxy every connection to the database goes through. The one secret is
/// the password, which the Keychain holds, never `profiles.toml`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub host: String,
    /// Required: no protocol's usual port is assumed.
    pub port: u16,
    /// Blank offers the proxy no credentials.
    #[serde(default)]
    pub user: String,
    #[serde(skip)]
    pub password: Option<String>,
}

/// By hand, so the password reaches no log line or panic message.
impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

impl Proxy {
    pub fn validate(&self) -> Result<(), String> {
        if self.host.is_empty() {
            return Err("Proxy host is blank.".into());
        }
        if self
            .host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/' || c == ',')
        {
            return Err("Proxy host must be one host name or address.".into());
        }
        if self.port == 0 {
            return Err("Proxy port is required.".into());
        }
        let password = self.password();
        if self.user.is_empty() && !password.is_empty() {
            return Err("A proxy password needs a username.".into());
        }
        match self.kind {
            ProxyKind::Socks5
                if self.user.len() > SOCKS_FIELD_LIMIT || password.len() > SOCKS_FIELD_LIMIT =>
            {
                Err(format!(
                    "A SOCKS5 proxy's username and password are at most {SOCKS_FIELD_LIMIT} \
                     bytes each."
                ))
            }
            // Basic auth ends the username at its first colon.
            ProxyKind::HttpConnect if self.user.contains(':') => {
                Err("An HTTP proxy's username cannot contain a colon.".into())
            }
            _ => Ok(()),
        }
    }

    fn password(&self) -> &str {
        self.password.as_deref().unwrap_or_default()
    }

    /// The proxy's own address, for a message to name.
    fn endpoint(&self) -> String {
        address(&self.host, self.port)
    }

    fn named(&self) -> String {
        format!("The {} proxy {}", self.kind.label(), self.endpoint())
    }
}

/// `host:port`, an IPv6 address bracketed.
fn address(host: &str, port: u16) -> String {
    let host = unbracketed(host);
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

/// Why `host` cannot be asked of a proxy, if it cannot.
pub(crate) fn target_error(host: &str, port: u16) -> Option<String> {
    if host.is_empty()
        || host.starts_with('/')
        || host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == ',')
        || port == 0
    {
        return Some(
            "A proxy reaches one TCP host and port: a Unix socket or a list of hosts cannot be \
             reached through it."
                .into(),
        );
    }
    (unbracketed(host).len() > SOCKS_FIELD_LIMIT).then(|| {
        format!(
            "The database host is longer than the {SOCKS_FIELD_LIMIT} bytes a proxy can be sent."
        )
    })
}

/// A loopback listener whose every connection is relayed through the proxy.
/// It accepts until dropped, through any error, so the port stays its own for
/// as long as an engine may dial it. Relays already running end when either
/// side closes.
pub struct Tunnel {
    local: SocketAddr,
    route: Arc<Route>,
    accepting: Option<JoinHandle<()>>,
}

/// What every relay needs: where to go, and where to leave why it could not.
struct Route {
    proxy: Proxy,
    host: String,
    port: u16,
    stopped: AtomicBool,
    /// Connections accepted whose handshake has not finished yet.
    reaching: AtomicUsize,
    /// The last handshake that failed, for [`Tunnel::explain`] to take.
    failure: Mutex<Option<String>>,
}

impl Tunnel {
    /// Forward a local port to `host:port` as the proxy reaches it. Nothing is
    /// sent to the proxy yet: a probe would cost a connection to the database.
    pub fn open(proxy: &Proxy, host: &str, port: u16) -> Result<Self, DbError> {
        proxy.validate().map_err(plain_error)?;
        if let Some(error) = target_error(host, port) {
            return Err(plain_error(error));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|error| {
            plain_error(format!(
                "Could not reserve a local port for the proxy: {error}"
            ))
        })?;
        let local = listener.local_addr().map_err(|error| {
            plain_error(format!(
                "Could not reserve a local port for the proxy: {error}"
            ))
        })?;
        let route = Arc::new(Route {
            proxy: proxy.clone(),
            host: unbracketed(host).to_owned(),
            port,
            stopped: AtomicBool::new(false),
            reaching: AtomicUsize::new(0),
            failure: Mutex::default(),
        });
        let accepting = {
            let route = route.clone();
            thread::Builder::new()
                .name("dbdelve-proxy".into())
                .spawn(move || route.accept(listener))
                .map_err(|error| plain_error(format!("Could not start the proxy: {error}")))?
        };
        tracing::info!(kind = proxy.kind.label(), "proxy forward up");
        tracing::debug!(proxy = %proxy.endpoint(), "proxy forward up");
        Ok(Self {
            local,
            route,
            accepting: Some(accepting),
        })
    }

    /// The address to dial, while the listener is still accepting: a freed
    /// port is one anything local could have bound since.
    pub fn dial(&self) -> Result<SocketAddr, DbError> {
        if self
            .accepting
            .as_ref()
            .is_some_and(|accepting| !accepting.is_finished())
        {
            return Ok(self.local);
        }
        Err(plain_error(format!(
            "{} stopped forwarding.",
            self.route.proxy.named()
        )))
    }

    /// `error`, from an engine that dialled through this proxy, followed by why
    /// the proxy would not carry it there. Without it the engine can only say
    /// that the connection closed.
    pub fn explain(&self, mut error: DbError) -> DbError {
        let deadline = Instant::now() + EXPLAINED_WITHIN;
        loop {
            // Read before the failure: a relay stores its failure before it
            // stops counting itself, so the other order could miss a failure
            // stored between the two reads.
            let reaching = self.route.reaching.load(Ordering::SeqCst);
            if let Some(failure) = self.route.failure() {
                error.message = format!("{}\n{failure}", error.message);
                return error;
            }
            if reaching == 0 || Instant::now() >= deadline {
                return error;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.route.stopped.store(true, Ordering::SeqCst);
        // A connection of our own is what wakes the blocking accept to see it.
        let woken = TcpStream::connect_timeout(&self.local, WAKE_WITHIN).is_ok();
        if let Some(accepting) = self.accepting.take()
            && (woken || accepting.is_finished())
        {
            let _ = accepting.join();
        }
        tracing::info!("proxy forward down");
    }
}

impl Route {
    /// Returning frees the port, which MongoDB's driver redials without asking
    /// [`Tunnel::dial`], so nothing but a drop returns: an accept or a thread
    /// that fails (out of file descriptors, say) is waited out and retried.
    fn accept(self: Arc<Self>, listener: TcpListener) {
        let mut failing = false;
        for client in listener.incoming() {
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            let spawned = client.and_then(|client| {
                self.reaching.fetch_add(1, Ordering::SeqCst);
                let route = self.clone();
                thread::Builder::new()
                    .name("dbdelve-proxy-relay".into())
                    .spawn(move || route.relay(client))
                    .inspect_err(|_| {
                        self.reaching.fetch_sub(1, Ordering::SeqCst);
                    })
            });
            match spawned {
                Ok(_) => failing = false,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(error) => {
                    if !failing {
                        tracing::warn!(kind = ?error.kind(), "proxy forward could not accept");
                    }
                    failing = true;
                    *self.lock_failure() = Some(format!(
                        "{} could not take a connection: {error}.",
                        self.proxy.named()
                    ));
                    thread::sleep(ACCEPT_RETRY);
                }
            }
        }
    }

    fn relay(&self, client: TcpStream) {
        let reached = self.reach();
        // A success clears an earlier failure, which a later error, one that
        // got through the proxy, must not be blamed on.
        *self.lock_failure() = match &reached {
            Ok(_) => None,
            Err(failure) => {
                tracing::warn!("proxy handshake failed");
                tracing::debug!("proxy handshake failed: {failure}");
                // Before the client closes, so the engine's error finds it.
                Some(failure.clone())
            }
        };
        self.reaching.fetch_sub(1, Ordering::SeqCst);
        if let Ok((upstream, early)) = reached {
            splice(client, upstream, &early);
        }
    }

    /// A stream to the database through the proxy, and any bytes of the
    /// database's that arrived with the proxy's answer.
    fn reach(&self) -> Result<(TcpStream, Vec<u8>), String> {
        let proxy = &self.proxy;
        let named = proxy.named();
        let deadline = Instant::now() + REACHED_WITHIN;
        let mut upstream = connect(proxy, deadline).map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => format!(
                "{named} could not be reached within {} seconds.",
                REACHED_WITHIN.as_secs()
            ),
            _ => format!("{named} could not be reached: {error}."),
        })?;
        let mut timed = Timed {
            stream: &mut upstream,
            deadline,
        };
        let early = match proxy.kind {
            ProxyKind::Socks5 => socks5(&mut timed, proxy, &self.host, self.port).map(|()| vec![]),
            ProxyKind::HttpConnect => http_connect(&mut timed, proxy, &self.host, self.port),
        }
        .map_err(|failed| format!("{named} {}.", failed.said()))?;
        upstream
            .set_read_timeout(None)
            .and_then(|()| upstream.set_write_timeout(None))
            .map_err(|error| format!("{named} could not be reached: {error}."))?;
        Ok((upstream, early))
    }

    fn failure(&self) -> Option<String> {
        self.lock_failure().take()
    }

    fn lock_failure(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The proxy's own name is resolved here, as any server's is.
fn connect(proxy: &Proxy, deadline: Instant) -> io::Result<TcpStream> {
    let addresses: Vec<_> = (unbracketed(&proxy.host), proxy.port)
        .to_socket_addrs()?
        .collect();
    connect_any(&addresses, deadline)
}

/// Each address gets an even share of what is left of the deadline, not all
/// of it, so a first address that drops packets (an AAAA record behind a
/// firewall, a dead node in a round-robin name) cannot starve the rest.
fn connect_any(addresses: &[SocketAddr], deadline: Instant) -> io::Result<TcpStream> {
    let mut last = None;
    for (tried, address) in addresses.iter().enumerate() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let remaining = u32::try_from(addresses.len() - tried).unwrap_or(u32::MAX);
        match TcpStream::connect_timeout(address, left / remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("the name resolved to no address")))
}

/// Both directions copied until either side ends. A read and write loop
/// rather than `io::copy`, as everywhere a socket is relayed (`pump`).
fn splice(mut client: TcpStream, upstream: TcpStream, early: &[u8]) {
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let (Ok(from_client), Ok(to_upstream)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    thread::spawn(move || forward(from_client, to_upstream));
    if client.write_all(early).is_ok() {
        forward(upstream, client);
    } else {
        end(&client, &upstream);
    }
}

fn forward(mut from: TcpStream, mut to: TcpStream) {
    let _ = pump(&mut from, &mut to);
    end(&from, &to);
}

/// Both ways, once either way ends: no database protocol here half-closes,
/// and a proxy that holds its side open after the driver has gone would
/// otherwise keep the other direction's read, and its thread, forever.
fn end(one: &TcpStream, other: &TcpStream) {
    let _ = one.shutdown(Shutdown::Both);
    let _ = other.shutdown(Shutdown::Both);
}

/// A handshake's stream, every read and write bounded by one deadline for the
/// whole exchange, so a proxy trickling bytes cannot hold a connect open.
struct Timed<'a> {
    stream: &'a mut TcpStream,
    deadline: Instant,
}

impl Timed<'_> {
    fn left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::ErrorKind::TimedOut.into())
        } else {
            Ok(left)
        }
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.left()?))?;
        self.stream.read(buf)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.left()?))?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Why a handshake failed, said after the proxy's name.
enum Failed {
    Io(io::Error),
    Said(String),
}

impl From<io::Error> for Failed {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Failed {
    fn said(self) -> String {
        match self {
            Self::Said(said) => said,
            Self::Io(error) => match error.kind() {
                // A read timeout is `WouldBlock` on Unix.
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    format!("did not answer within {} seconds", REACHED_WITHIN.as_secs())
                }
                io::ErrorKind::UnexpectedEof => "closed the connection during its handshake".into(),
                _ => format!("failed during its handshake: {error}"),
            },
        }
    }
}

const SOCKS_VERSION: u8 = 5;
const NO_AUTHENTICATION: u8 = 0;
const USERNAME_PASSWORD: u8 = 2;
const NO_ACCEPTABLE_METHOD: u8 = 0xFF;

/// RFC 1928's CONNECT, with RFC 1929's username and password offered when a
/// user is set.
fn socks5(
    stream: &mut (impl Read + Write),
    proxy: &Proxy,
    host: &str,
    port: u16,
) -> Result<(), Failed> {
    let not_socks = || Failed::Said("sent a reply that is not SOCKS5".into());
    let offers_credentials = !proxy.user.is_empty();
    if offers_credentials {
        stream.write_all(&[SOCKS_VERSION, 2, NO_AUTHENTICATION, USERNAME_PASSWORD])?;
    } else {
        stream.write_all(&[SOCKS_VERSION, 1, NO_AUTHENTICATION])?;
    }
    let mut chosen = [0; 2];
    stream.read_exact(&mut chosen)?;
    if chosen[0] != SOCKS_VERSION {
        return Err(not_socks());
    }
    match chosen[1] {
        NO_AUTHENTICATION => {}
        USERNAME_PASSWORD if offers_credentials => {
            let (user, password) = (proxy.user.as_bytes(), proxy.password().as_bytes());
            let mut request = Vec::with_capacity(3 + user.len() + password.len());
            request.push(1);
            request.push(user.len() as u8);
            request.extend_from_slice(user);
            request.push(password.len() as u8);
            request.extend_from_slice(password);
            stream.write_all(&request)?;
            let mut status = [0; 2];
            stream.read_exact(&mut status)?;
            if status[1] != 0 {
                return Err(Failed::Said("refused the username and password".into()));
            }
        }
        NO_ACCEPTABLE_METHOD if offers_credentials => {
            return Err(Failed::Said(
                "accepted neither no authentication nor a username and password".into(),
            ));
        }
        NO_ACCEPTABLE_METHOD => {
            return Err(Failed::Said("requires a username and password".into()));
        }
        method => {
            return Err(Failed::Said(format!(
                "chose an authentication method DBDelve did not offer ({method:#04x})"
            )));
        }
    }

    let mut request = vec![SOCKS_VERSION, 1, 0];
    request.extend_from_slice(&socks_address(host));
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request)?;
    let mut reply = [0; 4];
    stream.read_exact(&mut reply)?;
    if reply[0] != SOCKS_VERSION {
        return Err(not_socks());
    }
    if reply[1] != 0 {
        return Err(Failed::Said(format!(
            "could not connect to {}: {}",
            address(host, port),
            socks_reply(reply[1])
        )));
    }
    let bound = match reply[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut length = [0];
            stream.read_exact(&mut length)?;
            usize::from(length[0])
        }
        _ => return Err(not_socks()),
    };
    let mut ignored = [0; SOCKS_FIELD_LIMIT + 2];
    stream.read_exact(&mut ignored[..bound + 2])?;
    Ok(())
}

/// ATYP and address: an IP literal as one, anything else as a name for the
/// proxy to resolve. [`target_error`] has kept the name under 256 bytes.
fn socks_address(host: &str) -> Vec<u8> {
    match unbracketed(host).parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => [&[1][..], &ip.octets()].concat(),
        Ok(IpAddr::V6(ip)) => [&[4][..], &ip.octets()].concat(),
        Err(_) => [&[3, host.len() as u8][..], host.as_bytes()].concat(),
    }
}

/// RFC 1928's reply field.
fn socks_reply(code: u8) -> String {
    match code {
        1 => "general SOCKS server failure".into(),
        2 => "connection not allowed by ruleset".into(),
        3 => "network unreachable".into(),
        4 => "host unreachable".into(),
        5 => "connection refused".into(),
        6 => "TTL expired".into(),
        7 => "command not supported".into(),
        8 => "address type not supported".into(),
        code => format!("unassigned reply {code:#04x}"),
    }
}

/// `CONNECT host:port`, returning whatever followed the response header: it
/// is the database's, a server that speaks first having spoken.
fn http_connect(
    stream: &mut (impl Read + Write),
    proxy: &Proxy,
    host: &str,
    port: u16,
) -> Result<Vec<u8>, Failed> {
    let target = address(host, port);
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if !proxy.user.is_empty() {
        let credentials = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            proxy.user,
            proxy.password()
        ));
        request.push_str(&format!("Proxy-Authorization: Basic {credentials}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;

    let mut response = Vec::new();
    let mut chunk = [0; 1024];
    let end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        // An end split across reads starts at most two bytes back.
        let searched = response.len().saturating_sub(2);
        response.extend_from_slice(&chunk[..read]);
        if let Some(end) = header_end(&response[searched..]) {
            break searched + end;
        }
        if response.len() > HEADER_LIMIT {
            return Err(Failed::Said(format!(
                "sent a response header longer than {HEADER_LIMIT} bytes"
            )));
        }
    };

    let status = response
        .split(|&byte| byte == b'\n')
        .next()
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(|line| {
            let mut parts = line.split(' ');
            let version = parts.next()?;
            let code = parts.next()?;
            (version.starts_with("HTTP/1.") && code.len() == 3)
                .then(|| code.parse::<u16>().ok())
                .flatten()
        })
        .ok_or_else(|| Failed::Said("sent a reply that is not HTTP".into()))?;
    match status {
        200..=299 => Ok(response.split_off(end)),
        407 if proxy.user.is_empty() => Err(Failed::Said(
            "requires a username and password (407)".into(),
        )),
        // tinyproxy answers wrong credentials with a 401 and sends 407 only
        // when none were offered.
        401 | 407 if !proxy.user.is_empty() => Err(Failed::Said(format!(
            "refused the username and password ({status})"
        ))),
        code => Err(Failed::Said(format!(
            "refused to connect to {target}: HTTP {code}"
        ))),
    }
}

/// Just past the blank line that ends a header, its lines ended by CRLF or,
/// as RFC 9112 lets a recipient accept, a bare LF.
fn header_end(bytes: &[u8]) -> Option<usize> {
    (0..bytes.len()).find_map(|at| match &bytes[at..] {
        [b'\n', b'\n', ..] => Some(at + 2),
        [b'\n', b'\r', b'\n', ..] => Some(at + 3),
        _ => None,
    })
}

/// The dev stack's HTTP proxy, from `dbdelve_HTTP_PROXY_URL`
/// (`http://user:password@host:port`), for the `live_proxy_` tests.
#[cfg(test)]
pub(super) fn live_http_connect() -> Proxy {
    let url = std::env::var("dbdelve_HTTP_PROXY_URL").expect("dbdelve_HTTP_PROXY_URL is required");
    let url = url::Url::parse(&url).expect("dbdelve_HTTP_PROXY_URL should parse");
    Proxy {
        kind: ProxyKind::HttpConnect,
        host: url.host_str().expect("a proxy host").to_owned(),
        port: url.port().expect("a proxy port"),
        user: url.username().to_owned(),
        password: url.password().map(str::to_owned),
    }
}

/// `ssh -D` to the dev bastion, the SOCKS5 proxy the `live_proxy_` tests
/// connect through, for as long as this is held.
#[cfg(test)]
pub(super) struct LiveSocks {
    ssh: std::process::Child,
    pub(super) proxy: Proxy,
}

#[cfg(test)]
pub(super) fn live_socks5() -> LiveSocks {
    use std::process::{Command, Stdio};

    let config = std::env::var("dbdelve_SSH_CONFIG").expect("dbdelve_SSH_CONFIG is required");
    // Freed for ssh to bind, which leaves a moment for anything else to take
    // it: a test that loses that race fails, it never connects elsewhere.
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .expect("a free local port")
        .port();
    let ssh = Command::new("ssh")
        .args(["-F", &config, "-N", "-o", "BatchMode=yes"])
        .args(["-o", "ExitOnForwardFailure=yes", "-D"])
        .arg(format!("127.0.0.1:{port}"))
        .arg("dbdelve-bastion")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("ssh should start");
    let mut live = LiveSocks {
        ssh,
        proxy: Proxy {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port,
            ..Proxy::default()
        },
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
        if let Some(status) = live.ssh.try_wait().expect("ssh should be waitable") {
            panic!("ssh -D exited before it listened: {status}");
        }
        assert!(Instant::now() < deadline, "ssh -D never listened");
        thread::sleep(Duration::from_millis(50));
    }
    live
}

#[cfg(test)]
impl Drop for LiveSocks {
    fn drop(&mut self) {
        let _ = self.ssh.kill();
        let _ = self.ssh.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A proxy that takes one connection, lets `handshake` answer it, and then
    /// echoes, standing in for the database behind it.
    fn fake(handshake: impl FnOnce(&mut TcpStream) -> bool + Send + 'static) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            if handshake(&mut stream) {
                let mut from = stream.try_clone().unwrap();
                let _ = pump(&mut from, &mut stream);
            }
        });
        port
    }

    fn proxy(kind: ProxyKind, port: u16, user: &str, password: &str) -> Proxy {
        Proxy {
            kind,
            host: "127.0.0.1".into(),
            port,
            user: user.into(),
            password: (!password.is_empty()).then(|| password.into()),
        }
    }

    /// What reaches the database through `tunnel` after `sent`, or the
    /// driver-side error `explain` makes of a closed connection.
    fn round_trip(tunnel: &Tunnel, sent: &[u8], expected: usize) -> Result<Vec<u8>, String> {
        let mut stream = TcpStream::connect(tunnel.dial().unwrap()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(sent).unwrap();
        let mut received = vec![0; expected];
        match stream.read_exact(&mut received) {
            Ok(()) => Ok(received),
            Err(_) => Err(tunnel.explain(plain_error("closed".into())).message),
        }
    }

    /// The SOCKS5 server side: `method` chosen, credentials checked against
    /// `expected` when it is 2, then `reply`. What the client asked for is
    /// sent back on `asked`.
    fn socks_server(
        method: u8,
        expected: Option<&'static [u8]>,
        reply: u8,
        asked: std::sync::mpsc::Sender<Vec<u8>>,
    ) -> impl FnOnce(&mut TcpStream) -> bool + Send + 'static {
        move |stream| {
            let mut greeting = [0; 2];
            stream.read_exact(&mut greeting).unwrap();
            let mut methods = vec![0; usize::from(greeting[1])];
            stream.read_exact(&mut methods).unwrap();
            stream.write_all(&[5, method]).unwrap();
            if method != 0 && expected.is_none() {
                return false;
            }
            if let Some(expected) = expected {
                let mut auth = vec![0; 2];
                stream.read_exact(&mut auth).unwrap();
                let mut rest = vec![0; usize::from(auth[1]) + 1];
                stream.read_exact(&mut rest).unwrap();
                let mut password = vec![0; usize::from(*rest.last().unwrap())];
                stream.read_exact(&mut password).unwrap();
                auth.extend_from_slice(&rest);
                auth.extend_from_slice(&password);
                let accepted = auth == expected;
                stream.write_all(&[1, u8::from(!accepted)]).unwrap();
                if !accepted {
                    return false;
                }
            }
            let mut head = [0; 5];
            stream.read_exact(&mut head).unwrap();
            let mut rest = vec![0; usize::from(head[4]) + 2];
            stream.read_exact(&mut rest).unwrap();
            asked.send([&head[..], &rest].concat()).unwrap();
            stream
                .write_all(&[5, reply, 0, 1, 127, 0, 0, 1, 0, 0])
                .unwrap();
            reply == 0
        }
    }

    #[test]
    fn socks5_relays_and_sends_the_name_unresolved() {
        let (asked, request) = std::sync::mpsc::channel();
        let port = fake(socks_server(0, None, 0, asked));
        let tunnel =
            Tunnel::open(&proxy(ProxyKind::Socks5, port, "", ""), "db.internal", 5432).unwrap();
        assert_eq!(round_trip(&tunnel, b"ping", 4).unwrap(), b"ping");
        let request = request.recv().unwrap();
        assert_eq!(&request[..5], &[5, 1, 0, 3, 11]);
        assert_eq!(&request[5..16], b"db.internal");
        assert_eq!(&request[16..], &5432u16.to_be_bytes());
    }

    #[test]
    fn a_socks5_reply_is_read_to_its_end_whatever_address_it_binds() {
        let port = [0x15, 0x38];
        for reply in [
            [&[5, 0, 0, 1, 10, 0, 0, 1][..], &port].concat(),
            [&[5, 0, 0, 3, 9][..], b"proxy.lan", &port].concat(),
            [&[5, 0, 0, 4][..], &[0xFD; 16], &port].concat(),
        ] {
            let mut script = Scripted::new(&[&[5, 0], &reply, b"db"]);
            let config = proxy(ProxyKind::Socks5, 1080, "", "");
            assert!(socks5(&mut script, &config, "db.internal", 5432).is_ok());
            let mut database = vec![];
            script.read_to_end(&mut database).unwrap();
            assert_eq!(database, b"db", "{reply:?}");
        }
    }

    #[test]
    fn an_address_that_drops_packets_leaves_time_for_the_next() {
        // TEST-NET-1 (RFC 5737) routes nowhere: with a default route its SYNs
        // are dropped, and without one it fails at once.
        let dropped = SocketAddr::from(([192, 0, 2, 1], 1080));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let listening = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(connect_any(&[dropped, listening], deadline).is_ok());
    }

    #[test]
    fn a_relayed_stream_keeps_no_handshake_timeout() {
        let (asked, _request) = std::sync::mpsc::channel();
        let port = fake(socks_server(0, None, 0, asked));
        let route = Route {
            proxy: proxy(ProxyKind::Socks5, port, "", ""),
            host: "db.internal".into(),
            port: 5432,
            stopped: AtomicBool::new(false),
            reaching: AtomicUsize::new(0),
            failure: Mutex::default(),
        };
        let Ok((upstream, _)) = route.reach() else {
            panic!("the handshake failed");
        };
        assert_eq!(upstream.read_timeout().unwrap(), None);
        assert_eq!(upstream.write_timeout().unwrap(), None);
    }

    #[test]
    fn credentials_a_proxy_cannot_be_sent_are_refused() {
        let long = "a".repeat(SOCKS_FIELD_LIMIT + 1);
        let most = "a".repeat(SOCKS_FIELD_LIMIT);
        let validated =
            |kind, user: &str, password: &str| proxy(kind, 1080, user, password).validate();
        assert!(validated(ProxyKind::Socks5, &most, &most).is_ok());
        for (user, password) in [(long.as_str(), "s3cret"), ("ada", long.as_str())] {
            let error = validated(ProxyKind::Socks5, user, password).unwrap_err();
            assert!(error.contains("at most 255 bytes"), "{error}");
        }
        assert!(validated(ProxyKind::HttpConnect, &long, &long).is_ok());
        let error = validated(ProxyKind::HttpConnect, "ada:corp", "s3cret").unwrap_err();
        assert!(error.contains("cannot contain a colon"), "{error}");
    }

    #[test]
    fn an_address_is_sent_as_its_own_type() {
        assert_eq!(socks_address("10.1.2.3"), [1, 10, 1, 2, 3]);
        let mut v6 = vec![4];
        v6.extend_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
        assert_eq!(socks_address("[::1]"), v6);
        assert_eq!(socks_address("::1"), v6);
        assert_eq!(address("::1", 5432), "[::1]:5432");
    }

    #[test]
    fn socks5_credentials_are_checked() {
        for (password, accepted) in [("s3cret", true), ("wrong", false)] {
            let (asked, _request) = std::sync::mpsc::channel();
            let expected: &[u8] = b"\x01\x08ada@corp\x06s3cret";
            let port = fake(socks_server(2, Some(expected), 0, asked));
            let tunnel = Tunnel::open(
                &proxy(ProxyKind::Socks5, port, "ada@corp", password),
                "db.internal",
                5432,
            )
            .unwrap();
            let result = round_trip(&tunnel, b"ping", 4);
            if accepted {
                assert_eq!(result.unwrap(), b"ping");
            } else {
                let error = result.unwrap_err();
                assert_eq!(
                    error,
                    format!(
                        "closed\nThe SOCKS5 proxy 127.0.0.1:{port} refused the username \
                         and password."
                    )
                );
            }
        }
    }

    #[test]
    fn every_socks5_refusal_is_explained() {
        for (user, method, reply, said) in [
            ("", 0xFF, 0, "requires a username and password"),
            (
                "ada",
                0xFF,
                0,
                "accepted neither no authentication nor a username and password",
            ),
            (
                "",
                2,
                0,
                "chose an authentication method DBDelve did not offer (0x02)",
            ),
            (
                "",
                0,
                5,
                "could not connect to db.internal:5432: connection refused",
            ),
        ] {
            let (asked, _request) = std::sync::mpsc::channel();
            let port = fake(socks_server(method, None, reply, asked));
            let tunnel = Tunnel::open(
                &proxy(ProxyKind::Socks5, port, user, ""),
                "db.internal",
                5432,
            )
            .unwrap();
            let error = round_trip(&tunnel, b"ping", 4).unwrap_err();
            assert_eq!(
                error,
                format!("closed\nThe SOCKS5 proxy 127.0.0.1:{port} {said}.")
            );
        }
    }

    #[test]
    fn explain_waits_for_a_handshake_still_in_flight() {
        let (greeted, in_flight) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let port = fake(move |stream| {
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).unwrap();
            greeted.send(()).unwrap();
            held.recv().unwrap();
            stream.write_all(&[5, 0xFF]).unwrap();
            false
        });
        let tunnel =
            Tunnel::open(&proxy(ProxyKind::Socks5, port, "", ""), "db.internal", 5432).unwrap();
        let _stream = TcpStream::connect(tunnel.dial().unwrap()).unwrap();
        in_flight.recv().unwrap();
        let (explained, answer) = std::sync::mpsc::channel();
        let explaining = thread::spawn(move || {
            explained
                .send(tunnel.explain(plain_error("timed out".into())).message)
                .unwrap();
        });
        // The proxy is still holding its answer, so an explain that returned
        // now did not wait for it.
        assert!(
            answer
                .recv_timeout(Duration::from_millis(200))
                .is_err_and(|error| error == std::sync::mpsc::RecvTimeoutError::Timeout)
        );
        release.send(()).unwrap();
        assert_eq!(
            answer.recv().unwrap(),
            format!(
                "timed out\nThe SOCKS5 proxy 127.0.0.1:{port} requires a username and password."
            )
        );
        explaining.join().unwrap();
    }

    #[test]
    fn a_relay_ends_when_the_driver_does_though_the_proxy_holds_on() {
        let (asked, _request) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let serve = socks_server(0, None, 0, asked);
        let port = fake(move |stream| {
            serve(stream);
            let mut from = stream.try_clone().unwrap();
            let _ = pump(&mut from, stream);
            let _ = held.recv();
            false
        });
        let tunnel =
            Tunnel::open(&proxy(ProxyKind::Socks5, port, "", ""), "db.internal", 5432).unwrap();
        let mut stream = TcpStream::connect(tunnel.dial().unwrap()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(b"ping").unwrap();
        let mut echoed = [0; 4];
        stream.read_exact(&mut echoed).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        assert_eq!(stream.read(&mut echoed).unwrap(), 0);
        drop(release);
    }

    #[test]
    fn a_handshake_that_succeeds_clears_an_earlier_failure() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for method in [0xFF, 0] {
                let (mut stream, _) = listener.accept().unwrap();
                let (asked, _request) = std::sync::mpsc::channel();
                if socks_server(method, None, 0, asked)(&mut stream) {
                    let mut from = stream.try_clone().unwrap();
                    let _ = pump(&mut from, &mut stream);
                }
            }
        });
        let tunnel =
            Tunnel::open(&proxy(ProxyKind::Socks5, port, "", ""), "db.internal", 5432).unwrap();
        let mut refused = TcpStream::connect(tunnel.dial().unwrap()).unwrap();
        assert_eq!(refused.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(round_trip(&tunnel, b"ping", 4).unwrap(), b"ping");
        assert_eq!(
            tunnel.explain(plain_error("WRONGPASS".into())).message,
            "WRONGPASS"
        );
    }

    /// The HTTP server side: the request header sent back on `asked`, then
    /// `response` written in one piece.
    fn http_server(
        response: &'static [u8],
        asked: std::sync::mpsc::Sender<String>,
    ) -> impl FnOnce(&mut TcpStream) -> bool + Send + 'static {
        move |stream| {
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            asked.send(String::from_utf8(request).unwrap()).unwrap();
            stream.write_all(response).unwrap();
            response.starts_with(b"HTTP/1.1 200")
        }
    }

    #[test]
    fn http_connect_keeps_what_follows_the_header() {
        let (asked, request) = std::sync::mpsc::channel();
        let port = fake(http_server(
            b"HTTP/1.1 200 Connection established\r\nVia: test\r\n\r\nhello",
            asked,
        ));
        let tunnel = Tunnel::open(
            &proxy(ProxyKind::HttpConnect, port, "ada@corp", "s3cret"),
            "db.internal",
            5432,
        )
        .unwrap();
        assert_eq!(round_trip(&tunnel, b"ping", 9).unwrap(), b"helloping");
        assert_eq!(
            request.recv().unwrap(),
            "CONNECT db.internal:5432 HTTP/1.1\r\nHost: db.internal:5432\r\n\
             Proxy-Authorization: Basic YWRhQGNvcnA6czNjcmV0\r\n\r\n"
        );
    }

    /// A proxy's side of a handshake as a script: each read is handed the next
    /// piece, and what is written is kept.
    struct Scripted {
        pieces: std::collections::VecDeque<Vec<u8>>,
        written: Vec<u8>,
    }

    impl Scripted {
        fn new(pieces: &[&[u8]]) -> Self {
            Self {
                pieces: pieces.iter().map(|piece| piece.to_vec()).collect(),
                written: vec![],
            }
        }
    }

    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(mut piece) = self.pieces.pop_front() else {
                return Ok(0);
            };
            let read = piece.len().min(buf.len());
            buf[..read].copy_from_slice(&piece[..read]);
            if read < piece.len() {
                self.pieces.push_front(piece.split_off(read));
            }
            Ok(read)
        }
    }

    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What follows an HTTP proxy's header sent in `pieces`, or what is said
    /// of the proxy.
    fn answered(pieces: &[&[u8]]) -> Result<Vec<u8>, String> {
        let config = proxy(ProxyKind::HttpConnect, 3128, "", "");
        http_connect(&mut Scripted::new(pieces), &config, "db.internal", 5432).map_err(Failed::said)
    }

    #[test]
    fn an_http_header_ends_at_its_blank_line_however_it_arrives() {
        for pieces in [
            &[&b"HTTP/1.1 200 OK\r\n\r\nhello"[..]][..],
            &[b"HTTP/1.1 200 OK\r\n\r", b"\nhello"],
            &[b"HTTP/1.1 200 OK\r\n", b"\r\nhello"],
            &[b"HTTP/1.1 200 OK\n\nhello"],
            &[b"HTTP/1.1 200\n", b"\nhello"],
        ] {
            assert_eq!(answered(pieces), Ok(b"hello".to_vec()), "{pieces:?}");
        }
    }

    #[test]
    fn an_http_header_past_the_cap_is_refused() {
        let line = b"Via: a proxy that never ends its header\r\n".repeat(HEADER_LIMIT / 32);
        assert_eq!(
            answered(&[b"HTTP/1.1 200 OK\r\n", &line]),
            Err(format!(
                "sent a response header longer than {HEADER_LIMIT} bytes"
            ))
        );
    }

    #[test]
    fn every_http_refusal_is_explained() {
        for (user, response, said) in [
            (
                "",
                &b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n"[..],
                "requires a username and password (407)",
            ),
            (
                "ada",
                b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
                "refused the username and password (407)",
            ),
            (
                "ada",
                b"HTTP/1.0 401 Unauthorized\r\n\r\n",
                "refused the username and password (401)",
            ),
            (
                "",
                b"HTTP/1.1 401 Unauthorized\r\n\r\n",
                "refused to connect to db.internal:5432: HTTP 401",
            ),
            (
                "",
                b"HTTP/1.1 403 Forbidden\r\n\r\n",
                "refused to connect to db.internal:5432: HTTP 403",
            ),
            (
                "",
                b"SSH-2.0-OpenSSH\r\n\r\n",
                "sent a reply that is not HTTP",
            ),
        ] {
            let (asked, _request) = std::sync::mpsc::channel();
            let port = fake(http_server(response, asked));
            let tunnel = Tunnel::open(
                &proxy(ProxyKind::HttpConnect, port, user, ""),
                "db.internal",
                5432,
            )
            .unwrap();
            let error = round_trip(&tunnel, b"ping", 4).unwrap_err();
            assert_eq!(
                error,
                format!("closed\nThe HTTP proxy 127.0.0.1:{port} {said}.")
            );
        }
    }

    #[test]
    fn what_a_proxy_cannot_be_sent_is_refused_at_open() {
        let config = proxy(ProxyKind::Socks5, 1080, "", "");
        let long = "a".repeat(256);
        for (host, said) in [
            (long.as_str(), "longer than the 255 bytes"),
            ("/var/run/postgresql", "Unix socket"),
            ("h1,h2", "list of hosts"),
        ] {
            let Err(error) = Tunnel::open(&config, host, 5432) else {
                panic!("{host} opened");
            };
            assert!(error.message.contains(said), "{}", error.message);
        }
        let mut lonely = config.clone();
        lonely.password = Some("s3cret".into());
        assert!(Tunnel::open(&lonely, "db.internal", 5432).is_err());
    }

    #[test]
    fn dropping_the_tunnel_stops_the_listener() {
        let tunnel =
            Tunnel::open(&proxy(ProxyKind::Socks5, 1080, "", ""), "db.internal", 5432).unwrap();
        let local = tunnel.dial().unwrap();
        drop(tunnel);
        assert!(TcpStream::connect(local).is_err());
    }
}
