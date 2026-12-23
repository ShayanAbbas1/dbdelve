//! The MongoDB boundary.
//!
//! The driver is async on tokio, so each connection owns a runtime and blocks
//! on it from the background thread every call already runs on, as `mssql.rs`
//! does. Unlike that one the runtime is multi-threaded, with one worker: the
//! driver spawns tasks of its own -- a monitor per server, pool maintenance --
//! that have to keep running between calls, and a current-thread runtime only
//! drives them inside a `block_on`. Nothing tokio-shaped leaves this module.
//!
//! There is no connection mutex. The client is a pool, safe to share, so a
//! catalog load does not queue behind a slow statement the way it does on the
//! engines with one socket. Several statements can be in flight at once, so a
//! run goes out under the tab's [`CancelToken`], as on Snowflake, and Cancel
//! stops only that run's.
//!
//! A statement is never sent as typed: there is no JavaScript to send it to.
//! `mql` reads it into a method and literals, and each method is run as the
//! server command mongosh would send for it.

use std::collections::{HashMap, HashSet};
use std::future::IntoFuture;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::TryStreamExt;
use mongodb::bson::oid::ObjectId;
use mongodb::bson::{
    Binary, Bson, DateTime, Document, RawDocument, RawDocumentBuf, Regex, Timestamp, Uuid, doc,
};
use mongodb::error::{Error, ErrorKind};
use mongodb::event::{EventHandler, sdam::SdamEvent};
use mongodb::options::{
    ClientOptions, ConnectionString, Credential, HostInfo, ServerAddress, Tls, TlsOptions,
};
use mongodb::{Client, ClientSession, Database};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use time::OffsetDateTime;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

use super::tunnel::{Tunnel, tunnelled};
use super::{
    ApplyOutcome, ApplyStage, CancelToken, Catalog, Cell, Column, ColumnDefinition, DbError, Drift,
    EditTarget, Fetch, FetchedCell, Index, IndexKind, MISSING, NamedDefinition, Properties,
    QueryResult, Relation, RelationKind, Row, Schema, ServerConfig, Sizes, SslMode, Statistics,
    StepKind, Stopped, Structure, VerifiedStep, aws, plain_error,
};
use crate::mql::{self, Arg, Call, CursorMethod, DbMethod, Method, Show, Target, Value};

/// The port the server listens on when the profile does not say.
pub(super) const DEFAULT_PORT: u16 = 27017;

/// How long a connect waits for a server to answer, TLS and login included.
/// The driver's own default is thirty seconds of "Connecting…".
const CONNECT_TIMEOUT_SECONDS: u64 = 10;

/// How many documents a structure is inferred from. A collection has no
/// declared columns, so its shape is whatever this many of them say.
const SAMPLE_SIZE: i32 = 1000;

/// The server's code for a collection or database that does not exist.
const NAMESPACE_NOT_FOUND: i32 = 26;

/// The order a field's types are joined in. Null last, so a field that is
/// sometimes null reads as `string | null`.
const TYPE_ORDER: [&str; 21] = [
    "objectId",
    "string",
    "int",
    "long",
    "double",
    "decimal",
    "bool",
    "date",
    "object",
    "array",
    "binData",
    "regex",
    "javascript",
    "timestamp",
    "minKey",
    "maxKey",
    "javascriptWithScope",
    "symbol",
    "dbPointer",
    "undefined",
    "null",
];

/// What a MongoDB profile connects with: a server engine's fields plus what
/// a connection string carries that they do not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MongoConfig {
    /// `host` may be a comma-separated seed list (`h1:27017,h2:27018`), and
    /// `user` may be blank: an unauthenticated server is an ordinary one.
    pub server: ServerConfig,
    /// `mongodb+srv`: `server.host` is a DNS name whose SRV records list the
    /// servers.
    pub srv: bool,
    /// The connection string's options (`authSource=admin&replicaSet=rs0`),
    /// passed to the driver as typed. The keys the profile's own fields decide
    /// (`tls*`, and `directConnection` through a tunnel) are refused here
    /// rather than quietly overridden.
    pub options: String,
    /// The database the profile named before Select Database first moved it,
    /// which stays the connection string's database: the driver authenticates
    /// against that one unless `options` names an `authSource`, so a user
    /// defined in one database can still log in once moved to another. `None`
    /// until the first switch.
    pub login_database: Option<String>,
    /// The AWS profile whose credentials sign a `MONGODB-AWS` login, and the
    /// region they are resolved in. Blank is the AWS SDK's default chain, and
    /// the region it finds. Neither is a connection-string option, and
    /// neither reaches the driver's URI. Unread under any other mechanism.
    pub aws_profile: String,
    pub aws_region: String,
}

impl MongoConfig {
    /// Whether the login is signed with credentials the AWS SDK resolves.
    pub fn signs_with_aws(&self) -> bool {
        uses_aws_iam(&self.options)
    }

    /// Why a user or password beside the mechanism is refused: the driver
    /// would sign with them as an AWS access key and its secret, and DBDelve
    /// keeps neither. A saved password is not one: it is never read here.
    pub fn aws_keys(&self) -> Option<String> {
        let server = &self.server;
        let keyed = !server.user.is_empty() || !server.password.is_empty();
        (self.signs_with_aws() && keyed).then(|| {
            "User and Password would be an AWS access key and its secret, and DBDelve does \
             not log in with keys kept in a connection. Clear them and name an AWS profile \
             that holds the keys instead."
                .to_string()
        })
    }

    pub fn endpoint(&self) -> String {
        match self.srv {
            true => self.server.host.clone(),
            false => self.server.endpoint(),
        }
    }

    fn seed_list(&self) -> bool {
        self.server.host.contains(',')
    }

    /// Move onto `database`, keeping the login where it was.
    pub(super) fn set_database(&mut self, database: String) {
        self.login_database
            .get_or_insert_with(|| self.server.database.clone());
        self.server.database = database;
    }
}

/// A `mongodb://` or `mongodb+srv://` URL. The driver reads the address and
/// checks the options; what is left to do here is take the TLS keys out into
/// the profile's mode and keep the rest as typed.
pub fn config_from_url(url: &str) -> Result<MongoConfig, String> {
    let (address, query) = url.split_once('?').unwrap_or((url, ""));
    // A username holding an `@` (hard rule 5), typed rather than escaped. The
    // last `@` ends the credentials, which is where the driver splits too; it
    // only refuses the others.
    let address = match address.rsplit_once('@') {
        Some((credentials, rest)) => format!("{}@{rest}", credentials.replace('@', "%40")),
        None => address.to_string(),
    };

    let mut tls = None;
    let mut unchecked = false;
    let mut any_name = false;
    let mut root_certificate = None;
    let mut passed = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = super::percent_decoded(value)?;
        let flag = || match value.to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(format!(
                "Connection URL parameter {key}={value} is not true or false."
            )),
        };
        match key.to_ascii_lowercase().as_str() {
            "tls" | "ssl" => tls = Some(flag()?),
            "tlsinsecure" | "tlsallowinvalidcertificates" => unchecked |= flag()?,
            "tlsallowinvalidhostnames" => any_name |= flag()?,
            "tlscafile" => root_certificate = Some(value).filter(|path| !path.is_empty()),
            lowered if lowered.starts_with("tls") => {
                return Err(format!(
                    "Connection URL parameter {key} is not one dbdelve can pass to MongoDB."
                ));
            }
            _ => passed.push(pair),
        }
    }
    let options = passed.join("&");
    // Before the driver reads them: what it cannot parse it quotes back.
    if let Some(secret) = aws_secret_in(&options) {
        return Err(secret);
    }

    let parsed = ConnectionString::parse(match options.is_empty() {
        true => address.clone(),
        false => format!("{address}?{options}"),
    })
    .map_err(|error| format!("Connection URL is invalid: {}", error.kind))?;

    let (host, port, srv) = match parsed.host_info {
        HostInfo::DnsRecord(name) => (name, None, true),
        HostInfo::HostIdentifiers(hosts) => match hosts.as_slice() {
            [ServerAddress::Tcp { host, port }] => (host.clone(), *port, false),
            // As written: the driver unbrackets an IPv6 seed, and a list needs
            // the brackets back to read its ports.
            [_, _, ..] => (seeds_as_written(&address), None, false),
            _ => return Err("Connection URL does not name a host and port.".into()),
        },
        _ => return Err("Connection URL does not name a host.".into()),
    };

    let tls_keys = unchecked || any_name || root_certificate.is_some();
    let sslmode = match tls {
        Some(false) if tls_keys => {
            return Err("Connection URL sets tls=false beside options for TLS.".into());
        }
        Some(false) => SslMode::Disable,
        // A seed list's TLS is off unless asked for, and dbdelve's default
        // tries it anyway; an SRV name's is on, so its URL means verified.
        // Not for an AWS IAM login, which hands the server a session token:
        // its URL means verified whatever the scheme.
        None if !srv && !tls_keys && !uses_aws_iam(&options) => SslMode::default(),
        Some(true) | None if unchecked => SslMode::Require,
        Some(true) | None if any_name => SslMode::VerifyCa,
        Some(true) | None => SslMode::VerifyFull,
    };
    let credential = parsed.credential.unwrap_or_default();
    // The form sends no user under AWS IAM, so keys pasted here would be
    // dropped and the login made as whoever the default chain finds.
    // Read off the URL as written: the driver drops a password that has no
    // user before it, and with it the sign that keys were meant.
    let authority = address.split_once("://").map_or("", |(_, rest)| rest);
    let authority = authority.split(['/', '?']).next().unwrap_or_default();
    if uses_aws_iam(&options) && authority.contains('@') {
        return Err(
            "Connection URL carries AWS access keys, which DBDelve does not store. Remove them \
             from the URL and name an AWS profile that holds them instead."
                .into(),
        );
    }

    Ok(MongoConfig {
        server: ServerConfig {
            host,
            port,
            database: parsed.default_database.unwrap_or_default(),
            user: credential.username.unwrap_or_default(),
            password: credential.password.unwrap_or_default(),
            password_command: None,
            sslmode,
            root_certificate: root_certificate.filter(|_| sslmode.checks_certificate()),
            client_certificate: None,
            client_key: None,
            // A URL has nowhere to say either; the form is where they are set.
            statement_timeout: 0,
            ssm: None,
            proxy: None,
            kubernetes: None,
            cloud_sql: None,
            ssh: None,
            schema: None,
            time_zone: None,
            properties: Properties::default(),
            read_only: false,
        },
        srv,
        options,
        login_database: None,
        aws_profile: String::new(),
        aws_region: String::new(),
    })
}

/// The hosts between the credentials and the path, exactly as the URL spelled
/// them.
fn seeds_as_written(address: &str) -> String {
    let after_scheme = address.split_once("://").map_or(address, |(_, rest)| rest);
    let after_credentials = after_scheme
        .rsplit_once('@')
        .map_or(after_scheme, |(_, rest)| rest);
    after_credentials
        .split_once('/')
        .map_or(after_credentials, |(hosts, _)| hosts)
        .to_string()
}

/// The connection string the driver is handed: the profile's fields
/// percent-encoded into it, and its options as typed, so the driver reads
/// `authSource` and the rest exactly as it would from a URL.
fn connection_string(config: &MongoConfig) -> Result<String, DbError> {
    let server = &config.server;
    let host = server.host.trim();
    if host.is_empty() || host.contains(['@', '/', '?', '#']) || host.contains(char::is_whitespace)
    {
        return Err(plain_error(format!(
            "Host {host} is not a host name or a list of them."
        )));
    }
    let hosts = match (config.srv || config.seed_list(), server.port) {
        (true, Some(_)) => {
            return Err(plain_error(
                "A port belongs in the host list for a seed list, and an SRV name takes none."
                    .into(),
            ));
        }
        (true, None) => host.to_string(),
        (false, port) => {
            // An IPv6 address, which a URI brackets; one colon is a port.
            let host = match host.matches(':').count() > 1 && !host.starts_with('[') {
                true => format!("[{host}]"),
                false => host.to_string(),
            };
            match port {
                Some(port) => format!("{host}:{port}"),
                None => host,
            }
        }
    };
    let encoded = |text: &str| utf8_percent_encode(text, NON_ALPHANUMERIC).to_string();
    // A password only beside a user. Blank is not sent at all: the server
    // refuses an empty one, and the mechanisms that take none (X.509, AWS from
    // the environment) are told apart from SCRAM by its absence.
    let credentials = match (server.user.as_str(), server.password.as_str()) {
        ("", _) => String::new(),
        (user, "") => format!("{}@", encoded(user)),
        (user, password) => format!("{}:{}@", encoded(user), encoded(password)),
    };
    let scheme = match config.srv {
        true => "mongodb+srv",
        false => "mongodb",
    };
    let options = config.options.trim().trim_start_matches('?');
    // Said rather than left to the driver's default, which an SRV name's TXT
    // record overrides with the source its password logins use.
    let sourced = option_pairs(options).any(|(_, key, _)| key.eq_ignore_ascii_case("authSource"));
    let source = match uses_aws_iam(options) && !sourced {
        true => "&authSource=%24external",
        false => "",
    };
    Ok(format!(
        "{scheme}://{credentials}{hosts}/{}?{options}{source}",
        encoded(config.login_database.as_deref().unwrap_or(&server.database))
    ))
}

/// The keys in `options` that pick which servers and database are read,
/// lowercased, sorted and joined, for `ConnectionConfig::retargets`: a
/// timeout or an app name reaches the same data, and is left out so that
/// changing one keeps what was staged against it.
pub(super) fn target_options(options: &str) -> String {
    const TARGET: [&str; 6] = [
        // Who reads is part of what is read: X.509 and AWS IAM share a source.
        "authmechanism",
        "authsource",
        "directconnection",
        "loadbalanced",
        "replicaset",
        "srvservicename",
    ];
    let mut kept: Vec<String> = options
        .trim()
        .trim_start_matches('?')
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let key = key.trim().to_ascii_lowercase();
            TARGET
                .contains(&key.as_str())
                .then(|| format!("{key}={}", value.trim()))
        })
        .collect();
    kept.sort();
    kept.join("&")
}

/// Said by the form before it saves, and by the connect for a profile no form
/// wrote.
pub const AWS_NEEDS_TLS: &str = "Encryption is off, and an AWS IAM login sends AWS credentials to \
                                 the server: it is made only over TLS. Pick another Encryption \
                                 setting.";

/// What the Authentication picker writes into `options` for AWS IAM.
const AWS_IAM_OPTIONS: &str = "authMechanism=MONGODB-AWS&authSource=%24external";

fn option_pairs(options: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    options
        .trim()
        .trim_start_matches('?')
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            // A space beside a key must not hide it from what looks for it.
            (pair, key.trim(), value)
        })
}

/// Whether `options` asks for the login signed with AWS credentials. The
/// options are the one place the mechanism is written: the form's picker reads
/// it from them and writes it into them, so the two cannot disagree.
pub fn uses_aws_iam(options: &str) -> bool {
    option_pairs(options)
        .any(|(_, key, value)| key.eq_ignore_ascii_case("authMechanism") && decodes_to(value, AWS))
}

/// The mechanism's name, as the driver reads it: exactly, once decoded.
const AWS: &str = "MONGODB-AWS";

/// The driver percent-decodes an option's value before it reads it, leaving
/// what does not decode as written, so a value is compared the same way.
fn option_value(value: &str) -> std::borrow::Cow<'_, str> {
    percent_decode_str(value).decode_utf8_lossy()
}

fn decodes_to(value: &str, wanted: &str) -> bool {
    option_value(value) == wanted
}

/// Why `options` cannot be kept, when it carries an AWS session token: the
/// options are written to the profile file as typed, and a token is a secret.
pub fn aws_secret_in(options: &str) -> Option<String> {
    option_pairs(options)
        .any(|(_, key, value)| {
            key.eq_ignore_ascii_case("authMechanismProperties")
                && option_value(value)
                    .to_ascii_uppercase()
                    .contains("AWS_SESSION_TOKEN")
        })
        .then(|| {
            "Options carries an AWS session token, which DBDelve does not store. Remove it and \
             name an AWS profile that holds the credentials instead."
                .to_string()
        })
}

/// `options` with AWS IAM turned on or off and every other option as typed.
/// On replaces whatever mechanism and source were there, so neither key is
/// ever written twice; off takes out only what on wrote.
pub fn with_aws_iam(options: &str, on: bool) -> String {
    // Nothing of AWS IAM's to take out: `$external` is X.509's source too.
    if !on && !uses_aws_iam(options) {
        return options.to_string();
    }
    let external = |value| decodes_to(value, "$external");
    option_pairs(options)
        .filter(|(_, key, value)| {
            let mechanism = key.eq_ignore_ascii_case("authMechanism");
            let source = key.eq_ignore_ascii_case("authSource");
            match on {
                true => !(mechanism || source),
                false => !(mechanism && decodes_to(value, AWS) || source && external(value)),
            }
        })
        .map(|(pair, ..)| pair)
        .chain(on.then_some(AWS_IAM_OPTIONS))
        .collect::<Vec<_>>()
        .join("&")
}

/// A key in `options` that the profile's own fields decide, named in the
/// error rather than silently overridden by them.
/// `through` names the tunnel or proxy the profile connects through, if any.
fn owned_option(options: &str, through: Option<&str>) -> Option<String> {
    options
        .trim()
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let lowered = key.to_ascii_lowercase();
            if lowered.starts_with("tls") || lowered == "ssl" {
                Some(format!(
                    "Options sets {key}, which the Encryption setting decides on MongoDB."
                ))
            } else if let Some(through) = through
                && lowered == "directconnection"
                && !value.eq_ignore_ascii_case("true")
            {
                Some(format!(
                    "Options sets {key}={value}, but through {through} DBDelve reaches one \
                     server, so the connection is direct."
                ))
            } else {
                None
            }
        })
}

/// Have the driver sign `credential`'s logins with what `provider` resolves,
/// once it is seen to resolve: without this the driver falls back to its own
/// default chain, which is another identity.
async fn signed_by(
    credential: &mut Credential,
    provider: &Arc<aws::Provider>,
) -> Result<(), String> {
    provider.check().await?;
    let shared: Arc<dyn ProvideCredentials> = provider.clone();
    credential.aws_credential_provider = Some(SharedCredentialsProvider::new(shared));
    Ok(())
}

/// dbdelve's five rungs as the driver's TLS settings.
///
/// The driver's rustls offers no way to skip the hostname check alone, so
/// `verify-ca` checks the name too: stricter than asked, never weaker. Without
/// a named root it verifies against webpki-roots rather than the platform
/// store, as MySQL does, and fails loudly where the two disagree.
fn tls(server: &ServerConfig) -> Tls {
    match server.sslmode {
        SslMode::Disable => Tls::Disabled,
        SslMode::Prefer | SslMode::Require => Tls::Enabled(
            TlsOptions::builder()
                .allow_invalid_certificates(true)
                .build(),
        ),
        SslMode::VerifyCa | SslMode::VerifyFull => Tls::Enabled(
            TlsOptions::builder()
                .ca_file_path(
                    server
                        .root_certificate
                        .as_deref()
                        .map(crate::store::home_expanded),
                )
                .build(),
        ),
    }
}

/// Whether `prefer` may answer `error` by dialling again without TLS. Never
/// for a login signed with AWS credentials: it carries a session token.
fn retries_in_plaintext(server: &ServerConfig, signs_with_aws: bool, error: &Error) -> bool {
    server.sslmode == SslMode::Prefer && !signs_with_aws && tls_not_offered(error)
}

/// Whether a failed TLS handshake means the server speaks no TLS at all, which
/// is the one failure `prefer` answers by trying plaintext. A refused or
/// unanswered connect is not: it would fail the same way again.
fn tls_not_offered(error: &Error) -> bool {
    matches!(
        &*error.kind,
        ErrorKind::Io(io) if matches!(
            io.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::InvalidData
                | std::io::ErrorKind::ConnectionReset
        )
    )
}

/// The one forwarded port reaches one server, so neither a list of them nor
/// the ones an SRV record names can be reached through it; and the driver
/// checks a certificate's name against the address it dials, which through a
/// tunnel is the loopback, as on MySQL. `verify-ca` checks the name here too.
fn unreachable_through_a_tunnel(config: &MongoConfig) -> Option<DbError> {
    let server = &config.server;
    if !server.has_tunnel() {
        return None;
    }
    if config.srv || config.seed_list() {
        return Some(plain_error(format!(
            "A seed list or an SRV name cannot be reached through {}: DBDelve forwards one \
             port to one server through it.",
            server.transport()
        )));
    }
    server.sslmode.checks_certificate().then(|| {
        plain_error(format!(
            "sslmode={} cannot be honoured through {} on MongoDB: the driver checks the \
             certificate against the address it dials, which is the forward's loopback \
             address rather than {}.",
            server.sslmode.as_str(),
            server.transport(),
            server.host
        ))
    })
}

/// The runtime and the client it drives, and the tunnel they dial through.
struct Driver {
    /// `None` only inside `drop`.
    client: Option<Client>,
    runtime: Runtime,
    _tunnel: Option<Arc<Tunnel>>,
    /// The AWS identity the client logs in with, under `MONGODB-AWS`.
    aws: Option<Arc<aws::Provider>>,
}

impl Driver {
    /// `error` as the user reads it. A login on a socket the pool opened
    /// later, whose credentials would not refresh, is told by the driver only
    /// as having failed; the provider knows why.
    fn said(&self, error: &Error) -> DbError {
        aws_failure(self.aws.as_ref(), error)
            .map_or_else(|| statement_error(&error.kind), plain_error)
    }
}

/// Why the credentials did not resolve, when `error` is a login they failed.
fn aws_failure(aws: Option<&Arc<aws::Provider>>, error: &Error) -> Option<String> {
    matches!(&*error.kind, ErrorKind::Authentication { .. })
        .then(|| aws?.failure())
        .flatten()
}

impl Drop for Driver {
    /// Dropping the last client spawns the task that ends its server sessions,
    /// which panics outside a runtime.
    fn drop(&mut self) {
        let _entered = self.runtime.enter();
        self.client.take();
    }
}

type Stops = HashMap<String, (Bson, oneshot::Sender<()>)>;

/// A live connection. Cloneable so a background task can take one without
/// borrowing the view.
#[derive(Clone)]
pub struct Connection {
    driver: Arc<Driver>,
    /// The database the profile is in, and the explorer's one schema. Blank
    /// is none, as on MySQL: there is no login default to land in.
    database: String,
    /// The profile's statement timeout in seconds, or 0: the client-side bound
    /// [`Connection::call`] puts on every round trip.
    timeout: u32,
    /// Each user statement in flight, by its handle on the [`CancelToken`],
    /// with the id of the server session it runs in and the sender that drops
    /// it here once Cancel has asked the server to stop it.
    stops: Arc<Mutex<Stops>>,
}

impl Connection {
    /// A session on `database`, for the (connection, database) pair: the
    /// same client and login, reading `database` where this one reads its
    /// own, so the one never follows the other. The statements in flight are
    /// its own to stop. It carries no read-only hold; the gate holds every
    /// statement to reads here.
    pub(super) fn on_database(&self, database: &str) -> Self {
        Self {
            database: database.to_string(),
            stops: Arc::default(),
            ..self.clone()
        }
    }

    pub fn open(config: &MongoConfig) -> Result<Self, DbError> {
        if config.server.ssm.is_some() {
            return Err(plain_error("SSM is not supported on MongoDB: its background connections cannot check tunnel liveness before opening sockets.".into()));
        }
        if config.server.kubernetes.is_some() {
            return Err(plain_error("Kubernetes port forwarding is not supported on MongoDB: its background connections cannot check tunnel liveness before opening sockets.".into()));
        }
        if config.server.cloud_sql.is_some() {
            return Err(plain_error(
                "Cloud SQL runs Postgres, MySQL and SQL Server, not MongoDB.".into(),
            ));
        }
        let server = &config.server;
        if let Some(secret) = aws_secret_in(&config.options).or_else(|| config.aws_keys()) {
            return Err(plain_error(secret));
        }
        // The login carries an AWS session token and a signed request, so it
        // is made over TLS or not at all: stricter than asked, never weaker.
        if config.signs_with_aws() && server.sslmode == SslMode::Disable {
            return Err(plain_error(AWS_NEEDS_TLS.into()));
        }
        if let Some(error) = owned_option(
            &config.options,
            server.has_tunnel().then(|| server.transport()),
        ) {
            return Err(plain_error(error));
        }
        // Before the tunnel, which may have cost a hardware-key touch.
        if let Some(error) = unreachable_through_a_tunnel(config) {
            return Err(error);
        }
        let connection_string = connection_string(config)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("dbdelve-mongodb")
            .enable_all()
            .build()
            .map_err(|error| plain_error(format!("Could not start the connection: {error}")))?;

        let signs_with_aws = config.signs_with_aws();

        tunnelled(server, DEFAULT_PORT, |tunnel| {
            let dial = tunnel.as_deref().map(Tunnel::dial).transpose()?;
            let (client, aws) = guarded(|| {
                runtime.block_on(async {
                    let mut options = ClientOptions::parse(connection_string)
                        .await
                        .map_err(|error| plain_error(error.kind.to_string()))?;
                    let aws = match (signs_with_aws, &mut options.credential) {
                        (true, Some(credential)) => {
                            let provider = Arc::new(
                                aws::Provider::new(&config.aws_profile, &config.aws_region).await,
                            );
                            signed_by(credential, &provider)
                                .await
                                .map_err(plain_error)?;
                            Some(provider)
                        }
                        _ => None,
                    };
                    // A login whose credentials stopped resolving after the
                    // check, which the provider can explain and the driver
                    // cannot.
                    let refused = |error: &Error, tls| match aws_failure(aws.as_ref(), error) {
                        Some(failure) => plain_error(failure),
                        None => connect_error(error, config, tls),
                    };
                    let bound = Duration::from_secs(CONNECT_TIMEOUT_SECONDS);
                    options.app_name.get_or_insert_with(|| "DBDelve".into());
                    options.server_selection_timeout.get_or_insert(bound);
                    options.connect_timeout.get_or_insert(bound);
                    if let Some(dial) = dial {
                        options.hosts = vec![ServerAddress::Tcp {
                            host: dial.ip().to_string(),
                            port: Some(dial.port()),
                        }];
                        options.direct_connection = Some(true);
                    }
                    let tls = tls(server);
                    let client = match attempt(options.clone(), tls.clone()).await {
                        // `prefer` is the one rung where plaintext is
                        // reachable, and only from a server that offers no
                        // TLS: a TLS hello sent to one is closed unanswered.
                        // Not for an AWS login, as above: it fails here.
                        Err(error) if retries_in_plaintext(server, signs_with_aws, &error) => {
                            attempt(options, Tls::Disabled)
                                .await
                                .map_err(|error| refused(&error, false))
                        }
                        other => {
                            other.map_err(|error| refused(&error, matches!(tls, Tls::Enabled(_))))
                        }
                    }?;
                    Ok::<_, DbError>((client, aws))
                })
            })??;
            Ok(Self {
                driver: Arc::new(Driver {
                    client: Some(client),
                    runtime,
                    _tunnel: tunnel,
                    aws,
                }),
                database: server.database.clone(),
                timeout: server.statement_timeout,
                stops: Arc::default(),
            })
        })
    }

    fn client(&self) -> &Client {
        self.driver
            .client
            .as_ref()
            .expect("taken only when the driver drops")
    }

    fn database(&self) -> Database {
        self.client().database(&self.database)
    }

    /// One driver call, blocked on, under the statement timeout when there is
    /// one, and with a driver panic reported rather than unwinding through the
    /// background thread.
    fn call<T>(
        &self,
        operation: impl IntoFuture<Output = mongodb::error::Result<T>>,
    ) -> Result<T, DbError> {
        let timeout = self.timeout;
        guarded(|| {
            self.driver.runtime.block_on(async {
                let outcome = match timeout {
                    0 => operation.await,
                    seconds => tokio::time::timeout(
                        Duration::from_secs(u64::from(seconds)),
                        operation.into_future(),
                    )
                    .await
                    .map_err(|_| plain_error(super::stopped_waiting(seconds)))?,
                };
                outcome.map_err(|error| self.driver.said(&error))
            })
        })?
    }

