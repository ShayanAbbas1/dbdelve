//! Snowflake, over its SQL REST API.
//!
//! There is no driver here because Snowflake publishes none for Rust, and the
//! community ones are tokio futures, which panic on GPUI's executor. What is
//! left is the documented HTTP API and a blocking client, which suits the rest
//! of this directory better than it sounds: every value arrives as a JSON
//! string, so hard rule 4's rendered text is most of the way there on arrival.
//!
//! The cost is that there is no session. Nothing set in one submission reaches
//! the next, an open transaction included, and the API refuses a `USE` outright
//! ("Command not supported by SQL API: USE") rather than running one it would
//! then forget. That is the engine's behaviour and dbdelve does not paper over
//! it: names are qualified, or resolve against the profile's database and
//! active schema, which ride on every request as fields instead.

use super::{DbError, Engine, plain_error};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use pkcs8::EncryptedPrivateKeyInfoRef;

#[cfg(feature = "native-snowflake")]
mod native;
#[cfg(not(feature = "native-snowflake"))]
pub(super) use super::remote::Snowflake as Connection;
#[cfg(feature = "native-snowflake")]
pub(super) use native::Connection;

#[cfg(all(test, feature = "native-snowflake"))]
pub(crate) mod mock;

/// What it takes to reach one database in one Snowflake account.
///
/// Its own struct rather than a `ServerConfig`: there is no port, no password
/// and no `sslmode` -- the API is HTTPS and always verified, so there is
/// nothing to weaken (hard rule 6, satisfied by having no field to set).
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SnowflakeConfig {
    /// The account identifier, which the token names regardless of which host
    /// the request is sent to.
    pub account: String,
    /// Blank derives the host from the account. Privatelink, a regional domain
    /// or a proxy is what fills it in.
    pub host: Option<String>,
    pub user: String,
    /// Absolute because a relative path depends on where the app was launched.
    pub private_key: String,
    /// Sent to the driver over its private pipe. Only the path goes in the profile.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passphrase: String,
    /// One database per profile, as with Postgres. Every request carries it,
    /// which is why generated names stay two-part.
    pub database: String,
    /// Blank leaves the user's default in force, as does a blank role.
    pub warehouse: Option<String>,
    pub role: Option<String>,
    /// Seconds, or 0 for the account's own limit. Sent as a field of each
    /// request, never as SQL.
    pub statement_timeout: u32,
    /// The schema unqualified names in the user's statements resolve in, as
    /// the catalog stores its name. None leaves the server to pick.
    pub schema: Option<String>,
}

// Keep the passphrase out of debug output, including ConnectionConfig's.
impl std::fmt::Debug for SnowflakeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnowflakeConfig")
            .field("account", &self.account)
            .field("host", &self.host)
            .field("user", &self.user)
            .field("private_key", &self.private_key)
            .field("database", &self.database)
            .field("warehouse", &self.warehouse)
            .field("role", &self.role)
            .field("statement_timeout", &self.statement_timeout)
            .field("schema", &self.schema)
            .finish()
    }
}

/// The DER inside a key file however the key was written to it: as PEM, as
/// its base64 body alone, or as the whole PEM base64-encoded once more, which
/// is how a key comes out of an environment variable or a secrets store.
///
/// A PEM reader would refuse two of those three, and all three are the same
/// bytes. So the armour lines are dropped, what is left is decoded, and a
/// result that turns out to be PEM itself goes round once more.
fn key_der(text: &str) -> Option<Vec<u8>> {
    let body: String = text
        .split("-----")
        .filter(|part| !part.contains("PRIVATE KEY"))
        .flat_map(str::chars)
        .filter(|character| !character.is_whitespace())
        .collect();
    let decoded = STANDARD.decode(body).ok()?;
    match std::str::from_utf8(&decoded) {
        Ok(inner) if inner.contains("-----BEGIN") => key_der(inner),
        _ => Some(decoded),
    }
}

/// Whether `name` can be written without quotes, which the server then folds
/// to upper case.
fn bare(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_$".contains(character))
}

/// `name`, as the catalog stores it, spelled to reach it from a request field:
/// bare where the server's folding gives it back, quoted otherwise.
fn spelled(name: &str) -> String {
    match bare(name) && name == name.to_ascii_uppercase() {
        true => name.to_string(),
        false => Engine::Snowflake.quote_identifier(name),
    }
}

