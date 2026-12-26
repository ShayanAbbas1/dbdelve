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
//! run goes out under the tab's [`super::CancelToken`], as on Snowflake, and Cancel
//! stops only that run's.
//!
//! A statement is never sent as typed: there is no JavaScript to send it to.
//! `mql` reads it into a method and literals, and each method is run as the
//! server command mongosh would send for it.

use bson::oid::ObjectId;
use bson::{Binary, Bson, DateTime, Document, Regex, Timestamp};
use percent_encoding::percent_decode_str;

use super::{DbError, MISSING, Properties, ServerConfig, SslMode, percent_decoded, plain_error};
use crate::mql::{self, Value};

#[cfg(feature = "native-mongodb")]
mod native;
#[cfg(not(feature = "native-mongodb"))]
pub(super) use super::remote::MongoDb as Connection;
#[cfg(feature = "native-mongodb")]
pub(super) use native::Connection;

/// The port the server listens on when the profile does not say.
pub(super) const DEFAULT_PORT: u16 = 27017;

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
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

    #[cfg(feature = "native-mongodb")]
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

/// Read a MongoDB URL without opening a connection. Keep options as typed
/// except for TLS settings, which become the profile’s encryption mode.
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
    let mut keys = std::collections::HashSet::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .filter(|(key, _)| !key.trim().is_empty())
            .ok_or("Connection URL options must be key=value pairs.")?;
        let lower = key.to_ascii_lowercase();
        if lower != "readpreferencetags" && !keys.insert(lower.clone()) {
            return Err("Connection URL repeats an option.".into());
        }
        let value = super::percent_decoded(value)?;
        let flag = || match value.to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(format!(
                "Connection URL parameter {key}={value} is not true or false."
            )),
        };
        match lower.as_str() {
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

    let (scheme, rest) = address
        .split_once("://")
        .ok_or("Connection URL has no scheme.")?;
    let srv = match scheme {
        "mongodb" => false,
        "mongodb+srv" => true,
        _ => return Err("Connection URL is not a MongoDB URL.".into()),
    };
    let (login, rest) = rest
        .rsplit_once('@')
        .map_or((None, rest), |(login, rest)| (Some(login), rest));
    if uses_aws_iam(&options) && login.is_some() {
        return Err(
            "Connection URL carries AWS access keys, which DBDelve does not store. Remove them \
             from the URL and name an AWS profile that holds them instead."
                .into(),
        );
    }
    let (user, password) = match login {
        None => (String::new(), String::new()),
        Some(login) => {
            let (user, password) = login.split_once(':').unwrap_or((login, ""));
            if user.is_empty() || login.contains(['/', '#', '[', ']']) || password.contains(':') {
                return Err("Connection URL needs a username and URL-encoded credentials.".into());
            }
            (percent_decoded(user)?, percent_decoded(password)?)
        }
    };
    let (seeds, database) = rest.split_once('/').unwrap_or((rest, ""));
    let database = percent_decoded(database)?;
    if database.contains(['/', '\\', ' ', '"', '$']) {
        return Err("Connection URL contains an invalid database name.".into());
    }
    let (host, port) = hosts(seeds, srv)?;

    // Check the full option set when the driver is linked. Other builds
    // still go through its parser when the worker opens the connection.
    #[cfg(feature = "native-mongodb")]
    mongodb::options::ConnectionString::parse(match options.is_empty() {
        true => address.clone(),
        false => format!("{address}?{options}"),
    })
    .map_err(|error| format!("Connection URL is invalid: {}", error.kind))?;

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

    Ok(MongoConfig {
        server: ServerConfig {
            host,
            port,
            database,
            user,
            password,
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

/// Validate each seed, retaining the spelling of lists so an IPv6
/// address never loses its brackets beside a port.
fn hosts(seeds: &str, srv: bool) -> Result<(String, Option<u16>), String> {
    let invalid = "Connection URL does not name a valid host and port.";
    let mut first = None;
    for seed in seeds.split(',') {
        if seed.ends_with(".sock")
            || seed.ends_with(':')
            || seed.contains(['#', '%', '\\'])
            || seed.contains(char::is_whitespace)
        {
            return Err(invalid.into());
        }
        let parsed = url::Url::parse(&format!("mongodb://{seed}")).map_err(|_| invalid)?;
        let host = match parsed.host().ok_or(invalid)? {
            url::Host::Ipv6(ip) => ip.to_string(),
            host => host.to_string().to_lowercase(),
        };
        if srv && (first.is_some() || parsed.port().is_some()) {
            return Err("A mongodb+srv URL takes one host without a port.".into());
        }
        if parsed.port() == Some(0) {
            return Err(invalid.into());
        }
        first.get_or_insert((host, parsed.port()));
    }
    if seeds.contains(',') {
        Ok((seeds.into(), None))
    } else {
        first.ok_or_else(|| invalid.into())
    }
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

/// The `&'static` spelling of a cell type read back as text.
pub(super) fn cell_type(name: &str) -> Option<&'static str> {
    TYPE_ORDER
        .into_iter()
        .chain([MISSING])
        .find(|alias| *alias == name)
}

/// How a write error says how many of the command's writes applied, for
/// [`super::applied`] to read back.
pub(super) const APPLIED: &str = " The statement's other writes applied: ";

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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::{ConnectionConfig, Engine};

    fn url(url: &str) -> MongoConfig {
        config_from_url(url).unwrap_or_else(|error| panic!("{url}: {error}"))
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
            // The full driver validates its own option set when linked.
            #[cfg(feature = "native-mongodb")]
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
    fn aws_keys_in_urls_never_enter_the_profile_or_its_error() {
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
    }

    #[test]
    fn malformed_or_duplicate_options_are_rejected_before_installation() {
        for query in ["appName", "=value", "appName=a&appname=b"] {
            assert!(config_from_url(&format!("mongodb://h/?{query}")).is_err());
        }
        let repeated =
            "readPreference=secondary&readPreferenceTags=dc:one&readPreferenceTags=dc:two";
        assert_eq!(url(&format!("mongodb://h/?{repeated}")).options, repeated);
    }

    #[test]
    fn one_ipv6_seed_needs_brackets_and_a_valid_port() {
        let config = url("mongodb://[::1]:27017/");
        assert_eq!(config.server.host, "::1");
        assert_eq!(config.server.port, Some(27017));
        for invalid in [
            "mongodb://::1/",
            "mongodb+srv://h,h2/",
            "mongodb://h,,h2/",
            "mongodb://h:0/",
            "mongodb://user%1é@h/",
        ] {
            assert!(config_from_url(invalid).is_err());
        }
    }
}