    /// Run the statements in `text` in turn and keep the last one's result,
    /// as a Postgres submission of several keeps its last set. The run path
    /// sends one at a time; this is for a selection `mql` reads as more.
    ///
    /// A cursor's documents are kept to `fetch`'s limit ([`read_cursor`]), and
    /// none are fed: a later document can bring a field no earlier one had, so
    /// the columns are not known until the last one is in.
    pub fn query(
        &self,
        text: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let statements = mql::parse(text).map_err(|error| DbError {
            message: error.message,
            position: Some(error.at),
        })?;
        let started = Instant::now();
        let mut result = QueryResult::default();
        for (at, statement) in statements.iter().enumerate() {
            // Nothing brackets several statements, so a failure past the
            // first leaves the ones before it applied.
            result = Run::start(self, cancel)
                .and_then(|run| self.statement(&statement.target, run, fetch))
                .map_err(|error| match at {
                    0 => error,
                    1 => DbError {
                        message: format!(
                            "Statement 2 of {} failed after statement 1 had run: {}",
                            statements.len(),
                            error.message
                        ),
                        ..error
                    },
                    ran => DbError {
                        message: format!(
                            "Statement {} of {} failed after statements 1 to {ran} had run: {}",
                            ran + 1,
                            statements.len(),
                            error.message
                        ),
                        ..error
                    },
                })?;
        }
        // A result cut at the limit holds how long the run went on past its
        // last kept row, which is not the wait for the rows shown.
        result.elapsed = started.elapsed().saturating_sub(result.elapsed);
        Ok(result)
    }

    /// Applies `steps` one statement at a time, with no transaction: every
    /// step's document is read again by `_id` and compared with the document as
    /// it was fetched ([`document_drift`]) before anything is written, then
    /// each write is sent in order and its count, the server's own `n`, must be
    /// one. The first failure or other count stops the rest unsent.
    ///
    /// What the outcome says about how far it got is on [`ApplyOutcome`]: here
    /// the steps before the one named were applied, and none after it was sent.
    /// A write that failed is told by what answered it: a refusal the server
    /// sent ([`ApplyStage::Write`]) applied nothing, a write concern error
    /// ([`ApplyStage::Concern`]) follows a write that applied, and a failure
    /// nothing answered, the connection's or a Cancel's or the timeout's on its
    /// way, is [`ApplyStage::Unanswered`]: it may have applied.
    /// `proceed` is not asked: each statement registers its own run in
    /// `cancel` ([`Run::start`]), so a Cancel between two of them stops the
    /// sequence there.
    ///
    /// Every write is checked against [`mql::is_generated_write`] and every
    /// read against [`mql::browse::is_generated_read`] first, whoever built
    /// the steps, and a statement that fails either leaves the whole draft
    /// unsent.
    // ponytail: with no transaction, a document another client changes between
    // its re-read and its write is overwritten: the compare sees a change made
    // since the fetch, not one made in those milliseconds. The count still
    // sees a document that vanished in that window. The upgrade is a session
    // transaction, which needs a replica set; the compose server is
    // standalone, so it is deferred.
    pub fn apply_verified(&self, steps: &[VerifiedStep], cancel: &CancelToken) -> ApplyOutcome {
        if steps.is_empty() {
            return ApplyOutcome::Applied {
                affected: 0,
                read_backs: Vec::new(),
            };
        }
        let Some(prepared) = steps.iter().map(prepared).collect::<Option<Vec<_>>>() else {
            return ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                error: plain_error(
                    "dbdelve refused to run a statement it wrote itself: the draft and its \
                     statements do not match."
                        .into(),
                ),
            };
        };
        let send = |target: &Target| {
            Run::start(self, cancel).and_then(|run| self.statement(target, run, Fetch::default()))
        };

        let mut drifted = Vec::new();
        for (index, (step, prepared)) in steps.iter().zip(&prepared).enumerate() {
            let Some(read) = &prepared.reread else {
                continue;
            };
            match send(read) {
                Ok(result) => drifted
                    .extend(document_drift(&step.before, &result).map(|drift| (index, drift))),
                Err(error) => {
                    return ApplyOutcome::Failed {
                        stage: ApplyStage::Reread(index),
                        error,
                    };
                }
            }
        }
        if !drifted.is_empty() {
            return ApplyOutcome::Drifted(drifted);
        }