/// The domain an account's own host is under, when the profile names no other.
const ACCOUNT_DOMAIN: &str = ".snowflakecomputing.com";

/// The account identifier out of whatever was pasted for it. People have the
/// URL they sign in at far more often than the identifier inside it: either
/// the connection host, the account with a scheme in front and the domain
/// behind, or Snowsight's `app.snowflake.com/<org>/<account>/...`, which
/// names the same account in two path segments instead.
pub fn account_identifier(input: &str) -> String {
    let input = input.trim();
    let rest = input.split_once("://").map_or(input, |(_, rest)| rest);
    let mut segments = rest.split('/');
    let host = segments
        .next()
        .unwrap_or_default()
        .split([':', '?'])
        .next()
        .unwrap_or_default();

    if host == "app.snowflake.com"
        && let (Some(org), Some(account)) = (segments.next(), segments.next())
        && !org.is_empty()
        && !account.is_empty()
    {
        return format!("{org}-{account}");
    }

    host.strip_suffix(ACCOUNT_DOMAIN)
        .unwrap_or(host)
        .to_string()
}

/// The host as pasted, with the scheme and path a URL carries trimmed off:
/// `SnowflakeConfig::host` is spliced straight after `https://` to build every
/// request, so a value that still has one in front would double it up.
pub fn normalize_host(input: &str) -> String {
    let input = input.trim();
    let rest = input.split_once("://").map_or(input, |(_, rest)| rest);
    rest.split(['/', '?'])
        .next()
        .unwrap_or_default()
        .to_string()
}

impl SnowflakeConfig {
    fn read_key(&self) -> Result<Vec<u8>, DbError> {
        let path = &self.private_key;
        let text = std::fs::read_to_string(crate::store::home_expanded(path)).map_err(|error| {
            plain_error(format!("The private key at {path} was not read: {error}."))
        })?;
        if text.contains("Proc-Type: 4,ENCRYPTED") {
            return Err(plain_error(format!(
                "The private key at {path} is encrypted in traditional PEM format. Convert it to encrypted PKCS#8."
            )));
        }
        let der = key_der(&text).ok_or_else(|| {
            plain_error(format!("The private key at {path} is not a private key."))
        })?;
        if text.contains("ENCRYPTED PRIVATE KEY")
            && EncryptedPrivateKeyInfoRef::try_from(der.as_slice()).is_err()
        {
            return Err(plain_error(format!(
                "The private key at {path} is damaged or uses unsupported PKCS#8 encryption."
            )));
        }
        Ok(der)
    }

    /// Check on the host before asking the Keychain. Plain keys must still
    /// work with a locked or unavailable keyring, including with a worker.
    pub(crate) fn needs_passphrase(&self) -> bool {
        self.passphrase.is_empty()
            && self
                .read_key()
                .is_ok_and(|der| EncryptedPrivateKeyInfoRef::try_from(der.as_slice()).is_ok())
    }

    /// The database as the server stores its name, which is what a quoted
    /// identifier and a `SHOW` row both have to match.
    ///
    /// The profile holds what was typed, and the request's own `database`
    /// field takes that as SQL would: a bare name folded to upper case. So
    /// `analytics` and `ANALYTICS` are one database there, and would be two
    /// here without the same folding. A name that could not be written bare
    /// was necessarily created quoted, and is taken as it is.
    ///
    /// One written quoted, as [`Self::set_database`] writes a name that only
    /// quotes reach, is the name inside the quotes.
    pub(super) fn stored_database(&self) -> String {
        match bare(&self.database) {
            true => self.database.to_ascii_uppercase(),
            false => Engine::Snowflake.unquote_identifier(&self.database),
        }
    }

    /// Move onto `name`, as `SHOW DATABASES` lists it. A name already in force
    /// keeps the spelling it was typed in. Otherwise it is written bare where
    /// that folds back to it, so the form shows `ANALYTICS` and not
    /// `"ANALYTICS"`, and quoted where only quotes reach it. Schemas belong to
    /// one database, so the active one doesn't carry over.
    pub fn set_database(&mut self, name: String) {
        if self.stored_database() == name {
            return;
        }
        self.database = spelled(&name);
        self.schema = None;
    }

    /// The host requests go to. The derived name is the service's documented
    /// default, overridable like any driver's default port.
    pub fn host(&self) -> String {
        match &self.host {
            Some(host) => host.clone(),
            None => format!("{}{ACCOUNT_DOMAIN}", self.account),
        }
    }
}