        let (mut affected, mut read_backs) = (0, Vec::new());
        for (index, prepared) in prepared.iter().enumerate() {
            // A Cancel before the write went out sent nothing.
            let run = match Run::start(self, cancel) {
                Ok(run) => run,
                Err(error) => {
                    return ApplyOutcome::Failed {
                        stage: ApplyStage::Write(index),
                        error,
                    };
                }
            };
            ANSWERED.set(None);
            let count = match self.statement(&prepared.write, run, Fetch::default()) {
                Ok(result) => result.rows_affected,
                Err(error) => {
                    let stage = match ANSWERED.take() {
                        Some(Answered::Refused) => ApplyStage::Write(index),
                        Some(Answered::Applied) => ApplyStage::Concern(index),
                        None => ApplyStage::Unanswered(index),
                    };
                    return ApplyOutcome::Failed { stage, error };
                }
            };
            if count != Some(1) {
                return ApplyOutcome::Miscounted { step: index, count };
            }
            affected += 1;
            if let Some(read) = &prepared.read_back {
                match send(read) {
                    Ok(result) => read_backs.push((index, result)),
                    Err(error) => {
                        return ApplyOutcome::Failed {
                            stage: ApplyStage::ReadBack(index),
                            error,
                        };
                    }
                }
            }
        }
        ApplyOutcome::Applied {
            affected,
            read_backs,
        }
    }

    /// Ask the server to stop every statement running under `cancel`, then
    /// drop each one here whether or not the server found it: one still on its
    /// way there has nothing to kill yet. The client's pool is untouched, so
    /// the session carries on.
    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        // A catalog read goes out with no session of its own to end, so
        // nothing here stops it; it ends at the statement timeout.
        if cancel.has_untracked() {
            let _ = cancel.0.lock().map(|mut running| running.asked = true);
            return Err(plain_error(
                "A catalog read is not one the server can be asked to stop.".into(),
            ));
        }
        let handles = cancel
            .0
            .lock()
            .map(|mut running| {
                running.asked = true;
                running.handles.clone()
            })
            .unwrap_or_default();
        handles
            .iter()
            .map(|handle| {
                let killed = self.kill(handle);
                if let Some((_, stop)) = lock(&self.stops).remove(handle) {
                    let _ = stop.send(());
                }
                killed
            })
            .fold(Ok(()), Result::and)
    }

    /// End the server's operations in the session of the run `handle` names.
    /// A user may list and kill their own operations without the privilege to
    /// see anyone else's.
    fn kill(&self, handle: &str) -> Result<(), DbError> {
        let Some(session) = lock(&self.stops).get(handle).map(|(id, _)| id.clone()) else {
            return Ok(());
        };
        let admin = self.client().database("admin");
        self.call(async {
            let operations: Vec<Document> = admin
                .aggregate([
                    doc! { "$currentOp": {} },
                    doc! { "$match": { "lsid.id": session } },
                ])
                .await?
                .try_collect()
                .await?;
            // A run's server session goes back to the driver's pool when the
            // run ends, and the next run may draw it. While this run is still
            // listed it still holds the session, so what was listed is its own.
            if !lock(&self.stops).contains_key(handle) {
                return Ok(());
            }
            for operation in operations {
                if let Some(id) = operation.get("opid") {
                    admin
                        .run_command(doc! { "killOp": 1, "op": id.clone() })
                        .await?;
                }
            }
            Ok(())
        })
        .map_err(|error| {
            plain_error(format!(
                "Could not ask the server to cancel: {}",
                error.message
            ))
        })
    }

    /// `database`, or the profile's own when the statement names none.
    fn named(&self, database: Option<&str>) -> Result<Database, DbError> {
        match database.unwrap_or(&self.database) {
            "" => Err(plain_error(
                "No database is selected, so `db` names none.".into(),
            )),
            name => Ok(self.client().database(name)),
        }
    }

    fn statement(&self, target: &Target, run: Run, fetch: Fetch) -> Result<QueryResult, DbError> {
        match target {
            Target::Show(Show::Databases) => self.database_list(run),
            Target::Show(Show::Collections) => collection_names(run, &self.named(None)?),
            Target::Database { database, call } => {
                self.database_call(run, database.as_deref(), call)
            }
            Target::Collection {
                database,
                collection,
                call,
                cursor,
            } => self.collection_call(run, database.as_deref(), collection, call, cursor, fetch),
        }
    }

    /// `show dbs`: the databases the user holds a role on, with their size.
    fn database_list(&self, run: Run) -> Result<QueryResult, DbError> {
        let admin = self.client().database("admin");
        let reply = command(
            run,
            &admin,
            doc! { "listDatabases": 1, "authorizedDatabases": true },
        )?;
        let mut databases = reply
            .get_array("databases")
            .map(|listed| {
                listed
                    .iter()
                    .filter_map(Bson::as_document)
                    .map(|listed| {
                        let field = |name| listed.get(name).cloned().unwrap_or(Bson::Null);
                        doc! { "name": field("name"), "sizeOnDisk": field("sizeOnDisk") }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        databases.sort_by(|a, b| a.get_str("name").ok().cmp(&b.get_str("name").ok()));
        document_rows(databases)
    }

    fn database_call(
        &self,
        mut run: Run,
        database: Option<&str>,
        call: &Call<DbMethod>,
    ) -> Result<QueryResult, DbError> {
        let args = Args::of(call.method.name(), &call.args);
        match call.method {
            DbMethod::RunCommand | DbMethod::AdminCommand => {
                let sent = match args.bson(0)? {
                    Some(Bson::String(name)) => doc! { name: 1 },
                    Some(Bson::Document(sent)) => sent,
                    _ => return Err(args.not(0, "a command document")),
                };
                if args.value(1).is_some() {
                    return Err(plain_error(format!(
                        "{} takes the command document alone here.",
                        args.method
                    )));
                }
                let target = match call.method {
                    DbMethod::AdminCommand => self.client().database("admin"),
                    _ => self.named(database)?,
                };
                // The user's command goes as written: no `maxTimeMS` is added,
                // since the command is theirs to bound, and the client-side
                // bound still holds.
                reply(run.execute(|session| target.run_command(sent).session(session))?)
            }
            DbMethod::GetCollectionNames => collection_names(run, &self.named(database)?),
            DbMethod::Stats => {
                let mut sent = doc! { "dbStats": 1 };
                match args.bson(0)? {
                    None => {}
                    Some(Bson::Document(options)) => {
                        merged(&mut sent, args.method, options, &["scale", "freeStorage"])?
                    }
                    Some(scale) => {
                        sent.insert("scale", scale);
                    }
                }
                reply(command(run, &self.named(database)?, sent)?)
            }
            DbMethod::CreateCollection => {
                let mut sent = doc! { "create": args.string(0)? };
                merged(
                    &mut sent,
                    args.method,
                    args.document(1)?.unwrap_or_default(),
                    &[
                        "capped",
                        "size",
                        "max",
                        "timeseries",
                        "expireAfterSeconds",
                        "clusteredIndex",
                        "changeStreamPreAndPostImages",
                        "storageEngine",
                        "validator",
                        "validationLevel",
                        "validationAction",
                        "indexOptionDefaults",
                        "viewOn",
                        "pipeline",
                        "collation",
                        "encryptedFields",
                        "comment",
                        "writeConcern",
                    ],
                )?;
                reply(command(run, &self.named(database)?, sent)?)
            }
            DbMethod::CreateView => {
                let mut sent = doc! {
                    "create": args.string(0)?,
                    "viewOn": args.string(1)?,
                    "pipeline": args.pipeline(2)?,
                };
                merged(
                    &mut sent,
                    args.method,
                    args.document(3)?.unwrap_or_default(),
                    &["collation", "comment", "writeConcern"],
                )?;
                reply(command(run, &self.named(database)?, sent)?)
            }
            DbMethod::DropDatabase => {
                let mut sent = doc! { "dropDatabase": 1 };
                if let Some(concern) = args.bson(0)? {
                    sent.insert("writeConcern", concern);
                }
                reply(command(run, &self.named(database)?, sent)?)
            }
        }
    }

    fn collection_call(
        &self,
        run: Run,
        database: Option<&str>,
        collection: &str,
        call: &Call<Method>,
        cursor: &[Call<CursorMethod>],
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let elsewhere = database.is_some();
        let database = self.named(database)?;
        let args = Args::of(call.method.name(), &call.args);
        match call.method {
            Method::Find | Method::FindOne => {
                let mut sent = doc! { "find": collection };
                if let Some(filter) = args.document(0)? {
                    sent.insert("filter", filter);
                }
                if let Some(projection) = args.document(1)? {
                    sent.insert("projection", projection);
                }
                if call.method == Method::FindOne {
                    sent.insert("limit", 1);
                    sent.insert("singleBatch", true);
                }
                merged(
                    &mut sent,
                    args.method,
                    args.document(2)?.unwrap_or_default(),
                    &[
                        "projection",
                        "sort",
                        "skip",
                        "limit",
                        "batchSize",
                        "hint",
                        "collation",
                        "comment",
                        "maxTimeMS",
                        "readConcern",
                        "max",
                        "min",
                        "returnKey",
                        "showRecordId",
                        "allowDiskUse",
                        "allowPartialResults",
                        "let",
                    ],
                )?;
                match chained(&mut sent, cursor, true)? {
                    Some(verbosity) => explained(run, &database, sent, verbosity),
                    None => {
                        let whole = !elsewhere && returns_whole_documents(&sent);
                        let mut result = read_cursor(run, &database, sent, fetch)?.rows()?;
                        if whole && result.read_only_reason.is_none() {
                            result.edit = self.edit_target(collection, &result);
                        }
                        Ok(result)
                    }
                }
            }
            Method::Aggregate => {
                let pipeline = args.pipeline(0)?;
                let writes = pipeline.last().is_some_and(|stage| {
                    stage.contains_key("$out") || stage.contains_key("$merge")
                });
                let mut sent = doc! {
                    "aggregate": collection,
                    "pipeline": pipeline,
                    "cursor": {},
                };
                let mut options = args.document(1)?.unwrap_or_default();
                if let Some(size) = options.remove("batchSize") {
                    sent.insert("cursor", doc! { "batchSize": size });
                }
                merged(
                    &mut sent,
                    args.method,
                    options,
                    &[
                        "allowDiskUse",
                        "bypassDocumentValidation",
                        "collation",
                        "comment",
                        "hint",
                        "let",
                        "maxTimeMS",
                        "readConcern",
                        "writeConcern",
                    ],
                )?;
                match chained(&mut sent, cursor, false)? {
                    Some(verbosity) => explained(run, &database, sent, verbosity),
                    None => {
                        let mut result = read_cursor(run, &database, sent, fetch)?.rows()?;
                        if writes {
                            result.empty_document_rows = false;
                        }
                        Ok(result)
                    }
                }
            }
            // As the drivers count: a `$group` over the matching documents,
            // since the `count` command reads a stale total off the metadata.
            Method::CountDocuments => {
                let mut options = args.document(1)?.unwrap_or_default();
                let mut pipeline = vec![doc! { "$match": args.document(0)?.unwrap_or_default() }];
                for stage in ["skip", "limit"] {
                    if let Some(n) = options.remove(stage) {
                        pipeline.push(doc! { format!("${stage}"): n });
                    }
                }
                pipeline.push(doc! { "$group": { "_id": 1, "n": { "$sum": 1 } } });
                let mut sent = doc! { "aggregate": collection, "pipeline": pipeline, "cursor": {} };
                merged(
                    &mut sent,
                    args.method,
                    options,
                    &["collation", "comment", "hint", "maxTimeMS", "readConcern"],
                )?;
                if let Some(verbosity) = chained(&mut Document::new(), cursor, false)? {
                    return explained(run, &database, sent, verbosity);
                }
                let counted = read_cursor(run, &database, sent, Fetch::default())?.documents;
                let n = match counted.first() {
                    Some(counted) => decoded(counted)?.remove("n"),
                    None => None,
                }
                .unwrap_or(Bson::Int32(0));
                documents(vec![doc! { "count": n }])
            }
            Method::EstimatedDocumentCount => {
                let mut sent = doc! { "count": collection };
                merged(
                    &mut sent,
                    args.method,
                    args.document(0)?.unwrap_or_default(),
                    &["comment", "maxTimeMS", "readConcern"],
                )?;
                let counted = command(run, &database, sent)?;
                let n = counted.get("n").cloned().unwrap_or(Bson::Null);
                documents(vec![doc! { "count": n }])
            }
            Method::Distinct => {
                let key = args.string(0)?;
                let mut sent = doc! { "distinct": collection, "key": key.as_str() };
                if let Some(query) = args.document(1)? {
                    sent.insert("query", query);
                }
                merged(
                    &mut sent,
                    args.method,
                    args.document(2)?.unwrap_or_default(),
                    &["collation", "comment", "hint", "maxTimeMS", "readConcern"],
                )?;
                if let Some(verbosity) = chained(&mut Document::new(), cursor, false)? {
                    return explained(run, &database, sent, verbosity);
                }
                distinct_rows(command(run, &database, sent)?, &key, fetch.limit)
            }
            Method::GetIndexes => read_cursor(
                run,
                &database,
                doc! { "listIndexes": collection },
                Fetch::default(),
            )?
            .rows(),
            Method::InsertOne | Method::InsertMany => {
                let given = match call.method {
                    Method::InsertOne => vec![args.required_document(0)?],
                    _ => args.documents(0)?,
                };
                let (ids, inserted): (Vec<Bson>, Vec<Document>) =
                    given.into_iter().map(with_id).unzip();
                let mut sent = doc! { "insert": collection, "documents": inserted };
                let takes: &[&str] = match call.method {
                    Method::InsertMany => &[
                        "ordered",
                        "bypassDocumentValidation",
                        "comment",
                        "writeConcern",
                    ],
                    _ => &["bypassDocumentValidation", "comment", "writeConcern"],
                };
                merged(
                    &mut sent,
                    args.method,
                    args.document(1)?.unwrap_or_default(),
                    takes,
                )?;
                let written = write(run, &database, sent)?;
                let shown = match call.method {
                    Method::InsertOne => {
                        doc! { "acknowledged": true, "insertedId": ids[0].clone() }
                    }
                    _ => doc! { "acknowledged": true, "insertedIds": ids },
                };
                Ok(affected(documents(vec![shown])?, &written))
            }
            Method::UpdateOne | Method::UpdateMany | Method::ReplaceOne => {
                let update = args.required(1)?;
                operators(call.method, &update)?;
                let mut statement = doc! {
                    "q": args.required_document(0)?,
                    "u": update,
                    "multi": call.method == Method::UpdateMany,
                };
                let mut sent = doc! { "update": collection };
                let mut options = Document::new();
                for (key, value) in args.document(2)?.unwrap_or_default() {
                    match key.as_str() {
                        "upsert" | "arrayFilters" | "hint" | "collation" | "sort" => {
                            statement.insert(key, value)
                        }
                        _ => options.insert(key, value),
                    };
                }
                merged(
                    &mut sent,
                    args.method,
                    options,
                    &["bypassDocumentValidation", "comment", "let", "writeConcern"],
                )?;
                sent.insert("updates", vec![statement]);
                let written = write(run, &database, sent)?;
                let upserted = written.get_array("upserted").map_or(&[][..], Vec::as_slice);
                let upserted_id = upserted
                    .first()
                    .and_then(Bson::as_document)
                    .and_then(|upserted| upserted.get("_id"))
                    .cloned()
                    .unwrap_or(Bson::Null);
                let shown = doc! {
                    "acknowledged": true,
                    "matchedCount": number(written.get("n")) - upserted.len() as i64,
                    "modifiedCount": number(written.get("nModified")),
                    "upsertedId": upserted_id,
                };
                Ok(affected(documents(vec![shown])?, &written))
            }
            Method::DeleteOne | Method::DeleteMany => {
                let mut statement = doc! {
                    "q": args.required_document(0)?,
                    "limit": i32::from(call.method == Method::DeleteOne),
                };
                let mut sent = doc! { "delete": collection };
                let mut options = Document::new();
                for (key, value) in args.document(1)?.unwrap_or_default() {
                    match key.as_str() {
                        "hint" | "collation" => statement.insert(key, value),
                        _ => options.insert(key, value),
                    };
                }
                merged(
                    &mut sent,
                    args.method,
                    options,
                    &["comment", "let", "writeConcern"],
                )?;
                sent.insert("deletes", vec![statement]);
                let written = write(run, &database, sent)?;
                let shown = doc! { "acknowledged": true, "deletedCount": number(written.get("n")) };
                Ok(affected(documents(vec![shown])?, &written))
            }
            Method::FindOneAndUpdate | Method::FindOneAndReplace | Method::FindOneAndDelete => {
                let mut sent = doc! {
                    "findAndModify": collection,
                    "query": args.required_document(0)?,
                };
                let options = match call.method {
                    Method::FindOneAndDelete => {
                        sent.insert("remove", true);
                        args.document(1)?
                    }
                    _ => {
                        let update = args.required(1)?;
                        operators(call.method, &update)?;
                        sent.insert("update", update);
                        args.document(2)?
                    }
                };
                let mut rest = Document::new();
                for (key, value) in options.unwrap_or_default() {
                    match key.as_str() {
                        "projection" => sent.insert("fields", value),
                        "returnNewDocument" => sent.insert("new", value),
                        "returnDocument" => match value.as_str() {
                            Some("after") => sent.insert("new", true),
                            Some("before") => sent.insert("new", false),
                            _ => {
                                return Err(plain_error(format!(
                                    "{}'s returnDocument is \"before\" or \"after\".",
                                    args.method
                                )));
                            }
                        },
                        _ => rest.insert(key, value),
                    };
                }
                let takes: &[&str] = match call.method {
                    Method::FindOneAndDelete => &[
                        "sort",
                        "collation",
                        "hint",
                        "maxTimeMS",
                        "comment",
                        "let",
                        "writeConcern",
                    ],
                    _ => &[
                        "sort",
                        "upsert",
                        "arrayFilters",
                        "bypassDocumentValidation",
                        "collation",
                        "hint",
                        "maxTimeMS",
                        "comment",
                        "let",
                        "writeConcern",
                    ],
                };
                merged(&mut sent, args.method, rest, takes)?;
                let written = write(run, &database, sent)?;
                let found = match written.get("value") {
                    Some(Bson::Document(found)) => vec![found.clone()],
                    _ => Vec::new(),
                };
                let mut result = documents(found)?;
                result.rows_affected = written
                    .get_document("lastErrorObject")
                    .ok()
                    .and_then(|outcome| u64::try_from(number(outcome.get("n"))).ok());
                Ok(result)
            }
            Method::CreateIndex | Method::CreateIndexes => {
                let keys = match call.method {
                    Method::CreateIndex => vec![args.required_document(0)?],
                    _ => args.documents(0)?,
                };
                let options = args.document(1)?.unwrap_or_default();
                let indexes: Vec<Document> = keys
                    .into_iter()
                    .map(|key| {
                        let name = index_name(&key);
                        let mut index = doc! { "key": key };
                        merged(&mut index, args.method, options.clone(), &INDEX_OPTIONS)?;
                        if !index.contains_key("name") {
                            index.insert("name", name);
                        }
                        Ok(index)
                    })
                    .collect::<Result<_, DbError>>()?;
                let names = indexes
                    .iter()
                    .map(|index| doc! { "name": index.get("name").cloned().unwrap_or(Bson::Null) })
                    .collect();
                let mut sent = doc! { "createIndexes": collection, "indexes": indexes };
                if let Some(quorum) = args.bson(2)? {
                    sent.insert("commitQuorum", quorum);
                }
                write(run, &database, sent)?;
                documents(names)
            }
            Method::DropIndex => {
                let index = args.required(0)?;
                reply(command(
                    run,
                    &database,
                    doc! { "dropIndexes": collection, "index": index },
                )?)
            }
            Method::DropIndexes => {
                let index = args.bson(0)?.unwrap_or_else(|| "*".into());
                reply(command(
                    run,
                    &database,
                    doc! { "dropIndexes": collection, "index": index },
                )?)
            }
            Method::Drop => {
                let mut sent = doc! { "drop": collection };
                merged(
                    &mut sent,
                    args.method,
                    args.document(0)?.unwrap_or_default(),
                    &["comment", "writeConcern"],
                )?;
                reply(command(run, &database, sent)?)
            }
            Method::RenameCollection => {
                let name = database.name();
                let mut sent = doc! {
                    "renameCollection": format!("{name}.{collection}"),
                    "to": format!("{name}.{}", args.string(0)?),
                };
                if let Some(drop_target) = args.bson(1)? {
                    sent.insert("dropTarget", drop_target);
                }
                let admin = self.client().database("admin");
                reply(command(run, &admin, sent)?)
            }
        }
    }

    pub fn databases(&self) -> Result<super::Databases, DbError> {
        let mut names = self.call(
            self.client()
                .list_database_names()
                .authorized_databases(true),
        )?;
        names.sort();
        Ok(super::Databases {
            names,
            current: Some(self.database.clone()).filter(|name| !name.is_empty()),
            left_out: 0,
        })
    }

    /// One schema, the connected database. `system.*` is the server's own
    /// bookkeeping (`system.views`, a time-series collection's
    /// `system.buckets.…`), which an ordinary user cannot read.
    pub fn catalog(&self) -> Result<Catalog, DbError> {
        self.catalog_with(None)
    }

    pub fn catalog_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.catalog_with(Some(cancel))
    }

    fn catalog_with(&self, cancel: Option<&CancelToken>) -> Result<Catalog, DbError> {
        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        let _untracked = cancel.map(CancelToken::untracked);
        if self.database.is_empty() {
            return Ok(Catalog::default());
        }
        let mut relations = self
            .collections()?
            .iter()
            .filter_map(relation)
            .collect::<Vec<_>>();
        relations.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Catalog {
            schemas: vec![Schema {
                name: self.database.clone(),
                relations,
                routines: Vec::new(),
                sequences: Vec::new(),
            }],
            database: None,
            ..Default::default()
        })
    }

    /// MongoDB stores no routines a catalog could list.
    pub fn routines(&self) -> Result<Catalog, DbError> {
        Ok(Catalog::default())
    }

    /// Each collection's bytes on disk, indexes included as the other engines
    /// count them, and its document count, from `$collStats`. A view has
    /// neither, and a time-series collection no count.
    ///
    /// The statement timeout bounds every `$collStats` together, not each
    /// one: they are one call, so a database of many collections cannot keep
    /// reading long after whoever asked has stopped waiting.
    ///
    /// ponytail: one `$collStats` per collection, one after another. Fine for
    /// hundreds; run them concurrently if a database of thousands is slow.
    pub fn sizes(&self) -> Result<Sizes, DbError> {
        self.sizes_with(None)
    }

    pub fn sizes_cancellable(&self, cancel: &CancelToken) -> Result<Sizes, DbError> {
        self.sizes_with(Some(cancel))
    }

    fn sizes_with(&self, cancel: Option<&CancelToken>) -> Result<Sizes, DbError> {
        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        if self.database.is_empty() {
            return Ok(Sizes::new());
        }
        let database = self.database();
        let tables: Vec<String> = self
            .collections()?
            .iter()
            .filter_map(relation)
            .filter(|relation| relation.kind == RelationKind::Table)
            .map(|relation| relation.name)
            .collect();
        let sizes = self.call(async {
            let mut sizes = std::collections::HashMap::new();
            for name in tables {
                if cancel.is_some_and(CancelToken::is_asked) {
                    return Err(mongodb::error::Error::custom(super::CANCELLED_UNSENT));
                }
                let collection = database.collection::<Document>(&name);
                let stats = async {
                    collection
                        .aggregate([doc! { "$collStats": { "storageStats": {} } }])
                        .await?
                        .try_collect::<Vec<Document>>()
                        .await
                };
                let reports = match stats.await {
                    // Dropped since it was listed: it has no size to show, and
                    // the rest still do.
                    Err(error)
                        if matches!(&*error.kind, ErrorKind::Command(failed) if failed.code == NAMESPACE_NOT_FOUND) =>
                    {
                        Vec::new()
                    }
                    other => other?,
                };
                let statistics = statistics(&reports);
                if statistics != Statistics::default() {
                    sizes.insert(name, statistics);
                }
            }
            Ok(sizes)
        })?;
        Ok(Sizes::from([(self.database.clone(), sizes)]))
    }

    /// Columns sampled from the documents, since nothing declares them. A
    /// collection is keyed by `_id`, which every document has and an index
    /// keeps unique, so it is the primary key `Structure::row_key` reads; a
    /// view's `_id` is whatever its pipeline made it, and keys nothing.
    pub fn structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.structure_with(schema, relation, None)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.structure_with(schema, relation, Some(cancel))
    }

    fn structure_with(
        &self,
        schema: &str,
        relation: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Structure, DbError> {
        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        let _untracked = cancel.map(CancelToken::untracked);
        let database = self.client().database(schema);
        let listed = self.listed(&database, schema, relation)?;
        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        let collection = database.collection::<Document>(relation);
        let sample: Vec<Document> = self.call(async {
            collection
                .aggregate([doc! { "$sample": { "size": SAMPLE_SIZE } }])
                .await?
                .try_collect()
                .await
        })?;
        let mut structure = Structure {
            columns: sampled_columns(&sample),
            ..Structure::default()
        };

        if cancel.is_some_and(CancelToken::is_asked) {
            return Err(plain_error(super::CANCELLED_UNSENT.into()));
        }
        if listed.get_str("type") != Ok("view") {
            structure.indexes = self
                .indexes(&database, relation)?
                .iter()
                .map(index)
                .collect();
            structure.constraints.push(NamedDefinition {
                name: "_id_".into(),
                definition: "PRIMARY KEY (_id)".into(),
            });
        }
        if let Ok(validator) = listed
            .get_document("options")
            .and_then(|options| options.get_document("validator"))
        {
            structure.constraints.push(NamedDefinition {
                name: "validator".into(),
                definition: relaxed_json(validator),
            });
        }
        Ok(structure)
    }

    /// The collection's options are what made it whatever it is -- a view's
    /// `viewOn` and pipeline, a validator, a cap, a time series -- so they are
    /// written back whole.
    pub fn ddl(&self, schema: &str, relation: &str) -> Result<String, DbError> {
        let database = self.client().database(schema);
        let listed = self.listed(&database, schema, relation)?;
        let indexes = match listed.get_str("type") {
            Ok("view") => Vec::new(),
            _ => self.indexes(&database, relation)?,
        };
        Ok(create_statements(
            relation,
            &listed.get_document("options").cloned().unwrap_or_default(),
            &indexes,
        ))
    }

    fn listed(
        &self,
        database: &Database,
        schema: &str,
        relation: &str,
    ) -> Result<Document, DbError> {
        let listed: Vec<Document> = self.call(async {
            database
                .run_cursor_command(doc! {
                    "listCollections": 1,
                    "filter": { "name": relation },
                })
                .await?
                .try_collect()
                .await
        })?;
        listed
            .into_iter()
            .next()
            .ok_or_else(|| plain_error(format!("{schema} has no collection {relation}.")))
    }

    fn indexes(&self, database: &Database, relation: &str) -> Result<Vec<Document>, DbError> {
        self.call(async {
            database
                .run_cursor_command(doc! { "listIndexes": relation })
                .await?
                .try_collect()
                .await
        })
    }

    /// Where a `find`'s documents can be written back to: by `_id`, in a
    /// plain collection of the connected database. A view, a time-series
    /// collection and the server's own collections are read-only, and so is
    /// any collection whose kind cannot be read. A field whose name a `$set`
    /// would read as a path or an operator is not written.
    fn edit_target(&self, collection: &str, result: &QueryResult) -> Option<EditTarget> {
        let key = result
            .columns
            .iter()
            .position(|column| column.name == "_id")?;
        if collection.starts_with("system.") {
            return None;
        }
        let database = self.database();
        let listed: Vec<Document> = self
            .call(async {
                database
                    .run_cursor_command(doc! {
                        "listCollections": 1,
                        "filter": { "name": collection },
                        "nameOnly": true,
                        "authorizedCollections": true,
                    })
                    .await?
                    .try_collect()
                    .await
            })
            .ok()?;
        if listed.first()?.get_str("type") != Ok("collection") {
            return None;
        }
        Some(EditTarget {
            schema: self.database.clone(),
            table: collection.to_string(),
            columns: result
                .columns
                .iter()
                .map(|column| mql::writable_field(&column.name).then(|| column.name.clone()))
                .collect(),
            keys: vec![key],
            ..Default::default()
        })
    }

    /// Names and types only, which is what lets a user without the
    /// `listCollections` privilege still see the collections it may read.
    fn collections(&self) -> Result<Vec<Document>, DbError> {
        let database = self.database();
        self.call(async {
            database
                .run_cursor_command(doc! {
                    "listCollections": 1,
                    "nameOnly": true,
                    "authorizedCollections": true,
                })
                .await?
                .try_collect()
                .await
        })
    }
}

/// A `listCollections` entry as a relation, or `None` for the server's own.
fn relation(listed: &Document) -> Option<Relation> {
    let name = listed.get_str("name").ok()?;
    if name.starts_with("system.") {
        return None;
    }
    Some(Relation {
        name: name.to_string(),
        // A time-series collection reads and writes as a collection does.
        kind: match listed.get_str("type") {
            Ok("view") => RelationKind::View,
            _ => RelationKind::Table,
        },
        partition_of: None,
        size: None,
        rows: None,
    })
}

/// Every top-level field the sample holds, `_id` first and the rest in the
/// order they were first seen, each with every type it was seen holding.
/// Nullable when a document lacks the field or holds null in it: either way a
/// row may show nothing there.
fn sampled_columns(documents: &[Document]) -> Vec<ColumnDefinition> {
    let mut fields: Vec<(&str, Vec<&'static str>, usize)> = Vec::new();
    let mut positions = std::collections::HashMap::new();
    for document in documents {
        for (name, value) in document {
            let position = *positions.entry(name.as_str()).or_insert_with(|| {
                fields.push((name.as_str(), Vec::new(), 0));
                fields.len() - 1
            });
            let (_, types, present) = &mut fields[position];
            *present += 1;
            let alias = type_alias(value);
            if !types.contains(&alias) {
                types.push(alias);
            }
        }
    }
    fields.sort_by_key(|(name, ..)| *name != "_id");
    fields
        .into_iter()
        .map(|(name, mut types, present)| {
            types.sort_by_key(|alias| TYPE_ORDER.iter().position(|order| order == alias));
            ColumnDefinition {
                choices: Vec::new(),
                name: name.to_string(),
                nullable: present < documents.len() || types.contains(&"null"),
                data_type: types.join(" | "),
                default: None,
                comment: None,
            }
        })
        .collect()
}

/// The `&'static` spelling of a cell type read back as text.
pub(super) fn cell_type(name: &str) -> Option<&'static str> {
    TYPE_ORDER
        .into_iter()
        .chain([MISSING])
        .find(|alias| *alias == name)
}

/// The server's own name for a value's type, as `$type` spells it.
pub(super) fn type_alias(value: &Bson) -> &'static str {
    match value {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal",
        Bson::Undefined => "undefined",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// A `listIndexes` entry. `_id`'s is the primary key every collection has.
fn index(listed: &Document) -> Index {
    let name = listed.get_str("name").unwrap_or_default().to_string();
    Index {
        kind: match () {
            _ if name == "_id_" => IndexKind::Primary,
            _ if listed.get_bool("unique") == Ok(true) => IndexKind::Unique,
            _ => IndexKind::Plain,
        },
        columns: listed
            .get_document("key")
            .map(|key| {
                key.iter()
                    .flat_map(|(field, order)| match field.as_str() {
                        // A text index's key is the server's `_fts`/`_ftsx`
                        // pair; the fields it covers are only in `weights`.
                        "_fts" => listed
                            .get_document("weights")
                            .map(|weights| weights.keys().map(|f| format!("{f} text")).collect())
                            .unwrap_or_default(),
                        "_ftsx" => Vec::new(),
                        _ => vec![match order.clone().into_relaxed_extjson() {
                            serde_json::Value::Number(order) if order.as_f64() == Some(1.0) => {
                                field.clone()
                            }
                            serde_json::Value::String(kind) => format!("{field} {kind}"),
                            order => format!("{field} {order}"),
                        }],
                    })
                    .collect()
            })
            .unwrap_or_default(),
        predicate: listed
            .get_document("partialFilterExpression")
            .ok()
            .map(relaxed_json),
        definition: index_definition(listed),
        name,
    }
}

/// A `listIndexes` entry as its key and the options that change what it
/// does: `{"external_id":1} unique`.
fn index_definition(index: &Document) -> String {
    let mut parts = vec![
        index
            .get_document("key")
            .map(relaxed_json)
            .unwrap_or_default(),
    ];
    for flag in ["unique", "sparse"] {
        if index.get_bool(flag) == Ok(true) {
            parts.push(flag.to_string());
        }
    }
    if let Some(seconds) = index.get("expireAfterSeconds") {
        parts.push(format!("TTL {}s", seconds.clone().into_relaxed_extjson()));
    }
    for (option, label) in [
        ("partialFilterExpression", "partial"),
        ("collation", "collation"),
    ] {
        if let Ok(document) = index.get_document(option) {
            parts.push(format!("{label} {}", relaxed_json(document)));
        }
    }
    parts.join(" ")
}

/// `db.createCollection` with the options it was made with, then a
/// `createIndex` per index but `_id`'s, which every collection is made with,
/// and a clustered collection's, which its options already declare. Written in
/// the shell's constructors rather than Extended JSON, which the shell reads
/// as plain subdocuments: a `{"$date": …}` in a partial filter would make
/// another index.
fn create_statements(collection: &str, options: &Document, indexes: &[Document]) -> String {
    let spelled = |document: Document| mql::spelled(&shell_value(&Bson::Document(document)));
    let name = super::Engine::MongoDb.quote_literal(collection);
    let mut statements = vec![match options.is_empty() {
        true => format!("db.createCollection({name})"),
        false => format!("db.createCollection({name}, {})", spelled(options.clone())),
    }];
    for index in indexes {
        if index.get_str("name") == Ok("_id_") || index.get_bool("clustered") == Ok(true) {
            continue;
        }
        let mut options = index.clone();
        let key = options.remove("key").and_then(|key| match key {
            Bson::Document(key) => Some(key),
            _ => None,
        });
        options.remove("v");
        options.remove("ns");
        statements.push(format!(
            "{}.createIndex({}, {})",
            mql::browse::handle(collection),
            spelled(key.unwrap_or_default()),
            spelled(options)
        ));
    }
    statements.join(";\n") + ";"
}

/// The inverse of [`bson`], for writing a value back out through
/// [`mql::spelled`].
///
/// ponytail: the deprecated types, which the shell has no constructor for,
/// read as their nearest -- a symbol as a string, code with scope as its code,
/// a DBPointer and undefined as null. Collection options and index specs, the
/// one thing this writes, hold none of them.
fn shell_value(value: &Bson) -> Value {
    match value {
        Bson::Null | Bson::Undefined | Bson::DbPointer(_) => Value::Null,
        Bson::Boolean(value) => Value::Bool(*value),
        Bson::Int32(n) => Value::Int32(*n),
        Bson::Int64(n) => Value::Int64(*n),
        Bson::Double(n) => Value::Double(*n),
        Bson::Decimal128(n) => Value::Decimal128(n.to_string()),
        Bson::String(text) | Bson::Symbol(text) => Value::String(text.clone()),
        Bson::ObjectId(id) => Value::ObjectId(Some(id.bytes())),
        Bson::DateTime(date) => Value::Date(date.timestamp_millis()),
        Bson::Binary(binary) => Value::Binary {
            subtype: binary.subtype.into(),
            bytes: binary.bytes.clone(),
        },
        Bson::Timestamp(at) => Value::Timestamp {
            t: at.time,
            i: at.increment,
        },
        Bson::RegularExpression(regex) => Value::Regex {
            pattern: regex.pattern.clone(),
            flags: regex.options.clone(),
        },
        Bson::JavaScriptCode(code) => Value::Code(code.clone()),
        Bson::JavaScriptCodeWithScope(code) => Value::Code(code.code.clone()),
        Bson::MinKey => Value::MinKey,
        Bson::MaxKey => Value::MaxKey,
        Bson::Document(document) => Value::Document(
            document
                .iter()
                .map(|(key, value)| (key.clone(), shell_value(value)))
                .collect(),
        ),
        Bson::Array(values) => Value::Array(values.iter().map(shell_value).collect()),
    }
}

/// A document as Relaxed Extended JSON on one line, the shell's own reading
/// of it.
pub(super) fn relaxed_json(document: &Document) -> String {
    Bson::Document(document.clone())
        .into_relaxed_extjson()
        .to_string()
}

/// `$collStats` answers once per shard, so the numbers are summed; one shard
/// without a number leaves the total unknown rather than short.
fn statistics(reports: &[Document]) -> Statistics {
    if reports.is_empty() {
        return Statistics::default();
    }
    let total = |field: &str| {
        reports
            .iter()
            .map(|report| {
                let value = report.get_document("storageStats").ok()?.get(field)?;
                match value {
                    Bson::Int32(number) => u64::try_from(*number).ok(),
                    Bson::Int64(number) => u64::try_from(*number).ok(),
                    Bson::Double(number) if *number >= 0.0 => Some(*number as u64),
                    _ => None,
                }
            })
            .sum::<Option<u64>>()
    };
    Statistics {
        size: total("totalSize"),
        rows: total("count"),
    }
}

/// One client, connected and logged in: a `ping` is the first thing that
/// selects a server and authenticates. A connect to one server fails on the
/// first failed check of it rather than once the selection timeout runs out,
/// since a server that refused or closed on one check does the same on the
/// next; a list of them gets the timeout, as one failing does not mean the
/// others will.
async fn attempt(mut options: ClientOptions, tls: Tls) -> Result<Client, Error> {
    let (failed, mut heartbeat) = oneshot::channel();
    let failed = Mutex::new(Some(failed));
    options.tls = Some(tls);
    options.sdam_event_handler = Some(EventHandler::callback(move |event| {
        if let SdamEvent::ServerHeartbeatFailed(event) = event
            && let Some(failed) = failed.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            let _ = failed.send(event.failure);
        }
    }));
    let one_server = options.hosts.len() == 1;
    let client = Client::with_options(options)?;
    let admin = client.database("admin");
    let ping = admin.run_command(doc! { "ping": 1 });
    let outcome = match one_server {
        true => tokio::select! {
            outcome = ping => outcome,
            Ok(failure) = &mut heartbeat => Err(failure),
        },
        false => ping.await,
    };
    match outcome {
        Ok(_) => Ok(client),
        // What the server check said is the cause; the selection timeout
        // only reports that there was one.
        Err(error) => Err(heartbeat.try_recv().unwrap_or(error)),
    }
}

/// What happened, in the profile's words: its host rather than the tunnel's
/// loopback, and the server's own message for anything past the socket.
fn connect_error(error: &Error, config: &MongoConfig, tls: bool) -> DbError {
    let endpoint = config.endpoint();
    plain_error(match &*error.kind {
        ErrorKind::Io(io) => match io.kind() {
            std::io::ErrorKind::ConnectionRefused => {
                format!("Connection refused: nothing is listening on {endpoint}")
            }
            std::io::ErrorKind::TimedOut => {
                format!("No answer from {endpoint} within {CONNECT_TIMEOUT_SECONDS} seconds.")
            }
            std::io::ErrorKind::UnexpectedEof if tls => {
                format!("{endpoint} closed the connection during the TLS handshake.")
            }
            _ if tls && tls_not_offered(error) => {
                format!("The TLS handshake with {endpoint} failed: {io}")
            }
            _ => format!("{endpoint}: {io}"),
        },
        ErrorKind::ServerSelection { .. } => {
            format!("No server at {endpoint} answered within {CONNECT_TIMEOUT_SECONDS} seconds.")
        }
        // The driver's own words first: it refuses some settings itself.
        // The credentials resolved before the login was tried, so a refusal
        // by the server is of the identity they belong to.
        kind @ ErrorKind::Authentication { .. } if uses_aws_iam(&config.options) => format!(
            "{kind} The AWS credentials were found, so if the server refused the login, check \
             that the deployment has a database user for that IAM role or user."
        ),
        kind => kind.to_string(),
    })
}

/// What a statement's failure says. The driver's text for a failed server
/// selection lists every member of the topology it looked at, and for a
/// `mongodb+srv` or replica-set profile those are discovered hosts that no
/// profile field holds, so those kinds are said without it. The server's own
/// words for anything it answered stay.
fn statement_error(kind: &ErrorKind) -> DbError {
    match kind {
        // The connection broke with no answer from the server, so the
        // statement may have run.
        ErrorKind::Io(io) => super::lost_reply(&format!(
            "The connection to the server failed: {}.",
            io.kind()
        )),
        // The driver's message names the server whose pool was cleared, which
        // may be a member the profile never named. Said as the `Io` it follows.
        ErrorKind::ConnectionPoolCleared { .. } => super::lost_reply(
            "The connection to the server failed and its connections were closed.",
        ),
        kind => plain_error(match kind {
            ErrorKind::ServerSelection { .. } => {
                "No server was available to run the statement.".into()
            }
            ErrorKind::DnsResolve { .. } => "A server's address could not be resolved.".into(),
            kind => kind.to_string(),
        }),
    }
}

/// A panic inside the driver would take the background thread with it, and
/// is a failure to report rather than a crash.
fn guarded<T>(call: impl FnOnce() -> T) -> Result<T, DbError> {
    std::panic::catch_unwind(AssertUnwindSafe(call)).map_err(|panic| {
        let detail = panic
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        plain_error(format!("The MongoDB driver failed: {detail}"))
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One user statement's claim on Cancel, given back however the statement
/// ends. It runs in a session of its own, whose id is what `$currentOp` lists
/// the server's operation under, which is how a cancel from another thread
/// finds it there. Not by a comment: the statement may set its own.
struct Run<'a> {
    connection: &'a Connection,
    token: &'a CancelToken,
    handle: String,
    session: ClientSession,
    stopped: oneshot::Receiver<()>,
}

impl<'a> Run<'a> {
    fn start(connection: &'a Connection, token: &'a CancelToken) -> Result<Self, DbError> {
        let session = connection.call(connection.client().start_session())?;
        let id = session.id().get("id").cloned().unwrap_or(Bson::Null);
        let handle = format!("dbdelve:{}", Uuid::new());
        let (stop, stopped) = oneshot::channel();
        lock(&connection.stops).insert(handle.clone(), (id, stop));
        let asked = token.0.lock().is_ok_and(|mut running| {
            running.handles.push(handle.clone());
            running.asked
        });
        let run = Self {
            connection,
            token,
            handle,
            session,
            stopped,
        };
        match asked {
            // Cancel landed between two statements of one submission.
            true => Err(plain_error("Cancelled before it was sent.".into())),
            false => Ok(run),
        }
    }

    /// `sent` bounded on the server by the statement timeout, unless the
    /// statement set its own.
    fn tagged(&self, mut sent: Document) -> Document {
        if self.connection.timeout > 0 && !sent.contains_key("maxTimeMS") {
            sent.insert("maxTimeMS", i64::from(self.connection.timeout) * 1000);
        }
        sent
    }

    /// The statement's one operation, its cursor's `getMore`s included: bounded
    /// here by the statement timeout too, and dropped when Cancel says so.
    fn execute<'s, T, F>(
        &'s mut self,
        operation: impl FnOnce(&'s mut ClientSession) -> F,
    ) -> Result<T, DbError>
    where
        F: IntoFuture<Output = mongodb::error::Result<T>> + 's,
    {
        let Self {
            connection,
            handle,
            session,
            stopped,
            ..
        } = self;
        let timeout = connection.timeout;
        let outcome = guarded(|| {
            connection.driver.runtime.block_on(async {
                let bound = async {
                    match timeout {
                        0 => std::future::pending::<()>().await,
                        seconds => {
                            tokio::time::sleep(Duration::from_secs(u64::from(seconds))).await
                        }
                    }
                };
                tokio::select! {
                    outcome = operation(session).into_future() => {
                        Some(outcome.map_err(|error| {
                            ANSWERED.set(refusal(&error));
                            connection.driver.said(&error)
                        }))
                    }
                    Ok(()) = stopped => Some(Err(plain_error("Cancelled.".into()))),
                    () = bound => None,
                }
            })
        })?;
        outcome.unwrap_or_else(|| {
            // What the server's own bound did not stop, or a command that
            // carries none, is stopped the way Cancel stops it.
            let _ = connection.kill(handle);
            Err(plain_error(super::stopped_waiting(timeout)))
        })
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        lock(&self.connection.stops).remove(&self.handle);
        if let Ok(mut running) = self.token.0.lock() {
            running.handles.retain(|handle| *handle != self.handle);
        }
    }
}

/// One command and its reply.
fn command(mut run: Run, database: &Database, sent: Document) -> Result<Document, DbError> {
    let sent = run.tagged(sent);
    run.execute(|session| database.run_command(sent).session(session))
}

/// A cursor command's documents, through as many `getMore`s as it takes, kept
/// to `fetch`'s limit and counted past it. The statement's own `limit` is the
/// only one sent (hard rule 1). A read is stopped at the first document past
/// the limit instead: dropping its cursor kills it on the server, which undoes
/// nothing.
fn read_cursor(
    mut run: Run,
    database: &Database,
    sent: Document,
    fetch: Fetch,
) -> Result<Fetched, DbError> {
    let mut sent = run.tagged(sent);
    let comment = sent.get("comment").cloned();
    let Fetch {
        limit, reads_only, ..
    } = fetch;
    if let (Some(limit), true) = (limit, reads_only) {
        sized_to(&mut sent, limit);
    }
    run.execute(|session| async move {
        let mut action = database.run_cursor_command(sent).session(&mut *session);
        if let Some(comment) = comment {
            action = action.comment(comment);
        }
        // Kept as the server's bytes: a decoded document is several times
        // larger, and is only made one at a time as it becomes a row.
        let mut cursor = action.await?.with_type::<RawDocumentBuf>();
        let mut stream = cursor.stream(session);
        let mut fetched = Fetched::default();
        while let Some(document) = stream.try_next().await? {
            fetched.returned += 1;
            if limit.is_some_and(|limit| fetched.documents.len() >= limit) {
                if reads_only {
                    fetched.stopped = true;
                    break;
                }
                continue;
            }
            fetched.documents.push(document);
            if limit == Some(fetched.documents.len()) {
                fetched.filled = Some(Instant::now());
            }
        }
        Ok(fetched)
    })
}

/// Asks a `find` or `aggregate` for one document past `limit` in its first
/// batch, which is all a read stopped at the limit looks at: left to itself the
/// server answers with a second batch of up to 16 MiB for the one document.
/// A batch size the statement set is its own.
fn sized_to(sent: &mut Document, limit: usize) {
    const LARGEST_BATCH: usize = 10_000;
    let size = i64::try_from(limit.saturating_add(1).min(LARGEST_BATCH)).unwrap_or_default();
    if sent.contains_key("find") {
        if !sent.contains_key("batchSize") {
            sent.insert("batchSize", size);
        }
    } else if sent.contains_key("aggregate")
        && let Ok(cursor) = sent.get_document_mut("cursor")
        && !cursor.contains_key("batchSize")
    {
        cursor.insert("batchSize", size);
    }
}

/// What [`read_cursor`] kept of a cursor's documents.
#[derive(Default)]
struct Fetched {
    documents: Vec<RawDocumentBuf>,
    /// Every document the cursor returned, kept or not.
    returned: usize,
    /// When the kept documents reached the limit.
    filled: Option<Instant>,
    /// Ended at the first document past the limit, so how many more there
    /// were is unknown.
    stopped: bool,
}

impl Fetched {
    /// The kept documents as rows. `elapsed` is how long the run went on past
    /// the last kept one, for [`Connection::query`] to take off its clock.
    fn rows(self) -> Result<QueryResult, DbError> {
        let past = self.returned > self.documents.len();
        let mut result = raw_documents(self.documents)?;
        result.empty_document_rows = result.columns.is_empty();
        result.rows_affected = Some(self.returned as u64);
        result.capped_from = (past && !self.stopped).then_some(self.returned);
        result.stopped = self.stopped.then_some(Stopped::AtLimit);
        if past && let Some(filled) = self.filled {
            result.elapsed = filled.elapsed();
        }
        Ok(result)
    }
}

/// How [`write`]'s error says how many of the command's writes applied, for
/// [`super::applied`] to read back.
pub(super) const APPLIED: &str = " The statement's other writes applied: ";

/// A write command's reply, or its first write error as the failure. The
/// server answers `ok: 1` to a write command whose every write failed, so the
/// reply alone says nothing.
fn write(run: Run, database: &Database, sent: Document) -> Result<Document, DbError> {
    let written = command(run, database, sent)?;
    write_reply(written).map_err(|(answered, error)| {
        ANSWERED.set(answered);
        error
    })
}

/// [`write`]'s reading of a write command's reply, with what the reply says
/// of whether the failed write applied ([`ANSWERED`]).
fn write_reply(written: Document) -> Result<Document, (Option<Answered>, DbError)> {
    if let Some(error) = written
        .get_array("writeErrors")
        .ok()
        .and_then(|errors| errors.first())
        .and_then(Bson::as_document)
    {
        let message = error.get_str("errmsg").unwrap_or("A write failed.");
        let answered = match error.get_i32("code") {
            Ok(code) if unsettled(code) => None,
            _ => Some(Answered::Refused),
        };
        return Err((
            answered,
            plain_error(match number(written.get("n")) {
                0 => message.to_string(),
                n => format!("{message}{APPLIED}{n}."),
            }),
        ));
    }
    if let Ok(error) = written.get_document("writeConcernError") {
        return Err((
            Some(Answered::Applied),
            plain_error(format!(
                "The writes applied, but their write concern failed: {}",
                error.get_str("errmsg").unwrap_or_default()
            )),
        ));
    }
    Ok(written)
}

/// What a failed statement's answer said of whether its write applied, for a
/// verified apply to tell a refusal from a write nothing answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answered {
    /// The server refused it: nothing of it applied.
    Refused,
    /// It applied, and something after it failed: its write concern.
    Applied,
}

thread_local! {
    /// What the last failed statement on this thread was answered with, set
    /// where the reply is read ([`write`], [`Run::execute`]) and taken by
    /// [`Connection::apply_verified`] after each write. Per thread because a
    /// statement is driven on the thread that sends it (`block_on`), and one
    /// apply's writes go out one after another on one thread.
    static ANSWERED: std::cell::Cell<Option<Answered>> = const { std::cell::Cell::new(None) };
}

/// A command the server failed with an answer, which is a refusal unless its
/// code says the operation was stopped part way ([`unsettled`]). Anything
/// else (the socket, the pool, a server that could not be picked) is `None`:
/// nothing answered for the write.
fn refusal(error: &Error) -> Option<Answered> {
    match &*error.kind {
        ErrorKind::Command(failed) if !unsettled(failed.code) => Some(Answered::Refused),
        _ => None,
    }
}

/// Codes a server stops an operation already under way with, which say
/// nothing of whether a write in it applied: interrupted (by a Cancel's
/// `killOp` among others), out of time, or a server stepping down or
/// shutting down under it.
fn unsettled(code: i32) -> bool {
    matches!(code, 50 | 91 | 189 | 262 | 11600 | 11601 | 11602)
}

/// `show collections` and `getCollectionNames()`: every name, sorted, the
/// server's own `system.*` included, since the statement asked the server.
fn collection_names(run: Run, database: &Database) -> Result<QueryResult, DbError> {
    let listed = read_cursor(
        run,
        database,
        doc! { "listCollections": 1, "nameOnly": true, "authorizedCollections": true },
        Fetch::default(),
    )?
    .documents;
    let mut names = Vec::with_capacity(listed.len());
    for raw in listed {
        if let Some(Bson::String(name)) = decoded(&raw)?.remove("name") {
            names.push(name);
        }
    }
    names.sort_unstable();
    document_rows(
        names
            .into_iter()
            .map(|name| doc! { "name": name })
            .collect(),
    )
}

/// The cursor methods chained after `find` or `aggregate`, as the fields of
/// the command they set, and the verbosity of an `explain` among them.
fn chained(
    sent: &mut Document,
    cursor: &[Call<CursorMethod>],
    find: bool,
) -> Result<Option<Bson>, DbError> {
    let mut explain = None;
    let preset: Vec<String> = sent.keys().cloned().collect();
    for call in cursor {
        let args = Args::of(call.method.name(), &call.args);
        let field = match call.method {
            CursorMethod::Sort if find => "sort",
            CursorMethod::Limit if find => "limit",
            CursorMethod::Skip if find => "skip",
            CursorMethod::Projection if find => "projection",
            CursorMethod::Sort
            | CursorMethod::Limit
            | CursorMethod::Skip
            | CursorMethod::Projection => {
                return Err(plain_error(format!(
                    "aggregate's cursor has no {}(); a pipeline stage does that.",
                    args.method
                )));
            }
            CursorMethod::Hint => "hint",
            CursorMethod::Collation => "collation",
            CursorMethod::Comment => "comment",
            CursorMethod::MaxTimeMs => "maxTimeMS",
            CursorMethod::Explain => {
                explain = Some(match args.bson(0)? {
                    None | Some(Bson::Boolean(false)) => "queryPlanner".into(),
                    Some(Bson::Boolean(true)) => "allPlansExecution".into(),
                    Some(verbosity @ Bson::String(_)) => verbosity,
                    Some(_) => return Err(args.not(0, "a verbosity")),
                });
                continue;
            }
            CursorMethod::ToArray | CursorMethod::Pretty => continue,
        };
        // Set both ways, one would silently replace the other.
        if preset.iter().any(|key| key == field) {
            return Err(plain_error(format!(
                "{}() sets {field}, which the statement already sets.",
                args.method
            )));
        }
        sent.insert(field, args.required(0)?);
    }
    Ok(explain)
}

/// Whether a `find` returns each document's top-level fields as stored, so a
/// cell is the field's whole value: no projection but plain inclusions and
/// exclusions of top-level fields, and none of the options that return
/// something else. A `{"a.b": 1}` projection returns part of `a`, and writing
/// that part back would drop the rest.
fn returns_whole_documents(sent: &Document) -> bool {
    let plain = |(field, value): (&String, &Bson)| {
        mql::writable_field(field)
            && matches!(
                value,
                Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)
            )
    };
    !sent.contains_key("returnKey")
        && !sent.contains_key("showRecordId")
        && match sent.get("projection") {
            None => true,
            Some(Bson::Document(projection)) => projection.iter().all(plain),
            Some(_) => false,
        }
}

/// `.explain(verbosity)`: the command wrapped in an `explain`, which takes the
/// comment and the time bound itself rather than inside what it explains.
fn explained(
    mut run: Run,
    database: &Database,
    sent: Document,
    verbosity: Bson,
) -> Result<QueryResult, DbError> {
    let mut sent = run.tagged(sent);
    let generic: Vec<(&str, Bson)> = ["comment", "maxTimeMS"]
        .into_iter()
        .filter_map(|field| sent.remove(field).map(|value| (field, value)))
        .collect();
    let mut explain = doc! { "explain": sent, "verbosity": verbosity };
    explain.extend(
        generic
            .into_iter()
            .map(|(field, value)| (field.to_string(), value)),
    );
    reply(run.execute(|session| database.run_command(explain).session(session))?)
}

/// mongosh refuses an update that would replace the document, and a
/// replacement that would update it, before anything is sent: the server
/// takes either for the other.
fn operators(method: Method, update: &Bson) -> Result<(), DbError> {
    let operators = match update {
        Bson::Document(fields) if !fields.is_empty() => {
            fields.keys().filter(|key| key.starts_with('$')).count() == fields.len()
        }
        // An aggregation pipeline is an update.
        Bson::Array(_) => true,
        _ => false,
    };
    let replacement =
        matches!(update, Bson::Document(fields) if !fields.keys().any(|key| key.starts_with('$')));
    match method {
        Method::ReplaceOne | Method::FindOneAndReplace if !replacement => {
            Err(plain_error(format!(
                "{}'s replacement holds update operators; updateOne applies them.",
                method.name()
            )))
        }
        Method::UpdateOne | Method::UpdateMany | Method::FindOneAndUpdate if !operators => {
            Err(plain_error(format!(
                "{}'s update is not all update operators ($set, $inc, …), so it would replace \
                 the document; replaceOne does that.",
                method.name()
            )))
        }
        _ => Ok(()),
    }
}

/// The document with an `_id`, minted here when it has none, as every driver
/// does: the server would mint one too, and not say which.
fn with_id(document: Document) -> (Bson, Document) {
    match document.get("_id").cloned() {
        Some(id) => (id, document),
        None => {
            let id = Bson::ObjectId(ObjectId::new());
            let mut first = doc! { "_id": id.clone() };
            first.extend(document);
            (id, first)
        }
    }
}

/// The name the server's helpers give an index nobody named: `a_1_b_-1`.
fn index_name(key: &Document) -> String {
    key.iter()
        .map(|(field, kind)| match kind {
            Bson::String(kind) => format!("{field}_{kind}"),
            other => format!("{field}_{}", cell(other).unwrap_or_default()),
        })
        .collect::<Vec<_>>()
        .join("_")
}

fn number(value: Option<&Bson>) -> i64 {
    match value {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Double(n)) => *n as i64,
        _ => 0,
    }
}

/// The server's count of the documents a write touched, which on an update is
/// the ones it matched, as an unchanged row still counts on Postgres.
fn affected(mut result: QueryResult, written: &Document) -> QueryResult {
    result.rows_affected = u64::try_from(number(written.get("n"))).ok();
    result
}

/// One step of a verified apply, read into the statements the driver runs.
struct Prepared {
    write: Target,
    reread: Option<Target>,
    read_back: Option<Target>,
}

/// `step` as the statements to send, or `None` when anything in it is not what
/// dbdelve would have written for it: the write must be exactly one `insertOne`,
/// `updateOne` or `deleteOne` of its [`StepKind`] that [`mql::is_generated_write`]
/// admits, its re-read exactly the `find` of the same `_id`
/// ([`mql::browse::row_reread`]), and a read-back that same `find`. Read off
/// the parse, not off what the caller says the step is.
fn prepared(step: &VerifiedStep) -> Option<Prepared> {
    let one = |text: &str| {
        let mut statements = mql::parse(text).ok()?;
        match statements.len() {
            1 => statements.pop().map(|statement| statement.target),
            _ => None,
        }
    };
    let write = one(&step.sql).filter(|target| match target {
        Target::Collection {
            database: None,
            call,
            cursor,
            ..
        } => {
            cursor.is_empty()
                && matches!(
                    (step.kind, call.method),
                    (StepKind::Insert, Method::InsertOne)
                        | (StepKind::Update, Method::UpdateOne)
                        | (StepKind::Delete, Method::DeleteOne)
                )
        }
        _ => false,
    })?;
    if !mql::is_generated_write(&step.sql) {
        return None;
    }
    let reread = match (step.kind, &step.reread) {
        (StepKind::Insert, None) => None,
        (StepKind::Update | StepKind::Delete, Some(read))
            if mql::browse::row_reread(&step.sql).as_deref() == Some(read)
                && mql::browse::is_generated_read(read) =>
        {
            Some(one(read)?)
        }
        _ => return None,
    };
    // The read-back is the `find` of this step's own `_id`, as the re-read is,
    // not just some read dbdelve could have written.
    let read_back = match &step.read_back {
        None => None,
        Some(read)
            if mql::browse::row_reread(&step.sql).as_deref() == Some(read)
                && mql::browse::is_generated_read(read) =>
        {
            Some(one(read)?)
        }
        Some(_) => return None,
    };
    Some(Prepared {
        write,
        reread,
        read_back,
    })
}

/// How the document as it was fetched differs from its re-read, which is the
/// `find` of its `_id` ([`mql::browse::row_reread`]).
///
/// No document is [`Drift::Gone`], and more than one is [`Drift::Ambiguous`].
/// The whole document is compared, by field name and never by position, since
/// the server may send fields in any order: each fetched field must be in the
/// re-read with the same text and the same `$type` tag, a field fetched
/// [`MISSING`] must still be absent from it (a null is not a missing field),
/// and a field the fetch did not hold is a difference. Names and text are
/// compared byte for byte, with no Unicode normalisation, so `1` the int and
/// `1` the double, and `café` written two ways, are different values.
fn document_drift(before: &[FetchedCell], reread: &QueryResult) -> Option<Drift> {
    match reread.rows.as_slice() {
        [] => return Some(Drift::Gone),
        [_] => {}
        rows => return Some(Drift::Ambiguous(rows.len())),
    }
    // Its text names another value as well as its own, so equal text proves
    // nothing. A fetch that held one was never editable.
    if reread.read_only_reason.as_deref() == Some(AMBIGUOUS) {
        return Some(Drift::Changed);
    }
    let row = &reread.rows[0];
    let tags = reread.cell_types.first();
    let position = |name: &str| reread.columns.iter().position(|column| column.name == name);
    let held =
        before.iter().all(
            |cell| match (position(&cell.column), cell.cell_type.as_deref()) {
                (None, Some(MISSING)) => true,
                (None, _) | (Some(_), Some(MISSING)) => false,
                (Some(at), tag) => {
                    row.get(at) == cell.text.as_deref()
                        && tag
                            .zip(tags.and_then(|tags| tags.get(at)))
                            .is_none_or(|(fetched, now)| fetched == *now)
                }
            },
        );
    let whole = reread
        .columns
        .iter()
        .all(|column| before.iter().any(|cell| cell.column == column.name));
    (!(held && whole)).then_some(Drift::Changed)
}

/// A reply as one row of its fields.
fn reply(reply: Document) -> Result<QueryResult, DbError> {
    documents(vec![reply])
}

/// A method's arguments, read as the types its command needs.
struct Args<'a> {
    method: &'static str,
    args: &'a [Arg],
}

impl<'a> Args<'a> {
    fn of(method: &'static str, args: &'a [Arg]) -> Self {
        Self { method, args }
    }

    fn value(&self, index: usize) -> Option<&Value> {
        self.args.get(index).map(|arg| &arg.value)
    }

    fn bson(&self, index: usize) -> Result<Option<Bson>, DbError> {
        self.value(index).map(bson).transpose()
    }

    fn required(&self, index: usize) -> Result<Bson, DbError> {
        self.bson(index)?.ok_or_else(|| self.not(index, "given"))
    }

    /// An optional document, where `null` is as good as leaving it out.
    fn document(&self, index: usize) -> Result<Option<Document>, DbError> {
        match self.bson(index)? {
            None | Some(Bson::Null) => Ok(None),
            Some(Bson::Document(document)) => Ok(Some(document)),
            Some(_) => Err(self.not(index, "a document")),
        }
    }

    fn required_document(&self, index: usize) -> Result<Document, DbError> {
        self.document(index)?
            .ok_or_else(|| self.not(index, "a document"))
    }

    fn documents(&self, index: usize) -> Result<Vec<Document>, DbError> {
        match self.bson(index)? {
            Some(Bson::Array(values)) => values
                .into_iter()
                .map(|value| match value {
                    Bson::Document(document) => Ok(document),
                    _ => Err(self.not(index, "an array of documents")),
                })
                .collect(),
            _ => Err(self.not(index, "an array of documents")),
        }
    }

    /// A pipeline, or none.
    fn pipeline(&self, index: usize) -> Result<Vec<Document>, DbError> {
        match self.value(index) {
            None => Ok(Vec::new()),
            Some(_) => self.documents(index),
        }
    }

    fn string(&self, index: usize) -> Result<String, DbError> {
        match self.bson(index)? {
            Some(Bson::String(text)) => Ok(text),
            _ => Err(self.not(index, "a string")),
        }
    }

    fn not(&self, index: usize, what: &str) -> DbError {
        plain_error(format!(
            "{}'s argument {} is not {what}.",
            self.method,
            index + 1
        ))
    }
}

/// `options` added to `sent`, each one a key `method` takes. The server reads
/// them as the command's own fields, so one naming a field the statement set
/// (`pipeline`, `filter`, the collection) would replace it and run something
/// other than what was classified.
fn merged(
    sent: &mut Document,
    method: &str,
    options: Document,
    takes: &[&str],
) -> Result<(), DbError> {
    for (key, value) in options {
        if !takes.contains(&key.as_str()) {
            return Err(plain_error(format!("{method} takes no option {key}.")));
        }
        if sent.contains_key(&key) {
            return Err(plain_error(format!(
                "{method}'s option {key} is one the statement already sets."
            )));
        }
        sent.insert(key, value);
    }
    Ok(())
}

/// What `createIndex` and `createIndexes` take beside the key.
const INDEX_OPTIONS: [&str; 19] = [
    "name",
    "unique",
    "sparse",
    "background",
    "expireAfterSeconds",
    "partialFilterExpression",
    "collation",
    "hidden",
    "storageEngine",
    "weights",
    "default_language",
    "language_override",
    "textIndexVersion",
    "2dsphereIndexVersion",
    "bits",
    "min",
    "max",
    "wildcardProjection",
    "v",
];

/// A literal as the BSON it spells.
fn bson(value: &Value) -> Result<Bson, DbError> {
    Ok(match value {
        Value::Null => Bson::Null,
        Value::Bool(value) => Bson::Boolean(*value),
        Value::Int32(n) => Bson::Int32(*n),
        Value::Int64(n) => Bson::Int64(*n),
        Value::Double(n) => Bson::Double(*n),
        Value::Decimal128(text) => Bson::Decimal128(
            text.parse()
                .map_err(|_| plain_error(format!("{text} does not fit in a Decimal128.")))?,
        ),
        Value::String(text) => Bson::String(text.clone()),
        Value::ObjectId(bytes) => {
            Bson::ObjectId(bytes.map_or_else(ObjectId::new, ObjectId::from_bytes))
        }
        Value::Date(millis) => Bson::DateTime(DateTime::from_millis(*millis)),
        Value::Binary { subtype, bytes } => Bson::Binary(Binary {
            subtype: (*subtype).into(),
            bytes: bytes.clone(),
        }),
        Value::Timestamp { t, i } => Bson::Timestamp(Timestamp {
            time: *t,
            increment: *i,
        }),
        // BSON stores a regex's options sorted.
        Value::Regex { pattern, flags } => Bson::RegularExpression(Regex {
            pattern: pattern.clone(),
            options: {
                let mut options = flags.chars().collect::<Vec<_>>();
                options.sort_unstable();
                options.into_iter().collect()
            },
        }),
        Value::Code(code) => Bson::JavaScriptCode(code.clone()),
        Value::MinKey => Bson::MinKey,
        Value::MaxKey => Bson::MaxKey,
        Value::Document(fields) => Bson::Document(
            fields
                .iter()
                .map(|(key, value)| Ok((key.clone(), bson(value)?)))
                .collect::<Result<Document, DbError>>()?,
        ),
        Value::Array(values) => Bson::Array(values.iter().map(bson).collect::<Result<_, _>>()?),
    })
}

fn document_rows(rows: Vec<Document>) -> Result<QueryResult, DbError> {
    let mut result = documents(rows)?;
    result.empty_document_rows = result.columns.is_empty();
    Ok(result)
}

fn distinct_rows(
    mut reply: Document,
    key: &str,
    limit: Option<usize>,
) -> Result<QueryResult, DbError> {
    let values = match reply.remove("values") {
        Some(Bson::Array(values)) => values,
        _ => Vec::new(),
    };
    let returned = values.len();
    let mut result = document_rows(
        values
            .into_iter()
            .take(limit.unwrap_or(returned))
            .map(|value| doc! { key: value })
            .collect(),
    )?;
    result.rows_affected = Some(returned as u64);
    result.capped_from = (returned > result.rows.len()).then_some(returned);
    Ok(result)
}

/// Documents as rows. Every top-level field any of them has is a column, `_id`
/// first and the rest in the order first seen; a document without the field
/// leaves its cell [`MISSING`], which is not the null a document can hold.
fn documents(documents: Vec<Document>) -> Result<QueryResult, DbError> {
    let names = field_names(
        documents
            .iter()
            .flat_map(Document::keys)
            .map(|name| Ok(name.as_str())),
    )?;
    packed(&names, documents.into_iter().map(Ok))
}

/// A cursor's documents as rows, as [`documents`] makes them, each decoded
/// only as it is packed and its bytes freed once it is.
fn raw_documents(documents: Vec<RawDocumentBuf>) -> Result<QueryResult, DbError> {
    let names = field_names(
        documents
            .iter()
            .flat_map(|document| document.iter_elements())
            .map(|field| {
                field
                    .map(|element| element.key())
                    .map_err(|error| plain_error(error.to_string()))
            }),
    )?;
    packed(
        &names,
        documents.into_iter().map(|document| decoded(&document)),
    )
}

fn decoded(document: &RawDocument) -> Result<Document, DbError> {
    Document::try_from(document).map_err(|error| plain_error(error.to_string()))
}

/// Every top-level field name once, `_id` first and the rest in the order
/// first seen.
fn field_names<'a>(
    fields: impl Iterator<Item = Result<&'a str, DbError>>,
) -> Result<Vec<String>, DbError> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for name in fields {
        let name = name?;
        if seen.insert(name) {
            names.push(name.to_string());
        }
    }
    names.sort_by_key(|name| name != "_id");
    Ok(names)
}

fn packed(
    names: &[String],
    documents: impl ExactSizeIterator<Item = Result<Document, DbError>>,
) -> Result<QueryResult, DbError> {
    let positions: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(at, name)| (name.as_str(), at))
        .collect();
    let mut rows = Vec::with_capacity(documents.len());
    let mut cell_types = Vec::with_capacity(documents.len());
    let mut bytes = 0;
    let mut ambiguous = false;
    for document in documents {
        let document = document?;
        let mut row = vec![None; names.len()];
        let mut types = vec![MISSING; names.len()];
        for (name, value) in &document {
            let at = positions[name.as_str()];
            row[at] = cell(value);
            types[at] = type_alias(value);
            ambiguous = ambiguous || !reads_back(value);
        }
        let row = Row::try_from(row)?;
        bytes += row.text_len();
        rows.push(row);
        cell_types.push(types);
    }
    let columns = names
        .iter()
        .enumerate()
        .map(|(at, name)| Column {
            name: name.clone(),
            data_type: Some(shared_type(cell_types.iter().map(|types| types[at])).into()),
        })
        .collect();
    Ok(QueryResult {
        columns,
        rows_affected: Some(rows.len() as u64),
        rows,
        cell_types,
        bytes,
        ambiguous_json: Some(ambiguous),
        read_only_reason: ambiguous.then(|| AMBIGUOUS.to_string()),
        ..QueryResult::default()
    })
}

/// Why a result holding a value [`reads_back`] refuses is not edited, and why
/// a re-read holding one is never taken for the row that was read.
const AMBIGUOUS: &str = "A field holds a document with a field named like an Extended JSON \
                         type ($numberLong, $date, …), which its text cannot tell from that \
                         type, so its documents cannot be checked before a write.";

/// Whether a value's cell text reads back as exactly that value, byte for byte.
/// A document or an array is shown as Extended JSON, where a literal
/// `{"$numberLong": "7"}` and the long 7 are one text: comparing that text
/// would take one for the other. A scalar's text is told apart by its type.
fn reads_back(value: &Bson) -> bool {
    let shown_as_json = matches!(
        value,
        Bson::Document(_)
            | Bson::Array(_)
            | Bson::JavaScriptCodeWithScope(_)
            | Bson::Symbol(_)
            | Bson::Undefined
            | Bson::DbPointer(_)
    );
    if !shown_as_json {
        return true;
    }
    let bytes = |value: Bson| {
        let mut bytes = Vec::new();
        doc! { "v": value }
            .to_writer(&mut bytes)
            .ok()
            .map(|()| bytes)
    };
    Bson::try_from(typed_json(value))
        .ok()
        .and_then(bytes)
        .is_some_and(|read| Some(read) == bytes(value.clone()))
}

/// A column's one type when its values agree, else `mixed`. A null or a
/// missing field agrees with anything; a column of nothing else is `null`.
fn shared_type<'a>(types: impl Iterator<Item = &'a str>) -> &'a str {
    let mut present = types.filter(|alias| ![MISSING, "null"].contains(alias));
    match present.next() {
        None => "null",
        Some(first) if present.all(|alias| alias == first) => first,
        Some(_) => "mixed",
    }
}

/// A value as its cell shows it: a scalar in the shell's own spelling, which a
/// statement reads back as the same value, and a document or an array as
/// Extended JSON on one line ([`typed_json`]), which the inspector
/// pretty-prints and a statement reads back as the same value too.
fn cell(value: &Bson) -> Cell {
    Some(match value {
        Bson::Null => return None,
        Bson::String(text) => text.clone(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(n) => double(*n),
        Bson::Decimal128(n) => n.to_string(),
        Bson::Boolean(value) => value.to_string(),
        Bson::DateTime(date) => iso_date(*date),
        Bson::ObjectId(id) => id.to_hex(),
        Bson::Binary(binary) => match (
            u8::from(binary.subtype),
            <[u8; 16]>::try_from(binary.bytes.as_slice()),
        ) {
            (4, Ok(bytes)) => Uuid::from_bytes(bytes).to_string(),
            (subtype, _) => format!("BinData({subtype}, '{}')", STANDARD.encode(&binary.bytes)),
        },
        Bson::Timestamp(at) => format!("Timestamp({{ t: {}, i: {} }})", at.time, at.increment),
        Bson::RegularExpression(regex) => {
            let literal = format!("/{}/{}", regex.pattern, regex.options);
            let plain = !regex.pattern.is_empty()
                && !regex.pattern.starts_with('*')
                && !regex.pattern.ends_with('\\')
                && !regex
                    .pattern
                    .contains(['/', '[', '\0', '\n', '\r', '\u{2028}', '\u{2029}'])
                && regex.options.bytes().all(|flag| b"imsux".contains(&flag));
            // Let the parser check delimiters and classes. Adding an escape would change the BSON.
            if plain
                || matches!(
                    mql::coerce(&literal, Some("regex")),
                    Ok(Value::Regex { pattern, flags })
                        if pattern == regex.pattern && flags == regex.options
                )
            {
                literal
            } else {
                typed_json(value).to_string()
            }
        }
        Bson::JavaScriptCode(code) => format!("Code({})", single_quoted(code)),
        Bson::MinKey => "MinKey()".into(),
        Bson::MaxKey => "MaxKey()".into(),
        // Deprecated types too, which the shell has no constructor for.
        Bson::Document(_)
        | Bson::Array(_)
        | Bson::JavaScriptCodeWithScope(_)
        | Bson::Symbol(_)
        | Bson::Undefined
        | Bson::DbPointer(_) => typed_json(value).to_string(),
    })
}

/// Containers and legacy BSON types already have Extended JSON cell text.
pub(super) fn json_cell(text: &str, tag: &str) -> Option<serde_json::Value> {
    let tag = cell_type(tag)?;
    if tag == "string" {
        return None;
    }
    if text.starts_with(['{', '[']) {
        return serde_json::from_str(text).ok();
    }
    let value = mql::coerce(text, Some(tag)).ok()?;
    match value {
        Value::ObjectId(None) => None,
        value => Some(typed_json(&bson(&value).ok()?)),
    }
}

/// Relaxed Extended JSON, except that a long and a whole double keep their
/// canonical wrappers. Relaxed spells both as a bare number, which reads back
/// -- by Extended JSON's rules and the shell's alike -- as an int, so editing
/// a document's cell would quietly retype every such value inside it.
fn typed_json(value: &Bson) -> serde_json::Value {
    let typed_document = |document: &Document| {
        serde_json::Value::Object(
            document
                .iter()
                .map(|(key, value)| (key.clone(), typed_json(value)))
                .collect(),
        )
    };
    match value {
        Bson::Document(document) => typed_document(document),
        Bson::Array(values) => serde_json::Value::Array(values.iter().map(typed_json).collect()),
        Bson::JavaScriptCodeWithScope(code) => serde_json::Value::Object(
            [
                ("$code".into(), code.code.clone().into()),
                ("$scope".into(), typed_document(&code.scope)),
            ]
            .into_iter()
            .collect(),
        ),
        Bson::Int64(_) => value.clone().into_canonical_extjson(),
        Bson::Double(n) if n.fract() == 0.0 => value.clone().into_canonical_extjson(),
        _ => value.clone().into_relaxed_extjson(),
    }
}

/// As JavaScript prints a number, so it reads back as the same one: `2` for
/// a whole double, an exponent past where JavaScript writes one.
fn double(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if n != 0.0 && !(1e-6..1e21).contains(&n.abs()) {
        format!("{n:e}")
    } else {
        n.to_string()
    }
}

/// UTC with milliseconds, always three of them. A date past what ISO-8601
/// years spell is shown as the shell's `$date` wrapper instead.
fn iso_date(date: DateTime) -> String {
    const ISO: &[BorrowedFormatItem] =
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(date.timestamp_millis()) * 1_000_000)
        .ok()
        .and_then(|at| at.format(ISO).ok())
        .unwrap_or_else(|| Bson::DateTime(date).into_relaxed_extjson().to_string())
}

/// A JavaScript single-quoted string.
fn single_quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            c => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    #[test]
    fn ssm_is_refused_before_background_sockets_start() {
        let mut config = mongo("db.example.test", None);
        config.server.sslmode = SslMode::Disable;
        config.server.ssm = Some(crate::db::SsmTunnel {
            target: "i-0123456789abcdef0".into(),
            aws_cli: Some(std::env::temp_dir().join("dbdelve-nonexistent-aws-cli")),
            ..Default::default()
        });
        let error = Connection::open(&config).err().unwrap();
        assert!(
            error.message.contains("SSM is not supported on MongoDB"),
            "{}",
            error.message
        );
    }
    use super::*;
    use crate::db::{ConnectionConfig, Engine, SshTunnel};

    fn url(url: &str) -> MongoConfig {
        config_from_url(url).unwrap_or_else(|error| panic!("{url}: {error}"))
    }

    fn mongo(host: &str, port: Option<u16>) -> MongoConfig {
        MongoConfig {
            server: ServerConfig {
                host: host.into(),
                port,
                ..ServerConfig::default()
            },
            ..MongoConfig::default()
        }
    }

    #[test]
    fn a_collection_is_created_with_its_options_and_every_index_but_its_ids() {
        let indexes = [
            doc! { "v": 2, "key": { "_id": 1 }, "name": "_id_" },
            doc! { "v": 2, "key": { "code": 1 }, "name": "by_code", "clustered": true },
            doc! { "v": 2, "key": { "external_id": 1 }, "name": "external_id_1", "unique": true },
        ];
        assert_eq!(
            create_statements("accounts", &Document::new(), &indexes),
            "db.createCollection(\"accounts\");\n\
             db.getCollection(\"accounts\").createIndex({\"external_id\": 1}, \
             {\"name\": \"external_id_1\", \"unique\": true});"
        );

        // Every type the shell would otherwise read as another reads back as
        // itself.
        let options = doc! {
            "validator": {
                "at": { "$gte": DateTime::from_millis(1_705_311_000_000) },
                "name": Regex { pattern: "^a/b".into(), options: "i".into() },
                "seats": { "$lt": 9_000_000_000_i64 },
                "ratio": 2.0,
            },
        };
        let index = doc! {
            "v": 2,
            "key": { "at": -1 },
            "name": "recent",
            "partialFilterExpression": { "at": { "$gt": DateTime::from_millis(0) } },
        };
        let written = create_statements("c", &options, std::slice::from_ref(&index));
        assert!(
            written.contains("ISODate(\"2024-01-15T09:30:00.000Z\")"),
            "{written}"
        );
        let read: Vec<Vec<Bson>> = mql::parse(&written)
            .expect(&written)
            .into_iter()
            .map(|statement| match statement.target {
                Target::Database { call, .. } => call.args,
                Target::Collection { call, .. } => call.args,
                Target::Show(_) => unreachable!(),
            })
            .map(|args| args.iter().map(|arg| bson(&arg.value).unwrap()).collect())
            .collect();
        let mut index_options = index.clone();
        index_options.remove("v");
        let key = index_options.remove("key").unwrap();
        assert_eq!(
            read,
            [
                vec![Bson::String("c".into()), Bson::Document(options)],
                vec![key, Bson::Document(index_options)],
            ]
        );
    }

    #[test]
    fn a_cursor_method_never_replaces_what_the_options_set() {
        let cursor = |text: &str| match mql::parse(text).expect(text).remove(0).target {
            mql::Target::Collection { cursor, .. } => cursor,
            target => panic!("{text}: {target:?}"),
        };
        for (field, chain) in [
            ("sort", ".sort({a: 1})"),
            ("limit", ".limit(5)"),
            ("skip", ".skip(5)"),
            ("projection", ".projection({a: 1})"),
            ("hint", ".hint({a: 1})"),
            ("collation", ".collation({locale: 'en'})"),
            ("comment", ".comment('x')"),
            ("maxTimeMS", ".maxTimeMS(5)"),
        ] {
            let cursor = cursor(&format!("db.c.find(){chain}"));
            let mut sent = doc! { field: 1 };
            let refused = chained(&mut sent, &cursor, true).expect_err(chain);
            assert!(
                refused.message.contains("already sets"),
                "{}",
                refused.message
            );
            assert_eq!(sent, doc! { field: 1 }, "{chain}");

            let mut sent = Document::new();
            chained(&mut sent, &cursor, true).expect(chain);
            assert!(sent.contains_key(field), "{chain}");
        }
        // Chained twice, the later one wins, as in mongosh.
        let mut sent = Document::new();
        chained(&mut sent, &cursor("db.c.find().limit(1).limit(2)"), true).expect("two limits");
        assert_eq!(sent.get("limit"), Some(&Bson::Int32(2)));
    }

    #[test]
    fn a_url_fills_the_fields_without_inventing_a_port_or_a_user() {
        let config = url("mongodb://dbdelve:dbdelve@127.0.0.1:57017/dbdelve_dev");
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, Some(57017));
        assert_eq!(config.server.database, "dbdelve_dev");
        assert_eq!(config.server.user, "dbdelve");
        assert_eq!(config.server.password, "dbdelve");
        assert_eq!(config.server.sslmode, SslMode::Prefer);
        assert!(!config.srv);
        assert_eq!(config.options, "");

        let config = url("mongodb://db.example.test");
        assert_eq!(config.server.port, None);
        assert_eq!(config.server.database, "");
        // No credentials at all is an ordinary local server.
        assert_eq!(config.server.user, "");
        assert_eq!(config.server.password, "");

        let config = ConnectionConfig::from_url("mongodb://db.example.test/app").unwrap();
        assert_eq!(config.engine(), Engine::MongoDb);
        assert!(config.server().is_some(), "a server half, for the Keychain");
    }

    #[test]
    fn a_username_holding_an_at_and_a_blank_password_read_back_as_typed() {
        for url in [
            "mongodb://someone%40example.com:@db.example.test/app",
            "mongodb://someone@example.com:@db.example.test/app",
            "mongodb://someone@example.com@db.example.test/app",
        ] {
            let config = config_from_url(url).unwrap();
            assert_eq!(config.server.user, "someone@example.com", "{url}");
            assert_eq!(config.server.password, "", "{url}");
            assert_eq!(config.server.host, "db.example.test", "{url}");
        }
        assert_eq!(
            url("mongodb://u:p%40ss%3Aw%2Frd@h/caf%C3%A9").server,
            ServerConfig {
                host: "h".into(),
                database: "café".into(),
                user: "u".into(),
                password: "p@ss:w/rd".into(),
                ..ServerConfig::default()
            }
        );
    }

    #[test]
    fn a_seed_list_keeps_its_ports_and_its_options_pass_through_as_typed() {
        let config =
            url("mongodb://u:p@h1:27017,[::1]:27018/app?replicaSet=rs0&tls=true&authSource=admin");
        assert_eq!(config.server.host, "h1:27017,[::1]:27018");
        assert_eq!(config.server.port, None);
        assert_eq!(config.options, "replicaSet=rs0&authSource=admin");
        assert_eq!(config.server.sslmode, SslMode::VerifyFull);
    }

    #[test]
    fn an_srv_url_means_verified_tls_unless_it_says_otherwise() {
        let config = url("mongodb+srv://cluster0.example.net/app?retryWrites=true");
        assert!(config.srv);
        assert_eq!(config.server.host, "cluster0.example.net");
        assert_eq!(config.server.port, None);
        assert_eq!(config.server.sslmode, SslMode::VerifyFull);
        assert_eq!(config.options, "retryWrites=true");
        assert_eq!(config.endpoint(), "cluster0.example.net");

        assert_eq!(
            url("mongodb+srv://cluster0.example.net/?tls=false")
                .server
                .sslmode,
            SslMode::Disable
        );
        assert!(config_from_url("mongodb+srv://cluster0.example.net:27017/app").is_err());
    }

    #[test]
    fn the_tls_keys_become_the_mode_and_are_never_passed_through() {
        for (query, sslmode) in [
            ("tls=true", SslMode::VerifyFull),
            ("ssl=true", SslMode::VerifyFull),
            (
                "tls=true&tlsAllowInvalidCertificates=true",
                SslMode::Require,
            ),
            ("tlsInsecure=true", SslMode::Require),
            ("tls=true&tlsAllowInvalidHostnames=true", SslMode::VerifyCa),
            ("tls=false", SslMode::Disable),
        ] {
            let config = url(&format!("mongodb://h/app?{query}"));
            assert_eq!(config.server.sslmode, sslmode, "{query}");
            assert_eq!(config.options, "", "{query}");
        }

        let config = url("mongodb://h/app?tls=true&tlsCAFile=%2Fetc%2Fssl%2Fca.pem");
        assert_eq!(config.server.sslmode, SslMode::VerifyFull);
        assert_eq!(
            config.server.root_certificate.as_deref(),
            Some("/etc/ssl/ca.pem")
        );
        // A root nothing would consult is not kept to look as though it were.
        assert_eq!(
            url("mongodb://h/?tlsInsecure=true&tlsCAFile=/ca.pem")
                .server
                .root_certificate,
            None
        );

        for (query, named) in [
            ("tls=false&tlsCAFile=/ca.pem", "tls=false"),
            ("tlsCertificateKeyFile=/me.pem", "tlsCertificateKeyFile"),
            ("tls=maybe", "tls=maybe"),
            ("bogus=1", "bogus"),
        ] {
            let error = config_from_url(&format!("mongodb://h/app?{query}")).unwrap_err();
            assert!(error.contains(named), "{query}: {error}");
        }
    }

    #[test]
    fn a_url_asking_for_aws_iam_is_read_as_one_and_keeps_its_other_options() {
        for scheme in ["mongodb", "mongodb+srv"] {
            let config = url(&format!(
                "{scheme}://cluster.example.net/?authSource=%24external\
                 &authMechanism=MONGODB-AWS&retryWrites=true"
            ));
            assert!(uses_aws_iam(&config.options), "{scheme}");
            assert_eq!(config.srv, scheme == "mongodb+srv");
            assert_eq!(config.server.sslmode, SslMode::VerifyFull, "{scheme}");
            assert_eq!(
                config.options,
                "authSource=%24external&authMechanism=MONGODB-AWS&retryWrites=true"
            );
            assert_eq!(
                (config.server.user.as_str(), ""),
                ("", &*config.server.password)
            );
            // Neither is a connection-string option, so no URL sets either.
            assert_eq!(
                (config.aws_profile.as_str(), config.aws_region.as_str()),
                ("", "")
            );
        }
        assert!(!uses_aws_iam(
            &url("mongodb://ada:pw@h/app?authSource=admin").options
        ));
        assert!(!uses_aws_iam("authMechanism=SCRAM-SHA-256"));
        // The driver decodes the value, so the picker reads it decoded too.
        assert!(uses_aws_iam("authMechanism=MONGODB%2DAWS"));
        assert_eq!(
            with_aws_iam("authMechanism=MONGODB%2DAWS&w=1", false),
            "w=1"
        );
    }

    #[test]
    fn aws_secrets_in_a_url_or_the_options_are_refused_not_stored() {
        for login in ["AKIA:secret", ":secret"] {
            let keys = config_from_url(&format!("mongodb://{login}@h/?authMechanism=MONGODB-AWS"));
            assert!(
                keys.is_err_and(|said| said.contains("AWS access keys")),
                "{login}"
            );
        }
        for properties in [
            "authMechanismProperties=AWS_SESSION_TOKEN:abc",
            "AUTHMECHANISMPROPERTIES=aws%5Fsession%5Ftoken%3Aabc",
            // A stray `%` the driver passes over, and so must this.
            "authMechanismProperties=AWS%5FSESSION%5FTOKEN:abc%",
            " authMechanismProperties =AWS_SESSION_TOKEN:abc",
            // One the driver cannot parse, and would quote back.
            "authMechanismProperties=AWS_SESSION_TOKEN=abc",
        ] {
            assert!(aws_secret_in(properties).is_some(), "{properties}");
            let url = format!("mongodb://h/?authMechanism=MONGODB-AWS&{properties}");
            // Refused either way: the last one for its encoding, before this.
            let said = config_from_url(&url).unwrap_err();
            assert!(!said.contains("abc"), "{said}");
        }
        assert_eq!(
            aws_secret_in("authMechanismProperties=SERVICE_NAME:x"),
            None
        );

        // Nor is the login made in the clear, refused before anything dials.
        let clear = MongoConfig {
            server: ServerConfig {
                host: "h".into(),
                sslmode: SslMode::Disable,
                ..ServerConfig::default()
            },
            options: AWS_IAM_OPTIONS.into(),
            ..MongoConfig::default()
        };
        let refused = Connection::open(&clear).err().unwrap();
        assert!(
            refused.message.contains("only over TLS"),
            "{}",
            refused.message
        );

        // A hand-written profile's, which no URL or form can give it.
        let mut keyed = MongoConfig {
            options: AWS_IAM_OPTIONS.into(),
            ..MongoConfig::default()
        };
        assert_eq!(keyed.aws_keys(), None);
        keyed.server.password = "secret".into();
        assert!(keyed.aws_keys().is_some());
        keyed.options.clear();
        assert_eq!(keyed.aws_keys(), None);
    }

    #[test]
    fn switching_aws_iam_writes_each_key_once_and_keeps_the_rest() {
        let on = with_aws_iam(
            "replicaSet=rs0&authSource=admin&authMechanism=PLAIN&w=1",
            true,
        );
        assert_eq!(on, format!("replicaSet=rs0&w=1&{AWS_IAM_OPTIONS}"));
        // Picking it again, or over a pasted URL that already asked for it.
        assert_eq!(with_aws_iam(&on, true), on);
        assert_eq!(with_aws_iam("", true), AWS_IAM_OPTIONS);

        assert_eq!(with_aws_iam(&on, false), "replicaSet=rs0&w=1");
        assert_eq!(
            with_aws_iam("authSource=$external&AUTHMECHANISM=MONGODB-AWS", false),
            ""
        );
        // Off takes out only what on wrote: another mechanism is the user's.
        for x509 in [
            "authMechanism=MONGODB-X509&authSource=admin",
            "authMechanism=MONGODB-X509&authSource=%24external",
        ] {
            assert_eq!(with_aws_iam(x509, false), x509);
        }
    }

    #[test]
    fn the_aws_profile_and_region_never_reach_the_drivers_uri() {
        let config = MongoConfig {
            server: ServerConfig {
                host: "cluster.example.net".into(),
                // A password saved before the profile moved to AWS IAM, read
                // back from the keychain at connect: with no user it is not
                // sent, so it cannot be taken for an AWS secret key.
                password: "stale".into(),
                ..ServerConfig::default()
            },
            srv: true,
            options: AWS_IAM_OPTIONS.into(),
            aws_profile: "company-sso/DeveloperAccess".into(),
            aws_region: "eu-west-3".into(),
            ..MongoConfig::default()
        };
        assert_eq!(
            connection_string(&config).unwrap(),
            format!("mongodb+srv://cluster.example.net/?{AWS_IAM_OPTIONS}")
        );
        let parsed = ConnectionString::parse(connection_string(&config).unwrap()).unwrap();
        let credential = parsed.credential.unwrap();
        assert_eq!(credential.source.as_deref(), Some("$external"));

        // A pasted URL may name the mechanism and no source.
        let bare = MongoConfig {
            options: "authMechanism=MONGODB-AWS".into(),
            ..config.clone()
        };
        assert_eq!(
            connection_string(&bare).unwrap(),
            "mongodb+srv://cluster.example.net/?authMechanism=MONGODB-AWS&authSource=%24external"
        );
        assert_eq!((credential.username, credential.password), (None, None));
    }

    #[tokio::test]
    async fn the_driver_signs_with_the_connections_own_aws_profile() {
        let mut credential = Credential::default();
        let provider = Arc::new(aws::Provider::for_test("ada").await);
        signed_by(&mut credential, &provider).await.unwrap();
        let signs = credential.aws_credential_provider.unwrap();
        let resolved = signs.provide_credentials().await.unwrap();
        assert_eq!(resolved.access_key_id(), "AKIAADA");

        let mut credential = Credential::default();
        let nobody = Arc::new(aws::Provider::for_test("nobody").await);
        assert!(signed_by(&mut credential, &nobody).await.is_err());
        assert!(credential.aws_credential_provider.is_none());
    }

    #[test]
    fn the_connection_string_escapes_the_fields_the_driver_reads_back() {
        let config = MongoConfig {
            server: ServerConfig {
                host: "db.example.test".into(),
                port: Some(27018),
                database: "café".into(),
                user: "someone@example.com".into(),
                password: "p@ss:w/rd%41?#".into(),
                ..ServerConfig::default()
            },
            srv: false,
            options: "?authSource=admin&replicaSet=rs0".into(),
            ..MongoConfig::default()
        };
        let written = connection_string(&config).unwrap();
        let read = ConnectionString::parse(&written).unwrap();
        let credential = read.credential.unwrap();
        assert_eq!(credential.username.as_deref(), Some("someone@example.com"));
        assert_eq!(credential.password.as_deref(), Some("p@ss:w/rd%41?#"));
        assert_eq!(credential.source.as_deref(), Some("admin"));
        assert_eq!(read.default_database.as_deref(), Some("café"));
        assert_eq!(read.replica_set.as_deref(), Some("rs0"));
        assert_eq!(
            read.host_info,
            HostInfo::HostIdentifiers(vec![ServerAddress::Tcp {
                host: "db.example.test".into(),
                port: Some(27018),
            }])
        );
    }

    #[test]
    fn the_connection_string_sends_no_credentials_it_was_not_given() {
        assert_eq!(
            connection_string(&mongo("h", None)).unwrap(),
            "mongodb://h/?"
        );
        let mut config = mongo("::1", Some(27017));
        config.server.user = "u".into();
        assert_eq!(
            connection_string(&config).unwrap(),
            "mongodb://u@[::1]:27017/?"
        );
        assert_eq!(
            connection_string(&mongo("localhost:27017", None)).unwrap(),
            "mongodb://localhost:27017/?"
        );
        assert_eq!(
            connection_string(&mongo("h1:1,h2:2", None)).unwrap(),
            "mongodb://h1:1,h2:2/?"
        );
        assert_eq!(
            connection_string(&MongoConfig {
                srv: true,
                ..mongo("cluster0.example.net", None)
            })
            .unwrap(),
            "mongodb+srv://cluster0.example.net/?"
        );
        for config in [
            mongo("h1:1,h2:2", Some(27017)),
            MongoConfig {
                srv: true,
                ..mongo("cluster0.example.net", Some(27017))
            },
            // Anything that would end the host part early names other things.
            mongo("evil@h", None),
            mongo("h/other", None),
            mongo("h?tls=false", None),
            mongo("", None),
        ] {
            assert!(
                connection_string(&config).is_err(),
                "{}",
                config.server.host
            );
        }
    }

    #[test]
    fn options_the_profile_decides_are_refused_by_name() {
        for options in [
            "tls=true",
            "authSource=admin&SSL=false",
            "tlsCAFile=/ca.pem",
        ] {
            assert!(owned_option(options, None).is_some(), "{options}");
        }
        let proxy = Some("a proxy");
        let error = owned_option("directConnection=false", proxy).unwrap();
        assert!(error.contains("directConnection=false"), "{error}");
        assert!(error.contains("through a proxy"), "{error}");
        assert_eq!(owned_option("directConnection=false", None), None);
        assert_eq!(owned_option("directConnection=true", proxy), None);
        assert_eq!(owned_option("authSource=admin&replicaSet=rs0", proxy), None);
        assert_eq!(owned_option("", proxy), None);
    }

    #[test]
    fn switching_database_keeps_the_login_where_it_was() {
        let mut config = url("mongodb://u:p@h/r%26d?replicaSet=rs0");
        config.set_database("dbdelve_archive".into());
        assert_eq!(config.server.database, "dbdelve_archive");
        // The user's own options are never written to.
        assert_eq!(config.options, "replicaSet=rs0");
        assert_eq!(
            connection_string(&config).unwrap(),
            "mongodb://u:p@h/r%26d?replicaSet=rs0"
        );
        // The second switch keeps the first login.
        config.set_database("other".into());
        assert_eq!(config.login_database.as_deref(), Some("r&d"));

        let mut blank = url("mongodb://u:p@h");
        blank.set_database("app".into());
        assert_eq!(connection_string(&blank).unwrap(), "mongodb://u:p@h/?");
    }

    #[test]
    fn every_rung_gets_the_checks_it_asked_for() {
        let tls_for = |sslmode| {
            tls(&ServerConfig {
                sslmode,
                root_certificate: Some("/etc/ssl/ca.pem".into()),
                ..ServerConfig::default()
            })
        };
        assert_eq!(tls_for(SslMode::Disable), Tls::Disabled);
        for mode in [SslMode::Prefer, SslMode::Require] {
            let Tls::Enabled(options) = tls_for(mode) else {
                panic!("{mode:?} must encrypt");
            };
            assert_eq!(options.allow_invalid_certificates, Some(true), "{mode:?}");
        }
        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let Tls::Enabled(options) = tls_for(mode) else {
                panic!("{mode:?} must encrypt");
            };
            assert_eq!(options.allow_invalid_certificates, None, "{mode:?}");
            assert_eq!(
                options.ca_file_path,
                Some(std::path::PathBuf::from("/etc/ssl/ca.pem")),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn only_a_handshake_the_server_closed_is_retried_in_plaintext() {
        let io = |kind| Error::from(std::io::Error::from(kind));
        assert!(tls_not_offered(&io(std::io::ErrorKind::UnexpectedEof)));
        let closed = io(std::io::ErrorKind::UnexpectedEof);
        let prefer = ServerConfig::default();
        assert_eq!(prefer.sslmode, SslMode::Prefer);
        assert!(retries_in_plaintext(&prefer, false, &closed));
        assert!(!retries_in_plaintext(&prefer, true, &closed));
        assert!(tls_not_offered(&io(std::io::ErrorKind::ConnectionReset)));
        // Refused or unanswered fails the same way in plaintext.
        assert!(!tls_not_offered(&io(std::io::ErrorKind::ConnectionRefused)));
        assert!(!tls_not_offered(&io(std::io::ErrorKind::TimedOut)));
    }

    #[test]
    fn a_statement_failing_on_the_socket_does_not_say_where_it_was_going() {
        let reset = std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset by 10.0.0.5:27017 (replica-2.internal)",
        );
        let said = statement_error(&Error::from(reset).kind);
        assert!(
            said.message
                .ends_with(": The connection to the server failed: connection reset."),
            "{}",
            said.message
        );
        // A broken socket leaves the outcome unknown.
        assert!(said.lost_reply());
        // What a server answered is its own to say, and is its answer.
        let custom = Error::custom("a message the server wrote").kind;
        assert!(!statement_error(&custom).message.is_empty());
        assert!(!statement_error(&custom).lost_reply());
    }

    #[test]
    fn a_refused_connect_names_the_profiles_endpoint() {
        let error = Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert_eq!(
            connect_error(&error, &mongo("db.example.test", Some(27017)), true).message,
            "Connection refused: nothing is listening on db.example.test:27017"
        );
    }

    fn tunnelled(config: MongoConfig, sslmode: SslMode) -> MongoConfig {
        MongoConfig {
            server: ServerConfig {
                sslmode,
                // Nothing that resolves: starting ssh at all would fail
                // differently.
                ssm: None,
                ssh: Some(SshTunnel {
                    host: "dbdelve-nowhere.invalid".into(),
                    ..SshTunnel::default()
                }),
                ..config.server
            },
            ..config
        }
    }

    #[test]
    fn a_proxy_meets_the_tunnels_refusals_and_names_itself() {
        let proxied = |config: MongoConfig, sslmode| MongoConfig {
            server: ServerConfig {
                sslmode,
                proxy: Some(crate::db::proxy::Proxy {
                    host: "127.0.0.1".into(),
                    port: 1,
                    ..Default::default()
                }),
                ..config.server
            },
            ..config
        };
        let Err(error) = Connection::open(&proxied(mongo("h1:1,h2:2", None), SslMode::Disable))
        else {
            panic!("a seed list connected through a proxy");
        };
        assert!(
            error.message.contains("seed list") && error.message.contains("through a proxy"),
            "{}",
            error.message
        );
        let Err(error) =
            Connection::open(&proxied(mongo("db.example.test", None), SslMode::VerifyCa))
        else {
            panic!("verify-ca through a proxy connected");
        };
        assert!(
            error
                .message
                .starts_with("sslmode=verify-ca cannot be honoured through a proxy on MongoDB"),
            "{}",
            error.message
        );
    }

    #[test]
    fn what_one_forwarded_port_cannot_reach_is_refused_before_ssh_starts() {
        for config in [
            tunnelled(mongo("h1:1,h2:2", None), SslMode::Disable),
            tunnelled(
                MongoConfig {
                    srv: true,
                    ..mongo("cluster0.example.net", None)
                },
                SslMode::Disable,
            ),
        ] {
            let Err(error) = Connection::open(&config) else {
                panic!("{} connected through a tunnel", config.server.host);
            };
            assert!(error.message.contains("seed list"), "{}", error.message);
        }
        for mode in [SslMode::VerifyCa, SslMode::VerifyFull] {
            let Err(error) = Connection::open(&tunnelled(mongo("db.example.test", None), mode))
            else {
                panic!("{mode:?} through a tunnel connected");
            };
            assert!(
                error.message.starts_with(&format!(
                    "sslmode={} cannot be honoured through an SSH tunnel on MongoDB",
                    mode.as_str()
                )),
                "{}",
                error.message
            );
        }
        let mut owned = tunnelled(mongo("db.example.test", None), SslMode::Disable);
        owned.options = "directConnection=false".into();
        let Err(error) = Connection::open(&owned) else {
            panic!("an indirect connection through a tunnel connected");
        };
        assert!(
            error.message.contains("directConnection"),
            "{}",
            error.message
        );
        assert_eq!(
            unreachable_through_a_tunnel(&mongo("h1:1,h2:2", None)).map(|error| error.message),
            None
        );

        let mut k8s = mongo("localhost", None);
        k8s.server.kubernetes = Some(crate::db::k8s::test_tunnel());
        let Err(error) = Connection::open(&k8s) else {
            panic!("kubernetes on MongoDB connected");
        };
        assert!(error.message.contains("Kubernetes"), "{}", error.message);

        let mut cloud_sql = mongo("localhost", None);
        cloud_sql.server.cloud_sql = Some(crate::db::cloudsql::test_tunnel());
        let Err(error) = Connection::open(&cloud_sql) else {
            panic!("cloud sql on MongoDB connected");
        };
        assert!(error.message.contains("Cloud SQL"), "{}", error.message);
    }

    #[test]
    fn the_servers_own_collections_are_not_relations() {
        let listed = |name: &str, kind: &str| relation(&doc! { "name": name, "type": kind });
        assert_eq!(listed("system.views", "collection"), None);
        assert_eq!(listed("system.buckets.sensor_readings", "collection"), None);
        assert_eq!(
            listed("account_overview", "view").map(|relation| relation.kind),
            Some(RelationKind::View)
        );
        for kind in ["collection", "timeseries"] {
            assert_eq!(
                listed("sensor_readings", kind).map(|relation| relation.kind),
                Some(RelationKind::Table),
                "{kind}"
            );
        }
    }

    #[test]
    fn statistics_sum_across_shards_and_a_missing_count_is_unknown() {
        let report = |stats: Document| doc! { "storageStats": stats };
        assert_eq!(
            statistics(&[
                report(doc! { "totalSize": 8192_i32, "count": 3_i64 }),
                report(doc! { "totalSize": 4096.0, "count": 2_i32 }),
            ]),
            Statistics {
                size: Some(12288),
                rows: Some(5),
            }
        );
        // What a time-series collection reports: bytes, and no count.
        assert_eq!(
            statistics(&[report(doc! { "totalSize": 40960_i32 })]),
            Statistics {
                size: Some(40960),
                rows: None,
            }
        );
        assert_eq!(statistics(&[]), Statistics::default());
    }

    #[test]
    fn a_sample_names_each_field_once_with_every_type_it_held() {
        let id = mongodb::bson::oid::ObjectId::new();
        let columns = sampled_columns(&[
            doc! { "name": "Ada", "_id": id, "email": "ada@example.test", "seats": 3_i32 },
            doc! { "_id": id, "name": "Edsger", "email": null, "seats": 4_i64 },
            doc! { "_id": id, "name": "Bruce", "seats": 5.5, "tags": [] },
        ]);
        let shape = columns
            .iter()
            .map(|column| {
                (
                    column.name.as_str(),
                    column.data_type.as_str(),
                    column.nullable,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            shape,
            [
                ("_id", "objectId", false),
                ("name", "string", false),
                ("email", "string | null", true),
                ("seats", "int | long | double", false),
                // Missing from two of three is as empty a cell as null.
                ("tags", "array", true),
            ]
        );
        assert!(sampled_columns(&[]).is_empty());
    }

    #[test]
    fn an_index_reads_as_its_kind_key_and_partial_filter() {
        let primary = index(&doc! { "v": 2, "key": { "_id": 1 }, "name": "_id_" });
        assert_eq!(primary.kind, IndexKind::Primary);
        assert_eq!(primary.columns, ["_id"]);
        let unique = index(&doc! {
            "key": { "email": 1, "created": -1, "at": "2dsphere" },
            "name": "e",
            "unique": true,
            "partialFilterExpression": { "active": true },
        });
        assert_eq!(unique.kind, IndexKind::Unique);
        assert_eq!(unique.columns, ["email", "created -1", "at 2dsphere"]);
        assert_eq!(unique.predicate.as_deref(), Some(r#"{"active":true}"#));
        let plain = index(&doc! { "key": { "a": 1.0 }, "name": "a_1" });
        assert_eq!((plain.kind, plain.predicate), (IndexKind::Plain, None));
        assert_eq!(plain.columns, ["a"]);
        let text = index(&doc! {
            "key": { "tenant": 1, "_fts": "text", "_ftsx": 1 },
            "name": "tenant_1_title_text_body_text",
            "weights": { "body": 1, "title": 10 },
        });
        assert_eq!(text.columns, ["tenant", "body text", "title text"]);
    }

    #[test]
    fn an_index_reads_as_its_key_and_what_changes_it() {
        assert_eq!(
            index_definition(&doc! { "v": 2, "key": { "_id": 1 }, "name": "_id_" }),
            r#"{"_id":1}"#
        );
        assert_eq!(
            index_definition(&doc! {
                "key": { "external_id": 1, "at": -1 },
                "name": "external_id_1_at_-1",
                "unique": true,
                "sparse": true,
            }),
            r#"{"external_id":1,"at":-1} unique sparse"#
        );
        assert_eq!(
            index_definition(&doc! {
                "key": { "seen": 1 },
                "expireAfterSeconds": 3600_i32,
                "partialFilterExpression": { "active": true },
                "collation": { "locale": "fr" },
            }),
            r#"{"seen":1} TTL 3600s partial {"active":true} collation {"locale":"fr"}"#
        );
    }

    /// What `text`, one statement, reads as: its first argument as BSON.
    fn literal(text: &str) -> Bson {
        let statement = mql::parse(&format!("db.c.insertOne({text})"))
            .unwrap()
            .remove(0);
        let Target::Collection { call, .. } = statement.target else {
            unreachable!()
        };
        bson(&call.args[0].value).unwrap()
    }

    #[test]
    fn displayed_regex_patterns_read_back_without_an_extra_escape() {
        for (pattern, literal) in [
            (r"^a\d+$", Some(r"/^a\d+$/i")),
            ("[a-z]+", Some("/[a-z]+/i")),
            (r"a\/b", Some(r"/a\/b/i")),
            ("", None),
            ("a/b", None),
            ("a\nb", None),
            ("a\\", None),
            ("*comment*", None),
        ] {
            let regex = Bson::RegularExpression(Regex {
                pattern: pattern.into(),
                options: "i".into(),
            });
            let shown = cell(&regex).unwrap();
            match literal {
                Some(literal) => assert_eq!(shown, literal),
                None => assert_eq!(shown, typed_json(&regex).to_string()),
            }
            let value = mql::coerce(&shown, Some("regex")).unwrap();
            assert_eq!(bson(&value).unwrap(), regex);
        }
    }

    #[test]
    fn json_cells_keep_ambiguous_restored_values_as_text() {
        for (text, tag, expected) in [
            ("[1]", "array", serde_json::json!([1])),
            (r#"{"x":1}"#, "object", serde_json::json!({"x": 1})),
        ] {
            for ambiguous in [Some("mixed"), Some("unknown"), None] {
                let value = Engine::MongoDb.json_cell(text, ambiguous);
                assert_eq!(serde_json::to_value(value).unwrap(), text);
            }
            let value = Engine::MongoDb.json_cell(text, Some(tag));
            assert_eq!(serde_json::to_value(value).unwrap(), expected);
        }
    }

    #[test]
    fn json_cells_keep_nested_bson_double_bits() {
        let x = 96002.76856767405_f64;
        let value = Bson::Document(doc! {
            "nested": [{ "x": x, "long": 5_i64, "infinity": f64::INFINITY }],
        });
        let shown = cell(&value).unwrap();
        let json = serde_json::to_string_pretty(
            &Engine::MongoDb.json_cell(&shown, Some(type_alias(&value))),
        )
        .unwrap();
        let read = literal(&json);
        let nested = read.as_document().unwrap().get_array("nested").unwrap()[0]
            .as_document()
            .unwrap();
        assert_eq!(nested.get_f64("x").unwrap().to_bits(), x.to_bits());
        assert_eq!(nested.get_i64("long").unwrap(), 5);
        assert_eq!(nested.get_f64("infinity").unwrap(), f64::INFINITY);
        assert!(json.contains("\n  \"nested\": [\n    {\n"));
    }

    #[test]
    fn json_cells_keep_nested_bson_values_in_javascript_scope() {
        let value = Bson::Array(vec![Bson::Document(doc! {
            "inner": mongodb::bson::JavaScriptCodeWithScope {
                code: "return x".into(),
                scope: doc! { "small": 7_i64, "inf": f64::INFINITY, "x": 96002.76856767405_f64 },
            },
        })]);
        let shown = cell(&value).unwrap();
        let json = serde_json::to_string_pretty(
            &Engine::MongoDb.json_cell(&shown, Some(type_alias(&value))),
        )
        .unwrap();
        let read =
            Bson::try_from(serde_json::from_str::<serde_json::Value>(&json).unwrap()).unwrap();
        assert_eq!(read, value);
        assert!(reads_back(&value));

        let ambiguous = Bson::JavaScriptCodeWithScope(mongodb::bson::JavaScriptCodeWithScope {
            code: "return x".into(),
            scope: doc! { "x": { "$numberLong": "7" } },
        });
        assert!(!reads_back(&ambiguous));
    }

    #[test]
    fn a_cell_shows_its_value_as_the_shell_spells_it() {
        let oid = "65a4f1c0ffffffffffffffff";
        for (text, shown, alias) in [
            ("'text'", "text", "string"),
            ("42", "42", "int"),
            (
                "NumberLong('9223372036854775807')",
                "9223372036854775807",
                "long",
            ),
            ("42.5", "42.5", "double"),
            ("Double(2)", "2", "double"),
            ("NumberDecimal('42.50')", "42.50", "decimal"),
            ("true", "true", "bool"),
            (
                "ISODate('2024-01-15T09:30:00Z')",
                "2024-01-15T09:30:00.000Z",
                "date",
            ),
            (
                "ISODate('1815-12-10T00:00:00.5Z')",
                "1815-12-10T00:00:00.500Z",
                "date",
            ),
            (&format!("ObjectId('{oid}')"), oid, "objectId"),
            (
                "UUID('018f1f6e-7c2a-7000-8000-0000000000ff')",
                "018f1f6e-7c2a-7000-8000-0000000000ff",
                "binData",
            ),
            ("BinData(0, 'AP8=')", "BinData(0, 'AP8=')", "binData"),
            (
                "Timestamp({ t: 1705311000, i: 1 })",
                "Timestamp({ t: 1705311000, i: 1 })",
                "timestamp",
            ),
            ("/^a\\/b.*$/mi", "/^a\\/b.*$/im", "regex"),
            (
                "Code('function () {\\n  return \\'x\\';\\n}')",
                "Code('function () {\\n  return \\'x\\';\\n}')",
                "javascript",
            ),
            ("MinKey()", "MinKey()", "minKey"),
            ("MaxKey()", "MaxKey()", "maxKey"),
            (
                "{ b: ISODate('2024-01-15T09:30:00Z'), a: [1, null, 'x'] }",
                r#"{"b":{"$date":"2024-01-15T09:30:00Z"},"a":[1,null,"x"]}"#,
                "object",
            ),
            (
                "{ n: NumberLong(5), d: [Double(2), 2.5, -0.0], i: 3 }",
                r#"{"n":{"$numberLong":"5"},"d":[{"$numberDouble":"2.0"},2.5,{"$numberDouble":"-0.0"}],"i":3}"#,
                "object",
            ),
        ] {
            let value = literal(text);
            assert_eq!(cell(&value).as_deref(), Some(shown), "{text}");
            assert_eq!(type_alias(&value), alias, "{text}");
            // A scalar shown bare reads back through its cell's type, which says
            // which of them its text is; the rest spell their own.
            let typed = [
                "string", "int", "long", "double", "decimal", "bool", "date", "objectId",
            ];
            let read = match typed.contains(&alias)
                || (alias == "binData" && !shown.starts_with("BinData("))
            {
                true => bson(&mql::coerce(shown, Some(alias)).unwrap()).unwrap(),
                false => literal(shown),
            };
            assert_eq!(read, value, "{shown} reads back as {text}");
        }
        assert_eq!(cell(&Bson::Null), None);
        assert_eq!(double(f64::INFINITY), "Infinity");
        assert_eq!(double(1e300), "1e300");
        assert_eq!(double(0.000001), "0.000001");
    }

    #[test]
    fn distinct_keeps_only_rows_within_the_limit_and_counts_the_whole_reply() {
        for (limit, kept, capped_from) in [
            (None, 3, None),
            (Some(4), 3, None),
            (Some(3), 3, None),
            (Some(2), 2, Some(3)),
            (Some(0), 0, Some(3)),
        ] {
            let result = distinct_rows(doc! { "values": ["b", "a", "c"] }, "plan", limit).unwrap();
            assert_eq!(result.rows.len(), kept);
            assert_eq!(result.rows_affected, Some(3));
            assert_eq!(result.capped_from, capped_from);
            assert_eq!(result.stopped, None);
            assert_eq!(result.empty_document_rows, kept == 0);
            for (row, plan) in ["b", "a", "c"].into_iter().take(kept).enumerate() {
                assert_eq!(field(&result, row, "plan"), (Some(plan), "string"));
            }
        }
    }

    #[test]
    fn distinct_with_no_values_is_an_empty_document_result() {
        let result =
            distinct_rows(doc! { "values": Bson::Array(Vec::new()) }, "plan", Some(1)).unwrap();
        assert!(result.rows.is_empty());
        assert_eq!(result.rows_affected, Some(0));
        assert_eq!(result.capped_from, None);
        assert!(result.empty_document_rows);
        assert!(result.has_grid());
    }

    #[test]
    fn documents_become_rows_over_the_union_of_their_fields() {
        let result = documents(vec![
            doc! { "name": "Ada", "_id": 1, "email": "ada@example.test" },
            doc! { "_id": 2, "email": null, "seats": 3 },
            doc! { "_id": "three", "seats": 4.5 },
        ])
        .unwrap();
        let columns = result
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.data_type.as_deref().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            columns,
            [
                ("_id", "mixed"),
                ("name", "string"),
                // A null agrees with any type; it is not one of its own.
                ("email", "string"),
                ("seats", "mixed"),
            ]
        );
        assert_eq!(
            result.rows[1],
            vec![Some("2".into()), None, None, Some("3".into())]
        );
        // The two empty cells are not the same emptiness.
        assert_eq!(result.cell_types[1], ["int", MISSING, "null", "int"]);
        assert_eq!(result.rows_affected, Some(3));
        assert_eq!(
            documents(vec![doc! { "a": null }]).unwrap().columns[0]
                .data_type
                .as_deref(),
            Some("null")
        );
    }

    #[test]
    fn a_cursors_raw_documents_become_the_rows_their_decoded_ones_do() {
        let sparse = vec![
            doc! { "name": "Ada", "email": null },
            doc! { "seats": 3, "name": "Grace" },
            doc! { "late": { "$numberLong": "7" }, "_id": 3 },
        ];
        let raw = sparse
            .iter()
            .map(|document| RawDocumentBuf::from_document(document).unwrap())
            .collect();
        let result = raw_documents(raw).unwrap();
        let names = result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["_id", "name", "email", "seats", "late"]);
        assert_eq!(
            result.cell_types[0],
            [MISSING, "string", "null", MISSING, MISSING]
        );
        assert!(result.read_only_reason.is_some());
        assert_eq!(result, documents(sparse).unwrap());
    }

    #[test]
    fn an_update_and_a_replacement_are_never_taken_for_each_other() {
        let update = literal("{ $set: { a: 1 } }");
        let replacement = literal("{ a: 1 }");
        let pipeline = Bson::Array(vec![literal("{ $set: { a: 1 } }")]);
        for method in [
            Method::UpdateOne,
            Method::UpdateMany,
            Method::FindOneAndUpdate,
        ] {
            assert!(operators(method, &update).is_ok());
            assert!(operators(method, &pipeline).is_ok());
            assert!(operators(method, &replacement).is_err(), "{method:?}");
            assert!(operators(method, &literal("{}")).is_err(), "{method:?}");
            assert!(operators(method, &literal("{ $set: { a: 1 }, b: 2 }")).is_err());
        }
        for method in [Method::ReplaceOne, Method::FindOneAndReplace] {
            assert!(operators(method, &replacement).is_ok());
            assert!(operators(method, &update).is_err(), "{method:?}");
        }
    }

    #[test]
    fn an_index_nobody_named_is_named_as_the_shell_names_it() {
        assert_eq!(index_name(&doc! { "a": 1, "b": -1 }), "a_1_b_-1");
        assert_eq!(index_name(&doc! { "point": "2dsphere" }), "point_2dsphere");
        let (id, document) = with_id(doc! { "a": 1 });
        assert_eq!(document.keys().next().map(String::as_str), Some("_id"));
        assert_eq!(document.get("_id"), Some(&id));
        assert_eq!(with_id(doc! { "a": 1, "_id": 7 }).0, Bson::Int32(7));
    }

    /// A verified apply keeps a draft whose write the server refused, to be
    /// applied again once corrected, and takes one nothing answered as
    /// unknown: only the reply tells the two apart.
    #[test]
    fn a_failed_write_is_told_by_what_answered_it() {
        let refused = write_reply(doc! {
            "n": 0,
            "writeErrors": [{ "index": 0, "code": 11000, "errmsg": "E11000 duplicate key" }],
        })
        .expect_err("a write error fails the write");
        assert_eq!(refused.0, Some(Answered::Refused));
        assert_eq!(refused.1.message, "E11000 duplicate key");
        let validator = write_reply(doc! {
            "n": 0,
            "writeErrors": [{ "index": 0, "code": 121, "errmsg": "Document failed validation" }],
        })
        .expect_err("a validator's refusal fails the write");
        assert_eq!(validator.0, Some(Answered::Refused));
        // Stopped part way by a Cancel's killOp: the reply cannot say.
        let interrupted = write_reply(doc! {
            "n": 0,
            "writeErrors": [{ "index": 0, "code": 11601, "errmsg": "operation was interrupted" }],
        })
        .expect_err("an interrupted write fails");
        assert_eq!(interrupted.0, None);
        let concern = write_reply(doc! {
            "n": 1,
            "writeConcernError": { "code": 64, "errmsg": "waiting for replication timed out" },
        })
        .expect_err("a write concern error fails the statement");
        assert_eq!(concern.0, Some(Answered::Applied));
        assert!(write_reply(doc! { "n": 1 }).is_ok());

        let command = |code: i32| {
            let failed: mongodb::error::CommandError = mongodb::bson::from_document(
                doc! { "code": code, "codeName": "X", "errmsg": "no" },
            )
            .expect("a command error deserializes");
            Error::from(ErrorKind::Command(failed))
        };
        assert_eq!(
            refusal(&command(13)),
            Some(Answered::Refused),
            "unauthorized"
        );
        assert_eq!(refusal(&command(50)), None, "out of time part way");
        assert_eq!(refusal(&command(11601)), None, "interrupted");
        assert_eq!(
            refusal(&Error::from(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset
            ))),
            None,
            "the socket answered nothing"
        );
    }

    /// `fields` as the one document a re-read of `_id` returns: each field's
    /// text and `$type` tag, in the order the server sent them.
    fn one_document(fields: &[(&str, Option<&str>, &'static str)]) -> QueryResult {
        QueryResult {
            columns: fields
                .iter()
                .map(|(name, _, _)| Column {
                    name: (*name).into(),
                    data_type: None,
                })
                .collect(),
            rows: vec![Row::new(fields.iter().map(|(_, text, _)| *text)).unwrap()],
            cell_types: vec![fields.iter().map(|(_, _, tag)| *tag).collect()],
            ..QueryResult::default()
        }
    }

    /// The document as it was fetched: one cell per field, each typed.
    fn fetched_document(fields: &[(&str, Option<&str>, &str)]) -> Vec<FetchedCell> {
        fields
            .iter()
            .map(|(name, text, tag)| FetchedCell {
                column: (*name).into(),
                text: text.map(str::to_owned),
                cell_type: Some((*tag).into()),
                column_type: None,
            })
            .collect()
    }

    /// A nested long and a literal document of one `$numberLong` field show
    /// one text: a re-read holding either is not taken for a fetch of the
    /// other, and a fetch holding the literal one is not editable.
    #[test]
    fn a_nested_long_and_a_literal_dollar_document_of_one_text_are_told_apart() {
        let long = documents(vec![doc! { "_id": 1, "n": { "a": Bson::Int64(7) } }]).unwrap();
        let literal = documents(vec![
            doc! { "_id": 1, "n": { "a": { "$numberLong": "7" } } },
        ])
        .unwrap();
        assert_eq!(
            long.rows, literal.rows,
            "the text alone cannot tell them apart"
        );
        assert_eq!(long.cell_types, literal.cell_types);
        assert_eq!(long.read_only_reason, None);
        assert_eq!(literal.read_only_reason.as_deref(), Some(AMBIGUOUS));
        assert!(Engine::MongoDb.json_copy_warning(&long).is_none());
        assert!(Engine::MongoDb.json_copy_warning(&literal).is_some());

        let fetched: Vec<FetchedCell> = long
            .columns
            .iter()
            .enumerate()
            .map(|(at, column)| FetchedCell {
                column: column.name.clone(),
                text: long.rows[0].get(at).map(str::to_owned),
                cell_type: Some(long.cell_types[0][at].into()),
                column_type: None,
            })
            .collect();
        assert_eq!(document_drift(&fetched, &long), None);
        assert_eq!(document_drift(&fetched, &literal), Some(Drift::Changed));
    }

    #[test]
    fn every_typed_value_a_document_holds_reads_back_from_its_text() {
        let typed = doc! {
            "long": Bson::Int64(7),
            "int": 7,
            "whole": 2.0,
            "half": 2.5,
            "date": DateTime::from_millis(0),
            "id": ObjectId::from_bytes([1; 12]),
            "list": [1, Bson::Int64(2), { "x": "y" }],
        };
        assert!(reads_back(&Bson::Document(typed)));
        assert!(!reads_back(&Bson::Document(doc! { "$date": "1970" })));
    }

    #[test]
    fn a_mongo_document_matches_by_field_name_and_a_missing_field_differs_from_a_null() {
        let drift = |before: &[(&str, Option<&str>, &str)],
                     now: &[(&str, Option<&str>, &'static str)]| {
            document_drift(&fetched_document(before), &one_document(now))
        };
        let id = ("_id", Some("1"), "int");

        // Name decides, not position: the server may send fields in any order.
        assert_eq!(
            drift(
                &[id, ("name", Some("Ada"), "string"), ("n", Some("5"), "int")],
                &[("n", Some("5"), "int"), ("name", Some("Ada"), "string"), id]
            ),
            None
        );
        // A document of its `_id` alone matches its own re-read.
        assert_eq!(drift(&[id], &[id]), None);
        // A field the document lacks is not a null, either way round.
        let missing = ("email", None, MISSING);
        let null = ("email", None, "null");
        assert_eq!(drift(&[id, missing], &[id]), None);
        assert_eq!(drift(&[id, missing], &[id, null]), Some(Drift::Changed));
        assert_eq!(
            drift(&[id, missing], &[id, ("email", Some("a@b.c"), "string")]),
            Some(Drift::Changed)
        );
        assert_eq!(drift(&[id, null], &[id]), Some(Drift::Changed));
        assert_eq!(drift(&[id, null], &[id, null]), None);
        // `1` and `1.0` both render `1`; the tag tells them apart.
        assert_eq!(
            drift(
                &[id, ("n", Some("1"), "int")],
                &[id, ("n", Some("1"), "double")]
            ),
            Some(Drift::Changed)
        );
        assert_eq!(
            drift(
                &[id, ("n", Some("1"), "int")],
                &[id, ("n", Some("1"), "int")]
            ),
            None
        );
        // A value that changed, and a field that arrived, are both drift: the
        // whole document is compared.
        assert_eq!(
            drift(
                &[id, ("n", Some("1"), "int")],
                &[id, ("n", Some("2"), "int")]
            ),
            Some(Drift::Changed)
        );
        assert_eq!(
            drift(&[id], &[id, ("added", Some("x"), "string")]),
            Some(Drift::Changed)
        );
        // A field that went is drift too.
        assert_eq!(
            drift(&[id, ("n", Some("1"), "int")], &[id]),
            Some(Drift::Changed)
        );
        // Names and text are compared byte for byte, with no normalisation.
        let (precomposed, decomposed) = ("caf\u{e9}", "cafe\u{301}");
        assert_eq!(
            drift(
                &[id, ("name", Some(precomposed), "string")],
                &[id, ("name", Some(decomposed), "string")]
            ),
            Some(Drift::Changed)
        );
        assert_eq!(
            drift(
                &[id, (precomposed, Some("x"), "string")],
                &[id, (decomposed, Some("x"), "string")]
            ),
            Some(Drift::Changed)
        );
        assert_eq!(
            drift(
                &[id, (precomposed, Some(precomposed), "string")],
                &[id, (precomposed, Some(precomposed), "string")]
            ),
            None
        );

        // No document is gone, and more than one is not the one that was read.
        let nothing = QueryResult {
            columns: vec![],
            ..QueryResult::default()
        };
        assert_eq!(
            document_drift(&fetched_document(&[id]), &nothing),
            Some(Drift::Gone)
        );
        let mut two = one_document(&[id]);
        two.rows.push(two.rows[0].clone());
        assert_eq!(
            document_drift(&fetched_document(&[id]), &two),
            Some(Drift::Ambiguous(2))
        );
    }

    /// The workspace builds a collection's draft with `sql::draft_batch`, cuts
    /// it with `sql::generated_writes` and pairs each write with
    /// `sql::row_reread`: the apply must accept the steps those make, which the
    /// hand-cut steps of the live test above never exercise.
    #[test]
    fn a_draft_cut_by_the_sql_entry_points_is_accepted_step_by_step() {
        use crate::result_grid::{NewValue, PendingRow};
        use crate::sql::{self, DraftDelete, DraftInsert};

        let types = vec![
            ("_id".to_owned(), "objectId".to_owned()),
            ("name".to_owned(), "string".to_owned()),
        ];
        let id = |n: u8| format!("ObjectId('65a4f1c0ffffffffffffff{n:02x}')");
        let deletes = [DraftDelete {
            schema: String::new(),
            table: "accounts".into(),
            keys: vec![("_id".into(), id(1))],
            null_keys: Vec::new(),
            types: types.clone(),
        }];
        let updates = [PendingRow {
            table: "accounts".into(),
            keys: vec![("_id".into(), id(2))],
            sets: vec![("name".into(), NewValue::Value("bee".into()))],
            types: types.clone(),
            ..PendingRow::default()
        }];
        let inserts = [DraftInsert {
            schema: String::new(),
            table: "accounts".into(),
            columns: vec![("name".into(), Some("c".into()))],
            types,
        }];
        let draft = sql::draft_batch(Engine::MongoDb, &deletes, &updates, &inserts)
            .expect("the draft is written");
        let statements =
            sql::generated_writes(Engine::MongoDb, &draft).expect("the draft is cut into steps");
        let kinds = [StepKind::Delete, StepKind::Update, StepKind::Insert];
        assert_eq!(statements.len(), kinds.len(), "{statements:?}");
        for (sql, kind) in statements.into_iter().zip(kinds) {
            let step = VerifiedStep {
                reread: sql::row_reread(Engine::MongoDb, &sql),
                sql,
                kind,
                before: Vec::new(),
                read_back: None,
                by_key: true,
            };
            let prepared = prepared(&step);
            assert!(prepared.is_some(), "{kind:?}: {}", step.sql);
            assert_eq!(
                prepared.is_some_and(|prepared| prepared.reread.is_some()),
                kind != StepKind::Insert
            );
        }
    }

    /// A Row send's read-back is the `find` of its own `_id`: one of another
    /// document, though a read dbdelve could have written, is refused.
    #[test]
    fn a_read_back_of_another_document_is_refused() {
        use crate::{NewValue, result_grid::PendingRow, sql};

        let write = |n: u8| {
            let update = PendingRow {
                table: "accounts".into(),
                keys: vec![(
                    "_id".into(),
                    format!("ObjectId('65a4f1c0ffffffffffffff{n:02x}')"),
                )],
                sets: vec![("name".into(), NewValue::Value("bee".into()))],
                types: vec![
                    ("_id".to_owned(), "objectId".to_owned()),
                    ("name".to_owned(), "string".to_owned()),
                ],
                ..PendingRow::default()
            };
            let draft = sql::draft_batch(Engine::MongoDb, &[], &[update], &[])
                .expect("the update is written");
            sql::generated_writes(Engine::MongoDb, &draft)
                .and_then(|mut statements| statements.pop())
                .expect("one statement")
        };
        let step = |read_back: Option<String>| VerifiedStep {
            reread: sql::row_reread(Engine::MongoDb, &write(1)),
            sql: write(1),
            kind: StepKind::Update,
            before: Vec::new(),
            read_back,
            by_key: true,
        };
        let own = sql::row_reread(Engine::MongoDb, &write(1));
        let other = sql::row_reread(Engine::MongoDb, &write(2));
        assert!(own.is_some() && other.is_some() && own != other);
        assert!(prepared(&step(own)).is_some_and(|prepared| prepared.read_back.is_some()));
        assert!(prepared(&step(other)).is_none());
    }

    /// The server the `live_` tests talk to, from `dbdelve_MONGO_URL`.
    fn live_config() -> MongoConfig {
        let url = std::env::var("dbdelve_MONGO_URL").expect("dbdelve_MONGO_URL is required");
        let mut config = config_from_url(&url).expect("dbdelve_MONGO_URL should parse");
        // The compose server speaks no TLS, and these tests are the one place
        // a plaintext connection is the point.
        config.server.sslmode = SslMode::Disable;
        config
    }

    fn live() -> Connection {
        Connection::open(&live_config()).expect("connection should open")
    }

    fn ran(connection: &Connection, statement: &str) -> QueryResult {
        connection
            .query(statement, &CancelToken::default(), Fetch::default())
            .unwrap_or_else(|error| panic!("{statement}: {}", error.message))
    }

    fn count(connection: &Connection, collection: &str) -> u64 {
        let counted = ran(
            connection,
            &format!("db.getCollection('{collection}').countDocuments()"),
        );
        counted.rows[0]
            .get(0)
            .and_then(|n| n.parse().ok())
            .expect("a count")
    }

    /// The cell `row` holds under the column `name`, and its type.
    fn field<'r>(
        result: &'r QueryResult,
        row: usize,
        name: &str,
    ) -> (Option<&'r str>, &'static str) {
        let at = result
            .columns
            .iter()
            .position(|column| column.name == name)
            .unwrap_or_else(|| panic!("no column {name}: {:?}", result.columns));
        (result.rows[row].get(at), result.cell_types[row][at])
    }

    fn names(result: &QueryResult) -> Vec<&str> {
        result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect()
    }

    /// The server operations still listed under any of `comments`.
    fn still_running(connection: &Connection, comments: &[String]) -> Vec<Document> {
        let admin = connection.client().database("admin");
        connection
            .call(async {
                admin
                    .aggregate([
                        doc! { "$currentOp": {} },
                        doc! { "$match": { "command.comment": { "$in": comments } } },
                    ])
                    .await?
                    .try_collect()
                    .await
            })
            .expect("$currentOp should list")
    }

    /// Waits for the server to drop what was stopped: a killed operation ends
    /// at its next check for interruption, not at once.
    fn gone(connection: &Connection, comments: &[String]) -> bool {
        (0..40).any(|_| {
            let empty = still_running(connection, comments).is_empty();
            if !empty {
                std::thread::sleep(Duration::from_millis(50));
            }
            empty
        })
    }

    /// A statement that runs for as long as nothing stops it: a second per
    /// document of a million. Bounded on the server at a minute in case the
    /// test fails to stop it.
    const SLOW: &str = "db.events.find({ $where: 'sleep(1000) || false' }).maxTimeMS(60000)";

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_query_round_trip() {
        let connection = live();
        let accounts = ran(
            &connection,
            "db.accounts.find({ active: true }, { name: 1, plan: 1 })\n  .sort({ name: 1 })\n  .limit(3)",
        );
        assert_eq!(names(&accounts), ["_id", "name", "plan"]);
        assert_eq!(accounts.rows.len(), 3);
        assert_eq!(accounts.rows_affected, Some(3));
        assert_eq!(field(&accounts, 0, "name").0, Some("Ada Lovelace"));
        assert_eq!(accounts.columns[0].data_type.as_deref(), Some("objectId"));

        let counted = ran(&connection, "db.accounts.countDocuments({ active: true })");
        assert_eq!(field(&counted, 0, "count"), (Some("4"), "int"));
        let estimated = ran(&connection, "db.events.estimatedDocumentCount()");
        assert_eq!(field(&estimated, 0, "count").0, Some("1000000"));
        let plans = ran(&connection, "db.accounts.distinct('plan')");
        assert_eq!(names(&plans), ["plan"]);
        assert_eq!(
            plans.rows,
            [["enterprise"], ["free"], ["team"]]
                .map(|row| row.map(|plan| Some(plan.into())).to_vec())
        );
        let one = ran(
            &connection,
            "db.getCollection('accounts').findOne({ plan: 'team' }, { _id: 0, plan: 1 })",
        );
        assert_eq!(one.rows, vec![vec![Some("team".to_string())]]);
        let grouped = ran(
            &connection,
            "db.accounts.aggregate([{ $group: { _id: '$plan', n: { $sum: 1 } } }, { $sort: { _id: 1 } }])",
        );
        assert_eq!(names(&grouped), ["_id", "n"]);
        assert_eq!(field(&grouped, 0, "_id").0, Some("enterprise"));
        let archived = ran(
            &connection,
            "db.getSiblingDB('dbdelve_archive').closed_accounts.find()",
        );
        assert_eq!(archived.rows.len(), 2);
        let indexes = ran(&connection, "db.accounts.getIndexes()");
        assert_eq!(
            (0..2)
                .map(|row| field(&indexes, row, "name").0)
                .collect::<Vec<_>>(),
            [Some("_id_"), Some("external_id_1")]
        );

        let collections = ran(&connection, "show collections");
        assert_eq!(names(&collections), ["name"]);
        assert!(
            collections
                .rows
                .iter()
                .any(|row| *row == vec![Some("accounts".into())])
        );
        let databases = ran(&connection, "show dbs");
        assert_eq!(names(&databases), ["name", "sizeOnDisk"]);
        assert_eq!(field(&databases, 1, "name").0, Some("dbdelve_dev"));

        let ping = ran(&connection, "db.adminCommand({ ping: 1 })");
        assert_eq!(field(&ping, 0, "ok").0, Some("1"));
        let plan = ran(
            &connection,
            "db.accounts.find({ plan: 'free' }).explain('executionStats')",
        );
        assert!(
            names(&plan).contains(&"executionStats"),
            "{:?}",
            names(&plan)
        );

        // Two in one submission keep the last one's result.
        let last = ran(
            &connection,
            "db.accounts.countDocuments()\ndb.orders.countDocuments()",
        );
        assert_eq!(field(&last, 0, "count").0, Some("3"));

        let error = connection
            .query(
                "db.accounts.find({ a: })",
                &CancelToken::default(),
                Fetch::default(),
            )
            .expect_err("a statement that does not parse is not sent");
        assert!(error.position.is_some(), "{}", error.message);
        let error = connection
            .query(
                "db.accounts.aggregate([]).sort({ a: 1 })",
                &CancelToken::default(),
                Fetch::default(),
            )
            .expect_err("aggregate's cursor has no sort");
        assert!(
            error.message.contains("$sort") || error.message.contains("pipeline stage"),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_explain_reads_a_plan_for_each_statement_kind_in_both_modes() {
        use crate::db::ExplainMode;
        let connection = live();
        let engine = crate::db::Engine::MongoDb;
        let explain = |text: &str, mode: ExplainMode| {
            crate::sql::explainable(engine, text).unwrap();
            let sent = format!("{text}{}", engine.explain_suffix(mode));
            let result = ran(&connection, &sent);
            let columns: Vec<String> = result.columns.iter().map(|c| c.name.clone()).collect();
            crate::explain::parse(&columns, &result.rows)
        };

        for text in [
            "db.accounts.find({ plan: 'free' }).sort({ _id: 1 }).limit(2)",
            "db.accounts.aggregate([{ $match: { plan: 'free' } }, { $group: { _id: '$plan', n: { $sum: 1 } } }])",
            "db.accounts.countDocuments({ plan: 'free' })",
            "db.accounts.distinct('plan')",
        ] {
            let plan = explain(text, ExplainMode::Plan);
            assert!(!plan.nodes.is_empty(), "{text}");
            assert!(
                plan.nodes.iter().all(|node| node.actual.is_none()),
                "{text}"
            );

            let plan = explain(text, ExplainMode::Analyze);
            assert!(
                plan.nodes.iter().any(|node| node.actual.is_some()),
                "{text}"
            );
            assert!(!plan.summary.is_empty(), "{text}");
        }

        let indexed = explain("db.events.find({ _id: 5 })", ExplainMode::Analyze);
        let labels: Vec<&str> = indexed.nodes.iter().map(|n| n.label.as_str()).collect();
        assert!(
            labels.iter().any(|label| label.contains("IXSCAN")),
            "{labels:?}"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_every_seeded_bson_type_renders_as_specified() {
        let result = ran(&live(), "db.bson_types.find()");
        for (name, shown, alias) in [
            ("_id", Some("every-type"), "string"),
            ("double", Some("3.14159"), "double"),
            ("double_whole", Some("2"), "double"),
            ("int32", Some("2147483647"), "int"),
            ("int64", Some("9223372036854775807"), "long"),
            (
                "decimal128",
                Some("1234567890.123456789012345678901234"),
                "decimal",
            ),
            ("string", Some("text"), "string"),
            ("empty_string", Some(""), "string"),
            ("boolean", Some("true"), "bool"),
            ("null", None, "null"),
            ("object_id", Some("65a4f1c0ffffffffffffffff"), "objectId"),
            ("date", Some("2024-01-15T09:30:00.123Z"), "date"),
            (
                "date_before_epoch",
                Some("1815-12-10T00:00:00.000Z"),
                "date",
            ),
            (
                "timestamp",
                Some("Timestamp({ t: 1705311000, i: 1 })"),
                "timestamp",
            ),
            ("binary_generic", Some("BinData(0, 'AP8=')"), "binData"),
            (
                "binary_uuid",
                Some("018f1f6e-7c2a-7000-8000-0000000000ff"),
                "binData",
            ),
            ("regex", Some("/^dbdelve.*$/i"), "regex"),
            (
                "javascript",
                Some("Code('function () { return 1; }')"),
                "javascript",
            ),
            ("min_key", Some("MinKey()"), "minKey"),
            ("max_key", Some("MaxKey()"), "maxKey"),
            ("array", Some(r#"[1,"two",3,null,{"four":4},[5]]"#), "array"),
            ("empty_array", Some("[]"), "array"),
            ("object", Some(r#"{"nested":{"deeper":true}}"#), "object"),
            ("empty_object", Some("{}"), "object"),
        ] {
            assert_eq!(field(&result, 0, name), (shown, alias), "{name}");
            let column = result
                .columns
                .iter()
                .find(|column| column.name == name)
                .unwrap();
            // One document, so every column's type is its one cell's.
            let data_type = if alias == "null" { "null" } else { alias };
            assert_eq!(column.data_type.as_deref(), Some(data_type), "{name}");
        }
        assert!(crate::db::Engine::MongoDb.is_binary_type("binData"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_one_field_of_many_types_is_mixed_and_each_cell_says_its_own() {
        let result = ran(&live(), "db.mixed_shapes.find().sort({ _id: 1 })");
        assert_eq!(names(&result)[..2], ["_id", "value"]);
        let value = &result.columns[1];
        assert_eq!(value.data_type.as_deref(), Some("mixed"));
        let cells = (0..12)
            .map(|row| field(&result, row, "value"))
            .collect::<Vec<_>>();
        assert_eq!(
            cells,
            [
                (Some("a string"), "string"),
                (Some("42"), "int"),
                (Some("42"), "long"),
                (Some("42.5"), "double"),
                (Some("42.50"), "decimal"),
                (Some("true"), "bool"),
                (None, "null"),
                (None, MISSING),
                (Some("[1,2,3]"), "array"),
                (Some(r#"{"nested":"object"}"#), "object"),
                (Some("2024-06-01T00:00:00.000Z"), "date"),
                (Some("65a4f1c0000000000000000c"), "objectId"),
            ]
        );
        // Columns are the union: a field one document has is a column for all.
        assert_eq!(field(&result, 11, "only_here").0, Some("sparse field"));
        assert_eq!(field(&result, 0, "only_here"), (None, MISSING));
        assert_eq!(field(&result, 12, "with.dot").0, Some("dotted name"));
        assert_eq!(field(&result, 12, "$dollar").0, Some("dollar name"));
        assert_eq!(field(&result, 12, "").0, Some("empty name"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_null_email_and_a_missing_one_are_told_apart() {
        let result = ran(&live(), "db.accounts.find({}, { name: 1, email: 1 })");
        let email = |name: &str| {
            let row = (0..result.rows.len())
                .find(|row| field(&result, *row, "name").0 == Some(name))
                .unwrap_or_else(|| panic!("{name} is seeded"));
            field(&result, row, "email")
        };
        assert_eq!(email("Edsger Dijkstra"), (None, "null"));
        assert_eq!(email("李小龍"), (None, MISSING));
        assert_eq!(email("Ada Lovelace"), (Some("ada@example.test"), "string"));
        assert_eq!(
            result
                .columns
                .iter()
                .find(|column| column.name == "email")
                .unwrap()
                .data_type
                .as_deref(),
            Some("string")
        );
    }

    /// A collection of its own for a test that writes, dropped however the
    /// test ends.
    struct Scratch<'a>(&'a Connection, String);

    impl Drop for Scratch<'_> {
        fn drop(&mut self) {
            let _ = self.0.query(
                &format!("db.getCollection('{}').drop()", self.1),
                &CancelToken::default(),
                Fetch::default(),
            );
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_find_on_a_collection_is_editable_by_its_id() {
        let connection = live();
        for statement in [
            "db.accounts.find()",
            "db.getCollection('accounts').findOne({}, { name: 1 })",
            "db.accounts.find().projection({ email: 0 }).sort({ _id: -1 }).limit(2)",
            "db.orders.find()",
        ] {
            let result = ran(&connection, statement);
            let edit = result
                .edit
                .as_ref()
                .unwrap_or_else(|| panic!("{statement}"));
            assert_eq!(edit.schema, "dbdelve_dev", "{statement}");
            assert_eq!(edit.keys, [0], "{statement}");
            assert_eq!(edit.columns[0].as_deref(), Some("_id"), "{statement}");
        }
        // A field `$set` would read as a path or an operator is not written.
        let shapes = ran(&connection, "db.mixed_shapes.find()");
        let edit = shapes.edit.expect("mixed_shapes is a collection");
        for (column, name) in shapes.columns.iter().zip(&edit.columns) {
            let writable = !["with.dot", "$dollar", ""].contains(&column.name.as_str());
            assert_eq!(name.is_some(), writable, "{}", column.name);
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_what_is_not_a_collections_whole_documents_is_read_only() {
        let connection = live();
        for statement in [
            "db.accounts.aggregate([{ $match: {} }])",
            "db.account_overview.find()",
            "db.sensor_readings.find().limit(5)",
            "db.accounts.distinct('plan')",
            "db.accounts.find({}, { _id: 0, name: 1 })",
            "db.accounts.find({}, { 'address.city': 1 })",
            "db.locations.find({}, { 'point.coordinates': { $slice: 1 } })",
            "db.accounts.find().projection({ name: { $toUpper: '$name' } })",
            "db.accounts.find({}, {}, { showRecordId: true })",
            "db.accounts.find({}, {}, { returnKey: true })",
            "db.getSiblingDB('dbdelve_dev').accounts.find()",
            "db.runCommand({ find: 'accounts' })",
            "db.accounts.countDocuments()",
        ] {
            let result = ran(&connection, statement);
            assert_eq!(result.edit, None, "{statement}");
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_an_edited_document_keeps_every_type_through_update_insert_and_delete() {
        use crate::result_grid::{NewValue, ResultGrid};
        use crate::sql::{self, Mode};

        let connection = live();
        let scratch = Scratch(&connection, format!("dbdelve_test_{}", ObjectId::new()));
        let collection = format!("db.getCollection('{}')", scratch.1);
        ran(
            &connection,
            &format!(
                "{collection}.insertOne({{ _id: NumberLong(1), n: NumberLong(5), d: Double(2), \
                 when: ISODate('2024-01-15T09:30:00Z'), \
                 doc: {{ long: NumberLong(7), whole: Double(3), at: ISODate('2024-01-15') }}, \
                 name: 'Ada' }})"
            ),
        );

        let fetched = ran(&connection, &format!("{collection}.find()"));
        assert!(fetched.edit.is_some());
        let mut grid =
            ResultGrid::new(fetched.clone(), Mode::ReadWrite).with_engine(Engine::MongoDb);
        let at = |name: &str| names(&fetched).iter().position(|n| *n == name).unwrap();
        for (name, text) in [
            ("n", "6"),
            ("d", "4"),
            ("when", "2025-02-01T00:00:00Z"),
            ("name", "42"),
        ] {
            assert!(
                grid.set_pending(0, at(name), NewValue::Value(text.into())),
                "{name}"
            );
        }
        // The document's own text, edited, keeps the types written inside it.
        let doc = fetched.rows[0].get(at("doc")).unwrap().to_string();
        let edited = doc.replace("\"7\"", "\"8\"");
        assert_ne!(doc, edited, "{doc}");
        assert!(grid.set_pending(0, at("doc"), NewValue::Value(edited.into())));
        let batch = sql::update_batch(Engine::MongoDb, &grid.pending_updates()).unwrap();
        assert!(
            sql::is_generated_write_on(Engine::MongoDb, &batch),
            "{batch}"
        );
        ran(&connection, &batch);

        let after = ran(&connection, &format!("{collection}.find()"));
        for (name, shown, alias) in [
            ("_id", "1", "long"),
            ("n", "6", "long"),
            ("d", "4", "double"),
            ("when", "2025-02-01T00:00:00.000Z", "date"),
            ("name", "42", "string"),
            (
                "doc",
                r#"{"long":{"$numberLong":"8"},"whole":{"$numberDouble":"3.0"},"at":{"$date":"2024-01-15T00:00:00Z"}}"#,
                "object",
            ),
        ] {
            assert_eq!(field(&after, 0, name), (Some(shown), alias), "{name}");
        }

        // Text that does not read as the field's type stops before anything runs.
        let mut wrong =
            ResultGrid::new(after.clone(), Mode::ReadWrite).with_engine(Engine::MongoDb);
        assert!(wrong.set_pending(0, at("n"), NewValue::Value("six".into())));
        let refused = sql::update_batch(Engine::MongoDb, &wrong.pending_updates()).unwrap_err();
        assert!(refused.starts_with("n: "), "{refused}");

        let insert = sql::insert_row(
            Engine::MongoDb,
            "dbdelve_dev",
            &scratch.1,
            &[
                ("_id", Some("2")),
                ("n", Some("9")),
                ("name", Some("")),
                ("note", None),
            ],
            &[
                ("_id".into(), "long".into()),
                ("n".into(), "long | null".into()),
            ],
        )
        .unwrap();
        assert!(
            sql::is_generated_write_on(Engine::MongoDb, &insert),
            "{insert}"
        );
        ran(&connection, &insert);
        let inserted = ran(
            &connection,
            &format!("{collection}.find({{ _id: NumberLong(2) }})"),
        );
        assert_eq!(names(&inserted), ["_id", "n", "note"]);
        assert_eq!(field(&inserted, 0, "n"), (Some("9"), "long"));
        assert_eq!(field(&inserted, 0, "note"), (None, "null"));

        // Nothing brackets a batch: a failure names its statement, and the
        // ones before it stay applied.
        let failing = format!(
            "{collection}.updateOne({{_id: NumberLong(1)}}, {{$set: {{\"name\": \"Bo\"}}}});\n\
             {collection}.insertOne({{_id: NumberLong(2)}});"
        );
        let error = connection
            .query(&failing, &CancelToken::default(), Fetch::default())
            .expect_err("a duplicate _id");
        assert!(
            error
                .message
                .starts_with("Statement 2 of 2 failed after statement 1 had run: "),
            "{}",
            error.message
        );
        assert_eq!(
            field(
                &ran(
                    &connection,
                    &format!("{collection}.findOne({{_id: NumberLong(1)}})")
                ),
                0,
                "name"
            ),
            (Some("Bo"), "string")
        );

        let delete = sql::delete_row(
            Engine::MongoDb,
            "dbdelve_dev",
            &scratch.1,
            &[("_id", "2")],
            &[("_id".into(), "long".into())],
        )
        .unwrap();
        assert!(
            sql::is_generated_write_on(Engine::MongoDb, &delete),
            "{delete}"
        );
        assert!(sql::delete_matches_key_on(
            Engine::MongoDb,
            &delete,
            &["_id"]
        ));
        assert_eq!(ran(&connection, &delete).rows_affected, Some(1));
        assert_eq!(count(&connection, &scratch.1), 1);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_writes_report_what_they_did() {
        let connection = live();
        let scratch = Scratch(&connection, format!("dbdelve_test_{}", ObjectId::new()));
        let on = |method: &str| {
            ran(
                &connection,
                &format!("db.getCollection('{}').{method}", scratch.1),
            )
        };
        let refused = |method: &str| {
            connection
                .query(
                    &format!("db.getCollection('{}').{method}", scratch.1),
                    &CancelToken::default(),
                    Fetch::default(),
                )
                .expect_err(method)
                .message
        };

        let inserted = on("insertOne({ _id: 1, n: 1 })");
        assert_eq!(names(&inserted), ["acknowledged", "insertedId"]);
        assert_eq!(field(&inserted, 0, "insertedId"), (Some("1"), "int"));
        assert_eq!(inserted.rows_affected, Some(1));
        // An `_id` the statement did not give is minted here, so it can be said.
        assert_eq!(
            field(&on("insertOne({ n: 2 })"), 0, "insertedId").1,
            "objectId"
        );
        let many = on("insertMany([{ _id: 3, n: 3 }, { _id: 4, n: 4 }])");
        assert_eq!(field(&many, 0, "insertedIds").0, Some("[3,4]"));
        assert_eq!(many.rows_affected, Some(2));
        let duplicate = refused("insertOne({ _id: 1 })");
        assert!(duplicate.contains("duplicate key"), "{duplicate}");

        let updated = on("updateMany({ n: { $gte: 3 } }, { $inc: { n: 10 } })");
        assert_eq!(
            names(&updated),
            [
                "acknowledged",
                "matchedCount",
                "modifiedCount",
                "upsertedId"
            ]
        );
        assert_eq!(field(&updated, 0, "matchedCount").0, Some("2"));
        assert_eq!(field(&updated, 0, "modifiedCount").0, Some("2"));
        assert_eq!(field(&updated, 0, "upsertedId"), (None, "null"));
        assert_eq!(updated.rows_affected, Some(2));
        let upserted = on("updateOne({ _id: 5 }, { $set: { n: 5 } }, { upsert: true })");
        assert_eq!(field(&upserted, 0, "upsertedId").0, Some("5"));
        assert_eq!(field(&upserted, 0, "matchedCount").0, Some("0"));
        let replacing = refused("updateOne({ _id: 1 }, { n: 9 })");
        assert!(replacing.contains("replaceOne"), "{replacing}");
        assert_eq!(
            field(
                &on("replaceOne({ _id: 1 }, { n: 100 })"),
                0,
                "modifiedCount"
            )
            .0,
            Some("1")
        );
        let found =
            on("findOneAndUpdate({ _id: 1 }, { $set: { n: 101 } }, { returnDocument: 'after' })");
        assert_eq!(field(&found, 0, "n").0, Some("101"));
        assert_eq!(found.rows_affected, Some(1));

        assert_eq!(
            field(&on("createIndex({ n: -1 })"), 0, "name").0,
            Some("n_-1")
        );
        assert_eq!(field(&on("dropIndex('n_-1')"), 0, "ok").0, Some("1"));

        let deleted = on("deleteOne({ _id: 1 })");
        assert_eq!(field(&deleted, 0, "deletedCount").0, Some("1"));
        assert_eq!(deleted.rows_affected, Some(1));
        assert_eq!(
            field(&on("deleteMany({ n: { $gte: 0 } })"), 0, "deletedCount").0,
            Some("4")
        );
        assert_eq!(count(&connection, &scratch.1), 0);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_an_option_naming_a_field_of_the_command_is_refused_before_it_is_sent() {
        let connection = live();
        let scratch = Scratch(&connection, format!("dbdelve_test_{}", ObjectId::new()));
        let c = format!("db.getCollection('{}')", scratch.1);
        let out = format!(
            "[{{ $match: {{ _id: null }} }}, {{ $out: '{}' }}]",
            scratch.1
        );
        let hostile = [
            format!("{c}.countDocuments({{}}, {{ pipeline: {out} }})"),
            format!("{c}.find({{}}, null, {{ filter: {{ x: 1 }} }})"),
            format!("{c}.find({{}}, null, {{ find: 'accounts' }})"),
            format!("{c}.find({{}}, {{ a: 1 }}, {{ projection: {{ b: 1 }} }})"),
            format!("{c}.findOne({{}}, null, {{ limit: 5 }})"),
            format!("{c}.aggregate([], {{ pipeline: {out} }})"),
            format!("{c}.aggregate([], {{ cursor: {{}} }})"),
            format!("{c}.estimatedDocumentCount({{ count: 'accounts' }})"),
            format!("{c}.distinct('a', {{}}, {{ key: 'b' }})"),
            format!("{c}.insertOne({{ a: 1 }}, {{ documents: [] }})"),
            format!("{c}.insertMany([{{ a: 1 }}], {{ insert: 'accounts' }})"),
            format!("{c}.updateOne({{}}, {{ $set: {{ a: 1 }} }}, {{ update: 'accounts' }})"),
            format!("{c}.updateMany({{ a: 1 }}, {{ $set: {{ a: 1 }} }}, {{ updates: [] }})"),
            format!("{c}.replaceOne({{}}, {{ a: 1 }}, {{ update: 'accounts' }})"),
            format!("{c}.deleteOne({{}}, {{ delete: 'accounts' }})"),
            format!("{c}.deleteMany({{ a: 1 }}, {{ deletes: [{{ q: {{}}, limit: 0 }}] }})"),
            format!("{c}.findOneAndUpdate({{}}, {{ $set: {{ a: 1 }} }}, {{ remove: true }})"),
            format!("{c}.findOneAndReplace({{}}, {{ a: 1 }}, {{ query: {{}} }})"),
            format!("{c}.findOneAndDelete({{ a: 1 }}, {{ findAndModify: 'accounts' }})"),
            format!("{c}.createIndex({{ a: 1 }}, {{ key: {{ b: 1 }} }})"),
            format!("{c}.createIndexes([{{ a: 1 }}], {{ key: {{ b: 1 }} }})"),
            format!("{c}.drop({{ drop: 'accounts' }})"),
            "db.stats({ dbStats: 0 })".to_string(),
            format!(
                "db.createCollection('{}', {{ create: 'accounts' }})",
                scratch.1
            ),
            format!(
                "db.createView('{}', 'accounts', [], {{ pipeline: {out} }})",
                scratch.1
            ),
        ];
        for statement in &hostile {
            let refused = connection
                .query(statement, &CancelToken::default(), Fetch::default())
                .expect_err(statement)
                .message;
            assert!(
                refused.contains("takes no option") || refused.contains("already sets"),
                "{statement}: {refused}"
            );
        }
        let listed = ran(&connection, "db.getCollectionNames()");
        assert!(
            !listed.rows.iter().any(|row| row.get(0) == Some(&scratch.1)),
            "a refused statement reached the server"
        );
        assert_eq!(count(&connection, "accounts"), 5);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_verified_mongo_draft_applies_in_order_and_stops_at_the_first_failure() {
        use crate::result_grid::{NewValue, PendingRow};
        use crate::sql::{DraftDelete, DraftInsert};

        let connection = live();
        let name = format!("dbdelve_test_{}", ObjectId::new());
        let collection = format!("db.getCollection('{name}')");
        let drop = format!("{collection}.drop()");
        let _ = connection.query(&drop, &CancelToken::default(), Fetch::default());
        let _scratch = Scratch(&connection, name.clone());
        let cancel = CancelToken::default();
        let types = vec![
            ("_id".to_owned(), "int".to_owned()),
            ("name".to_owned(), "string".to_owned()),
        ];
        let delete = |id: i32| DraftDelete {
            schema: String::new(),
            table: name.clone(),
            keys: vec![("_id".into(), id.to_string())],
            null_keys: Vec::new(),
            types: types.clone(),
        };
        let update = |id: i32, to: &str| PendingRow {
            table: name.clone(),
            keys: vec![("_id".into(), id.to_string())],
            sets: vec![("name".into(), NewValue::Value(to.into()))],
            types: types.clone(),
            ..PendingRow::default()
        };
        let insert = |id: i32, who: &str| DraftInsert {
            schema: String::new(),
            table: name.clone(),
            columns: vec![
                ("_id".into(), Some(id.to_string())),
                ("name".into(), Some(who.into())),
            ],
            types: types.clone(),
        };
        let manifest = |id: i32| -> Vec<FetchedCell> {
            let read = ran(&connection, &format!("{collection}.find({{_id: {id}}})"));
            read.columns
                .iter()
                .enumerate()
                .map(|(at, column)| FetchedCell {
                    column: column.name.clone(),
                    text: read.rows[0].get(at).map(str::to_owned),
                    cell_type: Some(read.cell_types[0][at].to_owned()),
                    column_type: column.data_type.clone(),
                })
                .collect()
        };
        // The statements of a draft, each with the document it read as it was
        // fetched, handed over in the order the draft names them.
        let steps = |text: &str, mut befores: Vec<Vec<FetchedCell>>| -> Vec<VerifiedStep> {
            befores.reverse();
            text.lines()
                .map(|line| {
                    let sql = line.strip_suffix(';').unwrap_or(line).to_owned();
                    let kind = match (sql.contains(".insertOne("), sql.contains(".updateOne(")) {
                        (true, _) => StepKind::Insert,
                        (_, true) => StepKind::Update,
                        _ => StepKind::Delete,
                    };
                    let reread = mql::browse::row_reread(&sql);
                    let before = match kind {
                        StepKind::Insert => Vec::new(),
                        _ => befores.pop().expect("a manifest for each document"),
                    };
                    VerifiedStep {
                        sql,
                        kind,
                        reread,
                        before,
                        read_back: None,
                        by_key: true,
                    }
                })
                .collect()
        };
        let name_of = |id: i32| {
            let read = ran(&connection, &format!("{collection}.find({{_id: {id}}})"));
            (
                read.rows.len(),
                read.rows.first().and_then(|row| {
                    read.columns
                        .iter()
                        .position(|column| column.name == "name")
                        .and_then(|at| row.get(at).map(str::to_owned))
                }),
            )
        };

        ran(
            &connection,
            &format!(
                "{collection}.insertMany([{{_id: 1, name: 'a'}}, {{_id: 2, name: 'b'}}, \
                 {{_id: 3, name: 'c'}}])"
            ),
        );

        // No step sends nothing and answers none applied.
        assert_eq!(
            connection.apply_verified(&[], &cancel),
            ApplyOutcome::Applied {
                affected: 0,
                read_backs: Vec::new()
            }
        );

        // A statement the gates never saw is refused before anything is sent,
        // the draft's other statements with it.
        let mut refused = steps(
            &mql::draft_batch(&[delete(1)], &[update(2, "bee")], &[]).unwrap(),
            vec![manifest(1), manifest(2)],
        );
        refused.push(VerifiedStep {
            sql: format!("{collection}.deleteMany({{}})"),
            kind: StepKind::Delete,
            reread: None,
            before: Vec::new(),
            read_back: None,
            by_key: true,
        });
        match connection.apply_verified(&refused, &cancel) {
            ApplyOutcome::Failed {
                stage: ApplyStage::Begin,
                ..
            } => {}
            other => panic!("a statement no gate admits was not refused: {other:?}"),
        }
        assert_eq!(count(&connection, &name), 3);

        // Delete 1, update 2, insert a second document with 3's `_id`: the
        // insert is the third statement and the one the server refuses.
        let draft =
            mql::draft_batch(&[delete(1)], &[update(2, "bee")], &[insert(3, "dup")]).unwrap();
        let outcome =
            connection.apply_verified(&steps(&draft, vec![manifest(1), manifest(2)]), &cancel);
        match outcome {
            ApplyOutcome::Failed {
                stage: ApplyStage::Write(2),
                error,
            } => assert!(error.message.contains("duplicate key"), "{}", error.message),
            other => panic!("the third statement was expected to fail: {other:?}"),
        }
        assert_eq!(name_of(1), (0, None), "the delete before it was applied");
        assert_eq!(name_of(2), (1, Some("bee".into())), "so was the update");
        assert_eq!(
            name_of(3),
            (1, Some("c".into())),
            "and C is the one document"
        );
        assert_eq!(count(&connection, &name), 2);

        // Fresh documents: delete one, update the other, each counted once.
        ran(
            &connection,
            &format!("{collection}.insertMany([{{_id: 4, name: 'd'}}, {{_id: 5, name: 'e'}}])"),
        );
        let draft = mql::draft_batch(&[delete(4)], &[update(5, "five")], &[]).unwrap();
        let mut applying = steps(&draft, vec![manifest(4), manifest(5)]);
        applying[1].read_back = applying[1].reread.clone();
        match connection.apply_verified(&applying, &cancel) {
            ApplyOutcome::Applied {
                affected: 2,
                read_backs,
            } => match read_backs.as_slice() {
                [(1, shown)] => assert_eq!(shown.rows.len(), 1),
                other => panic!("the update's read-back was expected: {other:?}"),
            },
            other => panic!("the draft was expected to apply: {other:?}"),
        }
        assert_eq!(name_of(4), (0, None));
        assert_eq!(name_of(5), (1, Some("five".into())));

        // A document changed since its manifest was taken stops the draft
        // before anything is written: the delete ahead of it is not sent.
        ran(
            &connection,
            &format!("{collection}.insertMany([{{_id: 6, name: 'f'}}, {{_id: 7, name: 'g'}}])"),
        );
        let draft = mql::draft_batch(&[delete(6)], &[update(7, "seven")], &[]).unwrap();
        let drifting = steps(&draft, vec![manifest(6), manifest(7)]);
        ran(
            &connection,
            &format!("{collection}.updateOne({{_id: 7}}, {{$set: {{name: 'someone else'}}}})"),
        );
        assert_eq!(
            connection.apply_verified(&drifting, &cancel),
            ApplyOutcome::Drifted(vec![(1, Drift::Changed)])
        );
        assert_eq!(name_of(6), (1, Some("f".into())), "the delete was not sent");
        assert_eq!(name_of(7), (1, Some("someone else".into())));
        // One that is gone is told from one that changed.
        ran(&connection, &format!("{collection}.deleteOne({{_id: 7}})"));
        assert_eq!(
            connection.apply_verified(&drifting, &cancel),
            ApplyOutcome::Drifted(vec![(1, Drift::Gone)])
        );
        assert_eq!(name_of(6), (1, Some("f".into())));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_mongo_row_send_is_reread_counted_and_read_back_by_its_id() {
        use crate::result_grid::{NewValue, PendingRow};

        let connection = live();
        let name = format!("dbdelve_test_{}", ObjectId::new());
        let collection = format!("db.getCollection('{name}')");
        let _ = connection.query(
            &format!("{collection}.drop()"),
            &CancelToken::default(),
            Fetch::default(),
        );
        let _scratch = Scratch(&connection, name.clone());
        let cancel = CancelToken::default();
        ran(
            &connection,
            &format!("{collection}.insertOne({{_id: 1, name: 'a'}})"),
        );
        let manifest = || -> Vec<FetchedCell> {
            let read = ran(&connection, &format!("{collection}.find({{_id: 1}})"));
            read.columns
                .iter()
                .enumerate()
                .map(|(at, column)| FetchedCell {
                    column: column.name.clone(),
                    text: read.rows[0].get(at).map(str::to_owned),
                    cell_type: Some(read.cell_types[0][at].to_owned()),
                    column_type: column.data_type.clone(),
                })
                .collect()
        };
        // The one step a Row send makes, as `Workspace::save_row` builds it: the
        // `updateOne` the grid writes, its re-read and its read-back both the
        // read by `_id` that `sql::row_read` cuts from it.
        let update = crate::sql::update_batch(
            Engine::MongoDb,
            &[PendingRow {
                table: name.clone(),
                keys: vec![("_id".into(), "1".into())],
                sets: vec![("name".into(), NewValue::Value("b".into()))],
                types: vec![
                    ("_id".into(), "int".to_owned()),
                    ("name".into(), "string".to_owned()),
                ],
                ..PendingRow::default()
            }],
        )
        .unwrap();
        let sql = update.trim_end().trim_end_matches(';').to_owned();
        let read = crate::sql::row_read(Engine::MongoDb, &sql).expect("a read by _id");
        let step = |before| VerifiedStep {
            sql: sql.clone(),
            kind: StepKind::Update,
            reread: Some(read.clone()),
            before,
            read_back: Some(read.clone()),
            by_key: true,
        };
        let name_of = || {
            let read = ran(&connection, &format!("{collection}.find({{_id: 1}})"));
            let at = read.columns.iter().position(|c| c.name == "name").unwrap();
            read.rows[0].get(at).map(str::to_owned)
        };

        // A document changed since the grid fetched it is not written over.
        let fetched = manifest();
        ran(
            &connection,
            &format!("{collection}.updateOne({{_id: 1}}, {{$set: {{name: 'someone else'}}}})"),
        );
        assert_eq!(
            connection.apply_verified(&[step(fetched)], &cancel),
            ApplyOutcome::Drifted(vec![(0, Drift::Changed)])
        );
        assert_eq!(name_of().as_deref(), Some("someone else"));

        // One that matches is written once, and what the server holds comes back.
        match connection.apply_verified(&[step(manifest())], &cancel) {
            ApplyOutcome::Applied {
                affected: 1,
                mut read_backs,
            } => {
                let (_, shown) = read_backs.pop().expect("the row is read back");
                assert_eq!(shown.rows.len(), 1);
                let at = shown.columns.iter().position(|c| c.name == "name").unwrap();
                assert_eq!(shown.rows[0].get(at), Some("b"));
            }
            other => panic!("the row was expected to apply: {other:?}"),
        }
        assert_eq!(name_of().as_deref(), Some("b"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_cancel_stops_the_statement_on_the_server_and_the_session_carries_on() {
        let connection = live();
        let run = CancelToken::default();
        // The statement's own comment, which is not what Cancel finds it by.
        let comments = [format!("dbdelve-test-{}", ObjectId::new())];
        let slow = std::thread::spawn({
            let (connection, run) = (connection.clone(), run.clone());
            let statement = format!("{SLOW}.comment('{}')", comments[0]);
            move || connection.query(&statement, &run, Fetch::default())
        });
        (0..100)
            .find(|_| {
                let running = !still_running(&connection, &comments).is_empty();
                if !running {
                    std::thread::sleep(Duration::from_millis(50));
                }
                running
            })
            .expect("the statement should reach the server");

        let asked = Instant::now();
        connection
            .cancel(&run)
            .expect("the cancel should reach the server");
        let error = slow
            .join()
            .unwrap()
            .expect_err("a cancelled statement fails");
        assert!(
            asked.elapsed() < Duration::from_secs(5),
            "{}",
            error.message
        );
        assert!(
            gone(&connection, &comments),
            "the server is still running it"
        );
        assert_eq!(count(&connection, "accounts"), 5);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_the_statement_timeout_stops_a_statement_on_the_server() {
        let mut config = live_config();
        config.server.statement_timeout = 1;
        let connection = Connection::open(&config).expect("connection should open");
        let run = CancelToken::default();
        let started = Instant::now();
        let error = std::thread::scope(|scope| {
            let slow = scope.spawn(|| {
                connection.query(
                    SLOW.trim_end_matches(".maxTimeMS(60000)"),
                    &run,
                    Fetch::default(),
                )
            });
            slow.join()
                .unwrap()
                .expect_err("the timeout should stop it")
        });
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("time limit") || error.message.contains("statement timeout"),
            "{}",
            error.message
        );

        // A command is the user's to bound, so only the client-side bound
        // stops this one, and it stops it on the server too.
        let comments = [format!("dbdelve-test-{}", ObjectId::new())];
        let command = format!(
            "db.runCommand({{ find: 'events', filter: {{ $where: 'sleep(1000) || false' }}, \
             comment: '{}', maxTimeMS: 60000 }})",
            comments[0]
        );
        let error = connection
            .query(&command, &run, Fetch::default())
            .expect_err("the timeout should stop it");
        assert!(
            error.message.contains("statement timeout"),
            "{}",
            error.message
        );
        assert!(
            gone(&connection, &comments),
            "the server is still running it"
        );
        assert_eq!(count(&connection, "accounts"), 5);
    }

    /// `statement` under a row limit of `limit`, stopped past it only where
    /// [`crate::sql::rerunnable`] says it reads, as the run path decides.
    fn limited(connection: &Connection, statement: &str, limit: usize) -> QueryResult {
        connection
            .query(
                statement,
                &CancelToken::default(),
                Fetch {
                    limit: Some(limit),
                    reads_only: crate::sql::rerunnable(Engine::MongoDb, statement),
                    ..Fetch::default()
                },
            )
            .unwrap_or_else(|error| panic!("{statement}: {}", error.message))
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_rows_past_the_limit_are_counted_and_a_read_is_stopped_there() {
        let connection = live();
        let counted = connection
            .query(
                "db.accounts.find()",
                &CancelToken::default(),
                Fetch {
                    limit: Some(2),
                    ..Fetch::default()
                },
            )
            .expect("find should succeed");
        assert_eq!(counted.rows.len(), 2);
        assert_eq!(counted.cell_types.len(), 2);
        assert_eq!(counted.capped_from, Some(5));
        assert_eq!(counted.stopped, None);
        assert!(counted.edit.is_some());

        let distinct = limited(&connection, "db.accounts.distinct('plan')", 2);
        assert_eq!((distinct.rows.len(), distinct.capped_from), (2, Some(3)));
        assert_eq!(distinct.rows_affected, Some(3));
        assert_eq!(distinct.stopped, None);

        let whole = limited(&connection, "db.accounts.find()", 5);
        assert_eq!((whole.rows.len(), whole.capped_from), (5, None));
        assert_eq!(whole.stopped, None);

        // A million documents, which a drain would take seconds over.
        let comment = format!("dbdelve-test-{}", ObjectId::new());
        let started = Instant::now();
        let stopped = limited(
            &connection,
            &format!("db.events.find().comment('{comment}')"),
            10,
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(stopped.rows.len(), 10);
        assert_eq!(stopped.stopped, Some(Stopped::AtLimit));
        assert_eq!(stopped.capped_from, None);
        // Its cursor is killed rather than left open on the server.
        let admin = connection.client().database("admin");
        let open = || {
            connection
                .call(async {
                    admin
                        .aggregate([
                            doc! { "$currentOp": { "idleCursors": true } },
                            doc! { "$match": { "cursor.originatingCommand.comment": &comment } },
                        ])
                        .await?
                        .try_collect::<Vec<Document>>()
                        .await
                })
                .expect("$currentOp should list")
        };
        assert!(
            (0..40).any(|_| {
                let closed = open().is_empty();
                if !closed {
                    std::thread::sleep(Duration::from_millis(50));
                }
                closed
            }),
            "the cursor is still open"
        );
        assert_eq!(count(&connection, "accounts"), 5);
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_an_aggregate_that_writes_is_never_stopped_at_the_limit() {
        let connection = live();
        let scratch = Scratch(&connection, format!("dbdelve_test_{}", ObjectId::new()));
        for stage in ["$merge", "$out"] {
            let statement = format!("db.events.aggregate([{{ {stage}: '{}' }}])", scratch.1);
            assert!(!crate::sql::rerunnable(Engine::MongoDb, &statement));
            let result = limited(&connection, &statement, 1);
            assert_eq!(result.stopped, None, "{stage}");
            assert!(!result.has_grid(), "{stage}");
            assert_eq!(count(&connection, &scratch.1), 1_000_000, "{stage}");
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_the_development_database_is_fully_seeded() {
        // `wide_metrics` fills last, so a complete one means the whole seed ran.
        let connection = live();
        assert_eq!(count(&connection, "wide_metrics"), 25);
        assert_eq!(count(&connection, "events"), 1_000_000);
    }

    /// A generated statement, run only once the gate has admitted it, as an
    /// object tab runs one.
    fn generated(connection: &Connection, statement: &str) -> QueryResult {
        assert!(
            crate::sql::is_generated_select(Engine::MongoDb, statement),
            "{statement} was refused"
        );
        ran(connection, statement)
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_preview_pages_through_a_collection_in_the_order_its_header_asks() {
        let connection = live();
        let by_id = [crate::sql::SortKey::new("\"_id\"", false)];
        let page = |offset| {
            let statement = crate::filter::relation_sql(
                Engine::MongoDb,
                "dbdelve_dev",
                "wide_metrics",
                "",
                &by_id,
                Some(10),
                offset,
            );
            let result = generated(&connection, &statement);
            (0..result.rows.len())
                .map(|row| field(&result, row, "_id").0.expect("an _id").to_owned())
                .collect::<Vec<_>>()
        };
        let ids = |range: std::ops::RangeInclusive<i32>| {
            range.rev().map(|id| id.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(page(0), ids(16..=25));
        assert_eq!(page(10), ids(6..=15));
        assert_eq!(page(20), ids(1..=5));
        assert_eq!(page(30), Vec::<String>::new());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_count_counts_what_the_filtered_preview_pages_through() {
        use crate::filter::{FilterBar, Operator, derived_filter};

        let connection = live();
        let columns = connection
            .structure("dbdelve_dev", "accounts")
            .expect("structure should load")
            .columns;
        let bar = |column: &str, operator, value: &str| FilterBar {
            column: Some(column.into()),
            operator,
            value: value.into(),
            ..FilterBar::default()
        };
        let counted = |filter: &str| {
            let statement =
                crate::explorer::count_sql(Engine::MongoDb, "dbdelve_dev", "accounts", filter);
            let result = generated(&connection, &statement);
            result.rows[0].get(0).and_then(|n| n.parse::<u64>().ok())
        };
        let previewed = |filter: &str| {
            let statement = crate::explorer::preview_sql(
                Engine::MongoDb,
                "dbdelve_dev",
                "accounts",
                filter,
                None,
                0,
            );
            generated(&connection, &statement).rows.len() as u64
        };
        for (bars, expected) in [
            (vec![], 5),
            (vec![bar("plan", Operator::Equals, "team")], 2),
            // Null and missing alike, as the server matches `{email: null}`.
            (vec![bar("email", Operator::IsNull, "")], 2),
            // An `ObjectId` from its hex, because the field holds one.
            (
                vec![bar("_id", Operator::Equals, "65a4f1c00000000000000001")],
                1,
            ),
            (vec![bar("created_at", Operator::Less, "2024-03-01")], 2),
            (vec![bar("name", Operator::Contains, "'n'")], 1),
            (
                vec![
                    bar("plan", Operator::Equals, "free"),
                    FilterBar {
                        conjunction: crate::filter::Conjunction::Or,
                        ..bar("active", Operator::Equals, "false")
                    },
                ],
                2,
            ),
            (
                vec![FilterBar {
                    raw: true,
                    value: "{ tags: 'priority' }".into(),
                    ..FilterBar::default()
                }],
                1,
            ),
        ] {
            let filter = derived_filter(Engine::MongoDb, &bars, &columns);
            assert_eq!(counted(&filter), Some(expected), "{filter}");
            assert_eq!(previewed(&filter), expected, "{filter}");
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_the_databases_list_flags_the_one_connected_to() {
        let databases = live().databases().expect("databases should list");
        // The app user holds a role on these two, and listDatabases answers
        // with exactly the ones it holds a role on.
        assert_eq!(databases.names, ["dbdelve_archive", "dbdelve_dev"]);
        assert_eq!(databases.current.as_deref(), Some("dbdelve_dev"));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_the_include_list_lists_only_the_matched_databases() {
        use crate::db::{Include, Levels};
        let connection = crate::db::Connection::MongoDb(live());
        let shown = |entries: &[&str]| {
            let list = entries.iter().map(|entry| entry.to_string()).collect();
            Include::from_stored(list, Vec::new()).resolve(
                Levels::DatabaseHoldsObjects,
                Some("dbdelve_dev"),
                None,
            )
        };

        let narrowed = shown(&["nothing*"]);
        let listed = connection
            .databases(Engine::MongoDb, &narrowed)
            .expect("databases should list");
        assert_eq!(listed.names, ["dbdelve_dev"]);
        assert_eq!(listed.left_out, 1);
        assert_eq!(listed.current.as_deref(), Some("dbdelve_dev"));

        let both = connection
            .databases(Engine::MongoDb, &shown(&["dbdelve_arch*"]))
            .expect("databases should list");
        assert_eq!(both.names, ["dbdelve_archive", "dbdelve_dev"]);
        assert_eq!(both.left_out, 0);

        let unfiltered = connection
            .catalog(&crate::db::Shown::everything())
            .expect("the catalog should read");
        let narrowed = connection
            .catalog(&narrowed)
            .expect("the catalog should read");
        assert_eq!(
            narrowed, unfiltered,
            "one database's own catalog is not narrowed"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_session_on_another_database_reads_there() {
        let profile = live();
        // The app user holds a role on this one besides the profile's own.
        let session = profile.on_database("dbdelve_archive");
        let scratch = Scratch(&session, format!("dbdelve_test_{}", ObjectId::new()));
        ran(
            &session,
            &format!("db.getCollection('{}').insertOne({{ _id: 1 }})", scratch.1),
        );

        let listed = |connection: &Connection| {
            connection
                .catalog()
                .expect("catalog should load")
                .schemas
                .iter()
                .flat_map(|schema| schema.relations.iter())
                .any(|relation| relation.name == scratch.1)
        };
        assert!(listed(&session), "the session lists what it wrote");
        assert!(
            !listed(&profile),
            "the profile's own database does not hold it"
        );
        assert_eq!(
            profile.databases().unwrap().current.as_deref(),
            Some("dbdelve_dev")
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_blank_database_is_in_none_and_lists_no_collections() {
        let mut config = live_config();
        config.server.database = String::new();
        // The user lives in dbdelve_dev, which was its source only by being
        // the database the URL named.
        config.options = "authSource=dbdelve_dev".into();
        let connection = Connection::open(&config).expect("a blank database should connect");

        let databases = connection.databases().expect("databases should list");
        assert_eq!(databases.current, None);
        assert!(databases.names.contains(&"dbdelve_dev".to_string()));
        assert_eq!(connection.catalog().unwrap(), Catalog::default());
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_switch_to_a_database_the_user_is_not_defined_in_still_logs_in() {
        let mut config = ConnectionConfig::MongoDb(live_config());
        config.set_database("dbdelve_archive".into());
        let ConnectionConfig::MongoDb(config) = config else {
            unreachable!()
        };
        assert_eq!(config.options, live_config().options);
        let catalog = Connection::open(&config)
            .expect("the switched profile should log in")
            .catalog()
            .expect("catalog should load");
        assert_eq!(catalog.schemas[0].name, "dbdelve_archive");
        assert!(
            catalog.schemas[0]
                .relations
                .iter()
                .any(|relation| relation.name == "closed_accounts")
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_catalog_round_trip() {
        let catalog = live().catalog().expect("catalog should load");
        let [schema] = catalog.schemas.as_slice() else {
            panic!("one schema, the connected database: {catalog:?}");
        };
        assert_eq!(schema.name, "dbdelve_dev");
        assert!(schema.routines.is_empty());
        let kind = |name: &str| {
            schema
                .relations
                .iter()
                .find(|relation| relation.name == name)
                .map(|relation| relation.kind)
        };
        assert_eq!(kind("accounts"), Some(RelationKind::Table));
        assert_eq!(kind("sensor_readings"), Some(RelationKind::Table));
        assert_eq!(kind("account_overview"), Some(RelationKind::View));
        // Another database's collection is that database's to list.
        assert_eq!(kind("closed_accounts"), None);
        assert!(
            schema
                .relations
                .iter()
                .all(|relation| !relation.name.starts_with("system.")),
            "{:?}",
            schema.relations
        );
        let names = schema
            .relations
            .iter()
            .map(|relation| relation.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.is_sorted(), "{names:?}");
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_sizes_land_on_collections_and_not_on_views() {
        let sizes = live().sizes().expect("sizes should load");
        let sizes = &sizes["dbdelve_dev"];
        let events = sizes["events"];
        assert_eq!(events.rows, Some(1_000_000));
        assert!(events.size.is_some_and(|size| size > 0), "{events:?}");
        assert!(sizes["sensor_readings"].size.is_some());
        assert_eq!(sizes["sensor_readings"].rows, None);
        assert!(!sizes.contains_key("account_overview"));
    }

    /// A session reads the database it was opened on and no statement moves
    /// it: `db.getSiblingDB` names another for one statement, and `use` is not
    /// a statement of the language at all. So a statement another tab ran
    /// cannot carry a bound run, or an edit applied from a bound tab's grid,
    /// to another database.
    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_bound_run_stays_in_its_database_whatever_ran_before_it() {
        let session = crate::db::Connection::MongoDb(live().on_database("dbdelve_archive"));
        let cancel = crate::db::CancelToken::alongside();
        let rows = |statement: &str| {
            session
                .query_bound(None, statement, &cancel, Fetch::default())
                .unwrap_or_else(|error| panic!("{statement}: {}", error.message))
                .rows
                .len()
        };
        assert_eq!(rows("db.closed_accounts.find()"), 2);

        assert_eq!(
            rows("db.getSiblingDB('dbdelve_dev').accounts.countDocuments()"),
            1
        );
        let moved = session
            .query_bound(None, "use dbdelve_dev", &cancel, Fetch::default())
            .expect_err("`use` is not a statement a session can be moved by");
        assert!(!moved.message.is_empty());
        assert_eq!(rows("db.closed_accounts.find()"), 2);

        let edit = session
            .generated_bound(None, "db.closed_accounts.find()", &cancel, None, None)
            .expect("the read runs");
        assert_eq!(
            edit.rows.len(),
            2,
            "an unqualified read is still the session's"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_structure_round_trip() {
        let connection = live();
        let accounts = connection
            .structure("dbdelve_dev", "accounts")
            .expect("structure should load");
        let column = |structure: &Structure, name: &str| {
            structure
                .columns
                .iter()
                .find(|column| column.name == name)
                .map(|column| (column.data_type.clone(), column.nullable))
                .unwrap_or_else(|| panic!("{name} is sampled: {:?}", structure.columns))
        };
        assert_eq!(accounts.columns[0].name, "_id");
        assert_eq!(column(&accounts, "_id"), ("objectId".into(), false));
        // Dijkstra's is null and Bruce Lee has none.
        assert_eq!(column(&accounts, "email"), ("string | null".into(), true));
        assert_eq!(column(&accounts, "balance"), ("decimal".into(), false));
        assert_eq!(accounts.row_key(), ["_id"]);
        assert_eq!(accounts.primary_key(), ["_id"]);
        let index = |name: &str| {
            accounts
                .indexes
                .iter()
                .find(|index| index.name == name)
                .map(|index| index.definition.as_str())
        };
        assert_eq!(index("_id_"), Some(r#"{"_id":1}"#));
        assert_eq!(index("external_id_1"), Some(r#"{"external_id":1} unique"#));
        let kinds: Vec<_> = accounts
            .indexes
            .iter()
            .map(|index| (index.name.as_str(), index.kind, index.columns.clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("_id_", IndexKind::Primary, vec!["_id".into()]),
                (
                    "external_id_1",
                    IndexKind::Unique,
                    vec!["external_id".into()]
                ),
            ]
        );
        let events = connection
            .structure("dbdelve_dev", "events")
            .expect("structure should load");
        assert!(
            events
                .indexes
                .iter()
                .any(|index| index.columns == ["account_id", "occurred_at -1"]),
            "{:?}",
            events.indexes
        );

        let mixed = connection
            .structure("dbdelve_dev", "mixed_shapes")
            .expect("structure should load");
        assert_eq!(
            column(&mixed, "value"),
            (
                [
                    "objectId", "string", "int", "long", "double", "decimal", "bool", "date",
                    "object", "array", "null",
                ]
                .join(" | "),
                true
            )
        );

        let view = connection
            .structure("dbdelve_dev", "account_overview")
            .expect("a view's structure should load");
        assert!(view.row_key().is_empty(), "{:?}", view.constraints);
        assert!(view.indexes.is_empty());
        assert_eq!(column(&view, "_id"), ("string".into(), false));

        let readings = connection
            .structure("dbdelve_dev", "sensor_readings")
            .expect("a time-series collection's structure should load");
        assert_eq!(readings.row_key(), ["_id"]);
        assert_eq!(column(&readings, "recorded_at"), ("date".into(), false));
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_the_ddl_of_a_collection_and_a_view_creates_them_again() {
        let connection = live();
        let accounts = connection
            .ddl("dbdelve_dev", "accounts")
            .expect("the collection's DDL should load");
        let view = connection
            .ddl("dbdelve_dev", "account_overview")
            .expect("the view's DDL should load");

        assert!(
            accounts.starts_with("db.createCollection(\"accounts\""),
            "{accounts}"
        );
        assert!(
            accounts.contains(
                "db.getCollection(\"accounts\").createIndex({\"external_id\": 1}, \
                 {\"name\": \"external_id_1\", \"unique\": true});"
            ),
            "{accounts}"
        );
        assert!(!accounts.contains("\"_id_\""), "{accounts}");
        assert!(
            view.starts_with(
                "db.createCollection(\"account_overview\", {\"viewOn\": \"accounts\", \"pipeline\": ["
            ),
            "{view}"
        );
        assert!(!view.contains("createIndex"), "{view}");

        // A clustered collection whose clustered index has a name of its own,
        // and a partial index over a date and a long: run again, the DDL makes
        // the same collection.
        let scratch = Scratch(&connection, format!("dbdelve_test_{}", ObjectId::new()));
        let collection = format!("db.getCollection('{}')", scratch.1);
        ran(
            &connection,
            &format!(
                "db.createCollection('{}', {{ clusteredIndex: {{ key: {{ _id: 1 }}, unique: true, \
                 name: 'by_id' }} }});\n\
                 {collection}.createIndex({{ at: -1 }}, {{ partialFilterExpression: \
                 {{ at: {{ $gt: ISODate('2024-01-15T09:30:00Z') }}, n: {{ $gt: NumberLong(5) }} }} }})",
                scratch.1
            ),
        );
        let written = connection
            .ddl("dbdelve_dev", &scratch.1)
            .expect("the scratch collection's DDL should load");
        ran(&connection, &format!("{collection}.drop()"));
        ran(&connection, &written);
        assert_eq!(
            connection.ddl("dbdelve_dev", &scratch.1).as_deref(),
            Ok(written.as_str())
        );
        assert_eq!(written.matches("createIndex").count(), 1, "{written}");
        assert!(
            written.contains("ISODate(\"2024-01-15T09:30:00.000Z\")")
                && written.contains("NumberLong(\"5\")"),
            "{written}"
        );
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_only_the_modes_the_server_can_satisfy_connect() {
        let connect = |sslmode| {
            let mut config = live_config();
            config.server.sslmode = sslmode;
            Connection::open(&config)
        };
        // `prefer` against a server with no TLS is plaintext, and only because
        // the server closed the TLS hello unanswered.
        for mode in [SslMode::Disable, SslMode::Prefer] {
            assert!(connect(mode).is_ok(), "{mode:?} should connect");
        }
        for mode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let started = std::time::Instant::now();
            let Err(error) = connect(mode) else {
                panic!("{mode:?} must not connect in plaintext");
            };
            assert!(
                error.message.contains("TLS handshake"),
                "{mode:?} failed without saying why: {}",
                error.message
            );
            // The first failed check of the one server, not the selection
            // timeout.
            assert!(
                started.elapsed() < Duration::from_secs(CONNECT_TIMEOUT_SECONDS / 2),
                "{mode:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires the repository development database configured through dbdelve_MONGO_URL"]
    fn live_a_wrong_password_fails_the_connect_in_the_servers_words() {
        let mut config = live_config();
        config.server.password = "not the password".into();
        let Err(error) = Connection::open(&config) else {
            panic!("a wrong password connected");
        };
        assert!(
            error.message.contains("Authentication failed"),
            "{}",
            error.message
        );
    }

    #[test]
    #[ignore = "requires the dev bastions and MongoDB configured through dbdelve_SSH_CONFIG and dbdelve_MONGO_URL"]
    fn live_ssh_the_catalog_loads_through_the_bastion() {
        // The compose server as the bastion sees it, by service name and the
        // port inside the network.
        let mut config = live_config();
        config.server.host = "mongo".into();
        config.server.port = Some(27017);
        config.server.ssh = crate::db::ssh::live_bastion("dbdelve-bastion");
        let connection = Connection::open(&config).expect("connection should open");

        let catalog = connection.catalog().expect("catalog should load");
        assert!(
            catalog.schemas[0]
                .relations
                .iter()
                .any(|relation| relation.name == "accounts")
        );
        assert_eq!(count(&connection, "wide_metrics"), 25);
    }

    fn conformance_subject() -> crate::db::conformance::Subject {
        use crate::db::conformance::Fixture;
        const COLUMNS_BY_ID: [&str; 9] = [
            "_id", "label", "whole", "fraction", "ratio", "flag", "day", "moment", "bytes",
        ];
        crate::db::conformance::Subject {
            connection: crate::db::Connection::open(crate::db::ConnectionConfig::MongoDb(
                live_config(),
            ))
            .expect("connection should open"),
            target: crate::db::Target::built_in(Engine::MongoDb),
            schema: "dbdelve_dev",
            relation: "conformance",
            key: "_id",
            columns: &COLUMNS_BY_ID,
            read: "db.conformance.find({_id: {$lt: 900}}).sort({_id: 1})".to_string(),
            endless_rows: None,
            endless: "db.events.find()",
            runaway: SLOW,
            read_only_refusal: "",
            fixture: Some(Fixture {
                types: &[
                    "int", "string", "long", "decimal", "double", "bool", "date", "date", "binData",
                ],
                renders: &[
                    ("flag", 0, "true"),
                    ("flag", 1, "false"),
                    ("day", 0, "2024-02-29T00:00:00.000Z"),
                    ("day", 1, "1999-12-31T00:00:00.000Z"),
                    ("moment", 0, "2024-02-29T12:34:56.000Z"),
                    ("moment", 1, "1999-12-31T23:59:59.000Z"),
                    ("bytes", 0, "BinData(0, 'AP8=')"),
                    ("bytes", 1, "BinData(0, '3q2+7w==')"),
                ],
                find: Box::new(|key| {
                    format!("db.conformance.find({{_id: {key}}}, {{label: 1, _id: 0}})")
                }),
            }),
            _guard: None,
        }
    }

    crate::db::conformance::suite!(
        live_conformance,
        "requires the repository development database configured through dbdelve_MONGO_URL",
        conformance_subject:
        connects,
        query_round_trip,
        catalog_round_trip,
        structure_round_trip,
        types_render_as_expected,
        cancel_stops_a_long_query,
        row_limit_stops_an_eligible_read,
        row_limit_drains_an_ineligible_read,
        read_only_session_refuses_a_write,
        generated_writes_round_trip,
    );
}
